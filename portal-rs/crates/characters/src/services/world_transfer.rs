//! Persistence for confirmed character service quotes and qualified Game outcomes.
use super::{Authority, Services, has_bazaar_custody, has_conflicting_operation, restore_lock};
use super::{SudoProof, wallet_error, wire};
use crate::commands::Error;
use oteryn_internal_api::canonical::Value;
use oteryn_wallet::{AccountState, AccountStateReader};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use uuid::Uuid;
use wire::{OptionalAction, OptionalCapabilities, OptionalCommand, OptionalReceipt};

pub(super) const TRANSFER_PRICE: i64 = 750;

#[derive(Debug, Clone, Copy, Default)]
pub struct Flags {
    pub world_transfer: bool,
    pub sex_change: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i16)]
pub enum Sex {
    Female = 1,
    Male = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    WorldTransfer { destination_world_id: Uuid },
    SexChange { requested_sex: Sex },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfirmedRequest {
    pub request_id: Uuid,
    pub operation_id: Uuid,
    pub character_id: Uuid,
    pub source_world_id: Uuid,
    pub change: Change,
    pub expected_character_revision: u64,
    pub policy_revision: u64,
    pub expires_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceOutcome {
    Committed { character_revision: u64 },
    Refused { code: String },
    Conflict,
    Pending,
}

impl TryFrom<OptionalReceipt> for ServiceOutcome {
    type Error = Error;

    fn try_from(receipt: OptionalReceipt) -> Result<Self, Error> {
        Ok(match receipt {
            OptionalReceipt::Committed(value) => Self::Committed {
                character_revision: wire::number(
                    wire::string(&value, "character_revision")?,
                    false,
                )?,
            },
            OptionalReceipt::Refused { code, .. } => Self::Refused { code },
            OptionalReceipt::Conflict(_) => Self::Conflict,
            OptionalReceipt::Pending => Self::Pending,
        })
    }
}

fn codec_capabilities() -> OptionalCapabilities {
    // Existing operations remain decodable when fresh submissions are disabled.
    OptionalCapabilities::from_configured(&[
        wire::WORLD_TRANSFER_CAPABILITY,
        wire::SEX_CHANGE_CAPABILITY,
    ])
}

impl Change {
    fn wire_action(self, source_world_id: Uuid) -> OptionalAction {
        match self {
            Self::WorldTransfer {
                destination_world_id,
            } => OptionalAction::WorldTransfer {
                expected_from_world_id: source_world_id,
                target_world_id: destination_world_id,
            },
            Self::SexChange { requested_sex } => OptionalAction::SexChange {
                requested_sex: match requested_sex {
                    Sex::Female => crate::commands::Sex::Female,
                    Sex::Male => crate::commands::Sex::Male,
                },
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Pending,
    Reconcile,
    Committed {
        character_revision: u64,
    },
    Refused {
        code: String,
    },
    Compensated {
        character_revision: u64,
        code: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub account_id: Uuid,
    pub request: ConfirmedRequest,
    pub reservation_id: Option<Uuid>,
    pub state: State,
    pub fenced: bool,
}

#[derive(Debug, Clone)]
pub struct Store {
    services: Services,
    flags: Flags,
}

const RECORD: &str = "SELECT r.*, r.expected_character_revision::text AS expected_revision,
    r.policy_revision::text AS policy, r.expires_at::text AS expiry,
    o.state, o.character_revision::text AS result_revision, o.refusal_code, o.fenced,
    o.reservation_id, o.capture_id, o.release_id, o.compensate_id, o.amount
    FROM character_placement_requests r JOIN character_placement_orders o USING (operation_id)";

impl Store {
    pub fn new(services: Services, flags: Flags) -> Self {
        Self { services, flags }
    }

    /// Persist an already qualified request from a trusted caller.
    /// Browser submissions use the transactionally checked issuance path.
    #[cfg(test)]
    pub async fn bind_request(
        &self,
        account: Uuid,
        request: ConfirmedRequest,
    ) -> Result<Record, Error> {
        self.bind(account, request, None).await
    }

    pub(super) async fn issue(
        &self,
        account: Uuid,
        request: ConfirmedRequest,
        proof: &SudoProof,
    ) -> Result<Record, Error> {
        if !self.services.settings.exchange_ready() {
            return Err(Error::Unavailable);
        }
        if !proof.is_for(account) {
            return Err(Error::Denied);
        }
        self.bind(account, request, Some(proof)).await
    }

    async fn bind(
        &self,
        account: Uuid,
        mut request: ConfirmedRequest,
        proof: Option<&SudoProof>,
    ) -> Result<Record, Error> {
        self.permits(request.change)?;
        let mut tx = self.services.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        restore_lock(&mut tx).await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,47))")
            .bind(account.to_string())
            .execute(&mut *tx)
            .await?;
        if proof.is_some() {
            request.expires_at = super::now(&mut tx)
                .await?
                .checked_add(300)
                .ok_or(Error::Unavailable)?;
        }
        let (destination, sex) = match request.change {
            Change::WorldTransfer {
                destination_world_id,
            } => (Some(destination_world_id), None),
            Change::SexChange { requested_sex } => (None, Some(requested_sex as i16)),
        };
        for id in [
            account,
            request.request_id,
            request.operation_id,
            request.character_id,
            request.source_world_id,
        ]
        .into_iter()
        .chain(destination)
        {
            wire::identifier(&id.to_string())?;
        }
        if destination == Some(request.source_world_id)
            || request.expected_character_revision == 0
            || request.policy_revision == 0
            || request.expires_at == 0
        {
            return Err(Error::BadInput);
        }

        let existing = format!("{RECORD} WHERE r.account_id=$1 AND r.request_id=$2");
        if let Some(row) = sqlx::query(sqlx::AssertSqlSafe(existing))
            .bind(account)
            .bind(request.request_id)
            .fetch_optional(&mut *tx)
            .await?
        {
            let record = decode(&row)?;
            if let Some(proof) = proof {
                request.operation_id = record.request.operation_id;
                request.expires_at = record.request.expires_at;
                proof.revalidate_live(&mut tx).await?;
            }
            if record.request != request {
                return Err(Error::Conflict);
            }
            tx.commit().await?;
            return Ok(record);
        }

        if Authority.state(&mut tx, account).await != AccountState::Active {
            return Err(Error::Denied);
        }
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,46))")
            .bind(request.character_id.to_string())
            .execute(&mut *tx)
            .await?;
        let generation: String = sqlx::query_scalar(
            "SELECT recovery_generation::text FROM bazaar_game_issuer WHERE singleton FOR SHARE",
        )
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
            .execute(&mut *tx)
            .await?;
        if proof.is_some() {
            let state = self
                .services
                .owner_state(&mut tx, account, request.character_id)
                .await?;
            self.services
                .reconcile_placement_in(&mut tx, account, request.character_id, &state)
                .await?;
            if state.lifecycle != "ACTIVE" {
                return Err(Error::Denied);
            }
            if state.character_revision != request.expected_character_revision
                || state.world_id != request.source_world_id
            {
                return Err(Error::Conflict);
            }
            super::check_issuance_budget(&mut tx, account).await?;
        }
        if let Some(destination) = destination {
            // The two distinct route endpoints must both be eligible registered
            // Worlds. Lock them through reserve so policy edits cannot race it.
            let eligible: Vec<Uuid> = sqlx::query_scalar(
                "SELECT id FROM world_status WHERE id IN ($1,$2)
                 AND world_transfer_eligible ORDER BY id FOR SHARE",
            )
            .bind(request.source_world_id)
            .bind(destination)
            .fetch_all(&mut *tx)
            .await?;
            if eligible.len() != 2 {
                return Err(Error::Denied);
            }
        }
        if super::now(&mut tx).await? >= request.expires_at {
            return Err(Error::Denied);
        }
        if super::awaiting_projection(
            &mut tx,
            request.character_id,
            request.expected_character_revision,
        )
        .await?
        {
            return Err(Error::Unavailable);
        }
        if has_conflicting_operation(&mut tx, request.character_id).await?
            || has_bazaar_custody(&mut tx, request.character_id, &generation).await?
        {
            return Err(Error::Conflict);
        }
        let inserted = sqlx::query(
            "INSERT INTO character_placement_requests
             (operation_id,account_id,request_id,character_id,source_world_id,destination_world_id,
              requested_sex,expected_character_revision,policy_revision,expires_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8::text::numeric,$9::text::numeric,$10::text::numeric)
             ON CONFLICT DO NOTHING",
        )
        .bind(request.operation_id)
        .bind(account)
        .bind(request.request_id)
        .bind(request.character_id)
        .bind(request.source_world_id)
        .bind(destination)
        .bind(sex)
        .bind(request.expected_character_revision.to_string())
        .bind(request.policy_revision.to_string())
        .bind(request.expires_at.to_string())
        .execute(&mut *tx)
        .await?;
        if inserted.rows_affected() != 1 {
            return Err(Error::Conflict);
        }

        let reservation_id = if destination.is_some() {
            let id = Uuid::now_v7();
            self.services
                .wallet()
                .reserve_in(&mut tx, id, account, TRANSFER_PRICE)
                .await
                .map_err(wallet_error)?;
            Some(id)
        } else {
            None
        };
        if let Some(proof) = proof {
            let intent = wire::Intent {
                character_id: request.character_id,
                account_id: account,
                expected_character_revision: request.expected_character_revision,
                action: request.change.wire_action(request.source_world_id),
            };
            wire::enqueue_optional_in(
                &mut tx,
                request.operation_id,
                request.request_id,
                request.expires_at,
                &intent,
                codec_capabilities(),
            )
            .await?;
            proof.revalidate_live(&mut tx).await?;
        }
        sqlx::query(
            "INSERT INTO character_placement_orders
             (operation_id,character_id,reservation_id,capture_id,release_id,compensate_id,amount)
             VALUES ($1,$2,$3,$4,$5,$6,$7)",
        )
        .bind(request.operation_id)
        .bind(request.character_id)
        .bind(reservation_id)
        .bind(reservation_id.map(|_| Uuid::now_v7()))
        .bind(reservation_id.map(|_| Uuid::now_v7()))
        .bind(reservation_id.map(|_| Uuid::now_v7()))
        .bind(reservation_id.map(|_| TRANSFER_PRICE))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Record {
            account_id: account,
            request,
            reservation_id,
            state: State::Pending,
            fenced: true,
        })
    }

    /// Apply a verified, operation-bound receipt. The caller qualifies receipt
    /// provenance and recovery generation before mapping a terminal outcome.
    #[cfg(test)]
    pub async fn settle(
        &self,
        operation_id: Uuid,
        outcome: ServiceOutcome,
    ) -> Result<Record, Error> {
        let mut tx = self.services.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        restore_lock(&mut tx).await?;
        lock_payer(&mut tx, operation_id)
            .await?
            .ok_or(Error::NotFound)?;
        let record = self.settle_in(&mut tx, operation_id, outcome).await?;
        tx.commit().await?;
        Ok(record)
    }

    async fn settle_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        operation_id: Uuid,
        outcome: ServiceOutcome,
    ) -> Result<Record, Error> {
        let row = lock_record(tx, operation_id).await?;
        let mut record = decode(&row)?;
        let next = match outcome {
            ServiceOutcome::Committed { character_revision }
                if character_revision > record.request.expected_character_revision =>
            {
                State::Committed { character_revision }
            }
            ServiceOutcome::Committed { .. }
            | ServiceOutcome::Conflict
            | ServiceOutcome::Pending => State::Reconcile,
            ServiceOutcome::Refused { code } if valid_refusal(record.request.change, &code) => {
                State::Refused { code }
            }
            ServiceOutcome::Refused { .. } => return Err(Error::BadInput),
        };
        let captured_replay = matches!(
            (&record.state, &next),
            (State::Compensated { character_revision: original, .. },
             State::Committed { character_revision: replay }) if original == replay
        );
        if record.state == next
            || captured_replay
            || (next == State::Reconcile
                && matches!(
                    record.state,
                    State::Committed { .. } | State::Refused { .. } | State::Compensated { .. }
                ))
        {
            return Ok(record);
        }
        if !matches!(record.state, State::Pending | State::Reconcile) {
            return Err(Error::Conflict);
        }
        let (state, revision, refusal, settlement) = match &next {
            State::Committed { character_revision } => (
                "COMMITTED",
                Some(character_revision.to_string()),
                None,
                Some(("capture_id", true)),
            ),
            State::Refused { code } => (
                "REFUSED",
                None,
                Some(code.as_str()),
                Some(("release_id", false)),
            ),
            State::Reconcile => ("RECONCILE", None, None, None),
            State::Pending | State::Compensated { .. } => return Err(Error::BadInput),
        };
        if let (Some(reservation), Some((key_column, capture))) =
            (record.reservation_id, settlement)
        {
            let key: Uuid = row.try_get(key_column)?;
            self.services
                .wallet()
                .reconcile_own_use_in(tx, key, record.account_id, reservation, capture)
                .await
                .map_err(wallet_error)?;
            if capture {
                oteryn_wallet::reserve_incoming_in(
                    tx,
                    operation_id,
                    record.account_id,
                    row.try_get("amount")?,
                )
                .await
                .map_err(wallet_error)?;
            }
        }
        // A terminal refusal proves no movement. Keep its durable tombstone
        // and release the local service fence so the owner can start afresh.
        let fenced = record.fenced && !matches!(next, State::Refused { .. });
        sqlx::query(
            "UPDATE character_placement_orders SET state=$2,character_revision=$3::text::numeric,
             refusal_code=$4,fenced=$5 WHERE operation_id=$1",
        )
        .bind(operation_id)
        .bind(state)
        .bind(revision)
        .bind(refusal)
        .bind(fenced)
        .execute(&mut **tx)
        .await?;
        record.state = next;
        record.fenced = fenced;
        Ok(record)
    }

    /// Compensate a captured transfer after the caller verifies a current
    /// restore decision proving that placement was lost and this operation
    /// can never commit. Ordinary refusals must enter through `settle`.
    #[cfg(test)]
    pub async fn compensate_after_restore(
        &self,
        operation_id: Uuid,
        code: String,
    ) -> Result<Record, Error> {
        let mut tx = self.services.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        restore_lock(&mut tx).await?;
        lock_payer(&mut tx, operation_id)
            .await?
            .ok_or(Error::NotFound)?;
        let record = self.compensate_in(&mut tx, operation_id, code).await?;
        tx.commit().await?;
        Ok(record)
    }

    async fn compensate_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        operation_id: Uuid,
        code: String,
    ) -> Result<Record, Error> {
        let row = lock_record(tx, operation_id).await?;
        let mut record = decode(&row)?;
        if !valid_refusal(record.request.change, &code) {
            return Err(Error::BadInput);
        }
        let character_revision = match &record.state {
            State::Compensated { .. } => {
                return Ok(record);
            }
            State::Committed { character_revision } if record.reservation_id.is_some() => {
                *character_revision
            }
            _ => return Err(Error::Conflict),
        };
        let compensation_id: Uuid = row.try_get("compensate_id")?;
        let capture_id: Uuid = row.try_get("capture_id")?;
        let amount: i64 = row.try_get("amount")?;
        if !oteryn_wallet::safe_return_in(tx, record.account_id).await? {
            return Err(Error::Denied);
        }
        // Lock the existing Wallet row before consuming its incoming capacity.
        sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
            .bind(record.account_id)
            .fetch_one(&mut **tx)
            .await?;
        let tracked: bool = sqlx::query_scalar(
            "SELECT reason IS NOT DISTINCT FROM 'same-account-service'
             FROM wallet_operations WHERE id=$1 AND kind='reserve'",
        )
        .bind(record.reservation_id)
        .fetch_one(&mut **tx)
        .await?;
        if tracked {
            let capacity = sqlx::query(
                "DELETE FROM wallet_incoming_capacity WHERE id=$1 AND account_id=$2 AND amount=$3",
            )
            .bind(operation_id)
            .bind(record.account_id)
            .bind(amount)
            .execute(&mut **tx)
            .await?;
            if capacity.rows_affected() != 1 {
                return Err(Error::Unavailable);
            }
            // Return the original allocations so the refund preserves lot provenance.
            self.services
                .wallet()
                .refund_own_use_in(tx, compensation_id, record.account_id, capture_id, amount)
                .await
                .map_err(wallet_error)?;
        } else {
            sqlx::query(
                "INSERT INTO wallet_operations(id,kind,account_id,amount,reference_id,reason)
                 VALUES($1,'adjustment',$2,$3,$4,$5)",
            )
            .bind(compensation_id)
            .bind(record.account_id)
            .bind(amount)
            .bind(capture_id)
            .bind(format!("world-transfer:compensate:{operation_id}"))
            .execute(&mut **tx)
            .await?;
            oteryn_wallet::credit_reserved_payout_in(
                tx,
                compensation_id,
                operation_id,
                record.account_id,
                amount,
            )
            .await
            .map_err(wallet_error)?;
        }
        sqlx::query(
            "UPDATE character_placement_orders SET state='COMPENSATED', refusal_code=$2,
             fenced=true WHERE operation_id=$1",
        )
        .bind(operation_id)
        .bind(&code)
        .execute(&mut **tx)
        .await?;
        record.state = State::Compensated {
            character_revision,
            code,
        };
        record.fenced = true;
        Ok(record)
    }

    async fn reconcile_reopened(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        operation: Uuid,
        outcome: ServiceOutcome,
    ) -> Result<Record, Error> {
        let row = lock_record(tx, operation).await?;
        let mut record = decode(&row)?;
        match (&record.state, outcome) {
            (State::Pending | State::Reconcile, outcome) => {
                self.settle_in(tx, operation, outcome).await
            }
            // Current-generation evidence for a reopened operation can only
            // reaffirm a no-commit tombstone. The original hold stays settled.
            (State::Refused { .. } | State::Compensated { .. }, ServiceOutcome::Refused { .. }) => {
                Ok(record)
            }
            (State::Committed { .. }, ServiceOutcome::Committed { character_revision }) => {
                sqlx::query(
                    "UPDATE character_placement_orders SET character_revision=$2::text::numeric,
                     fenced=true WHERE operation_id=$1",
                )
                .bind(operation)
                .bind(character_revision.to_string())
                .execute(&mut **tx)
                .await?;
                record.state = State::Committed { character_revision };
                record.fenced = true;
                Ok(record)
            }
            (State::Committed { .. }, ServiceOutcome::Refused { code }) => {
                // An authenticated terminal refusal on this explicit reopen,
                // in the authorized generation, is Game's no-effect decision.
                if record.reservation_id.is_some() {
                    self.compensate_in(tx, operation, code).await
                } else {
                    sqlx::query(
                        "UPDATE character_placement_orders SET state='REFUSED', character_revision=NULL,
                         refusal_code=$2,fenced=false WHERE operation_id=$1",
                    ).bind(operation).bind(&code).execute(&mut **tx).await?;
                    record.state = State::Refused { code };
                    record.fenced = false;
                    Ok(record)
                }
            }
            _ => Err(Error::Conflict),
        }
    }

    /// Clear the durable service fence after the caller confirms that routing
    /// and admission agree with the current decision and financial disposition.
    /// The expected state binds this acknowledgement to the settled decision.
    #[cfg(test)]
    pub async fn clear_fence(&self, operation_id: Uuid, expected: &State) -> Result<Record, Error> {
        let mut tx = self.services.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        restore_lock(&mut tx).await?;
        let row = lock_record(&mut tx, operation_id).await?;
        let mut record = decode(&row)?;
        if matches!(record.state, State::Pending | State::Reconcile) || &record.state != expected {
            return Err(Error::Conflict);
        }
        sqlx::query(
            "UPDATE character_placement_orders SET fenced=false WHERE operation_id=$1 AND fenced",
        )
        .bind(operation_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        record.fenced = false;
        Ok(record)
    }

    fn permits(&self, change: Change) -> Result<(), Error> {
        let enabled = match change {
            Change::WorldTransfer { .. } => {
                self.flags.world_transfer && self.services.settings.wallet_enabled
            }
            Change::SexChange { .. } => self.flags.sex_change,
        };
        if !self.services.settings.enabled || !enabled {
            return Err(Error::Unavailable);
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
pub(super) struct PlacementClearance {
    pub world: Option<i64>,
    pub sex: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct PlacementDecision {
    source_revision: i64,
    receipt_json: String,
    destination_world_id: Option<Uuid>,
    source_world_id: Uuid,
    requested_sex: Option<i16>,
    compensated: bool,
}

impl PlacementDecision {
    fn receipt_at(&self, authority: &str, cut: u64) -> Result<Option<Value>, Error> {
        let receipt = wire::decode_value(self.receipt_json.as_bytes(), 1024)?;
        super::source(&receipt, authority)?;
        let decided_at = wire::number(wire::string(&receipt, "decided_at")?, false)?;
        Ok((cut >= decided_at).then_some(receipt))
    }
}

fn projection_covers(state: &super::projection::State, receipt: &Value) -> Result<bool, Error> {
    let number = |key| wire::number(wire::string(receipt, key)?, false);
    let epoch = number("projection_epoch")?;
    Ok((state.epoch > epoch
        || (state.epoch == epoch && state.revision >= number("projection_revision")?))
        && state.character_revision >= number("character_revision")?)
}

fn world_clearance(
    mut decisions: impl Iterator<Item = PlacementDecision>,
    authority: &str,
    cut: u64,
    state: &super::projection::State,
) -> Result<Option<i64>, Error> {
    let Some(latest) = decisions.next() else {
        return Ok(None);
    };
    let Some(receipt) = latest.receipt_at(authority, cut)? else {
        return Ok(None);
    };
    let mut rolling_back = latest.compensated;
    let mut expected_world = if rolling_back {
        latest.source_world_id
    } else {
        if !projection_covers(state, &receipt)? {
            return Ok(None);
        }
        latest.destination_world_id.ok_or(Error::Unavailable)?
    };

    // Undo the compensated suffix in reverse publication order. A surviving
    // commit anchors the result. Older fenced decisions still need watermark
    // coverage before they can be cleared with the latest one.
    for decision in decisions {
        let Some(receipt) = decision.receipt_at(authority, cut)? else {
            return Ok(None);
        };
        if rolling_back {
            if decision.destination_world_id != Some(expected_world) {
                return Ok(None);
            }
            if decision.compensated {
                expected_world = decision.source_world_id;
            } else {
                if !projection_covers(state, &receipt)? {
                    return Ok(None);
                }
                rolling_back = false;
            }
        }
    }
    Ok((state.world_id == expected_world).then_some(latest.source_revision))
}

impl Services {
    /// Qualify a receipt against the two independent feeds and the current
    /// route. The owner page can preview this result without a database write.
    pub(super) async fn placement_clearance(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
        character: Uuid,
        state: &super::projection::State,
    ) -> Result<PlacementClearance, Error> {
        let mut clearance = PlacementClearance::default();
        if !placement_fence_exists(tx, account, character).await? {
            return Ok(clearance);
        }
        let Some((world, lcfa_cut, service_cut)) = sqlx::query_as::<_, (Uuid, i64, i64)>(
            "SELECT lc.world_id,f.complete_through,w.complete_through
             FROM account_characters lc JOIN account_character_snapshots s USING(account_id)
             CROSS JOIN account_character_feed f CROSS JOIN character_service_feed w
             WHERE lc.account_id=$1 AND lc.character_id=$2 AND lc.availability='AVAILABLE'
               AND s.projection_epoch=f.highest_epoch AND NOT s.invalid
             FOR SHARE OF lc,s",
        )
        .bind(account)
        .bind(character)
        .fetch_optional(&mut **tx)
        .await?
        else {
            return Ok(clearance);
        };
        if world != state.world_id {
            return Ok(clearance);
        }
        // Keep the latest surviving World commit as a possible anchor and
        // every fenced World decision. A previously cleared compensation is
        // history from an already reconciled placement.
        let decisions = sqlx::query_as::<_, PlacementDecision>(
            "WITH decisions AS (
                SELECT c.source_revision,c.receipt_json,r.destination_world_id,r.source_world_id,
                       r.requested_sex,o.state='COMPENSATED' AS compensated,o.fenced,
                       row_number() OVER (
                           PARTITION BY r.destination_world_id IS NOT NULL,o.state
                           ORDER BY c.source_revision DESC
                       ) AS recency
                FROM character_placement_requests r JOIN character_placement_orders o USING(operation_id)
                JOIN character_commands c ON c.id=o.operation_id
                WHERE r.account_id=$1 AND r.character_id=$2 AND c.state='TERMINAL'
                  AND o.state IN ('COMMITTED','COMPENSATED')
             )
             SELECT source_revision,receipt_json,destination_world_id,source_world_id,requested_sex,compensated
             FROM decisions
             WHERE (destination_world_id IS NOT NULL AND fenced)
                OR (NOT compensated AND recency=1)
             ORDER BY source_revision DESC",
        ).bind(account).bind(character).fetch_all(&mut **tx).await?;
        let cut = u64::try_from(lcfa_cut.min(service_cut)).map_err(|_| Error::Unavailable)?;
        let authority = &self.settings.command_authority;
        let (worlds, sexes): (Vec<_>, Vec<_>) = decisions
            .into_iter()
            .partition(|decision| decision.destination_world_id.is_some());
        if let Some(revision) = world_clearance(worlds.into_iter(), authority, cut, state)? {
            let now = i64::try_from(super::now(tx).await?).map_err(|_| Error::Unavailable)?;
            if oteryn_gameauth::admission::has_ready_world_route(tx, world, now)
                .await
                .map_err(|_| Error::Unavailable)?
            {
                clearance.world = Some(revision);
            }
        }
        if let Some(sex) = sexes.first()
            && sex
                .requested_sex
                .is_some_and(|value| state.sex == Some(value as u64))
            && let Some(receipt) = sex.receipt_at(authority, cut)?
            && projection_covers(state, &receipt)?
        {
            clearance.sex = Some(sex.source_revision);
        }
        Ok(clearance)
    }

    /// Issuance holds restore and publication locks through the evidence
    /// checks, fence update and publication of the next command.
    pub(super) async fn reconcile_placement_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
        character: Uuid,
        state: &super::projection::State,
    ) -> Result<bool, Error> {
        let clearance = self
            .placement_clearance(tx, account, character, state)
            .await?;
        if clearance.world.is_none() && clearance.sex.is_none() {
            return Ok(false);
        }
        let released = sqlx::query(
            "UPDATE character_placement_orders o SET fenced=false
             FROM character_placement_requests r,character_commands c
             WHERE o.operation_id=r.operation_id AND c.id=o.operation_id
               AND r.account_id=$1 AND r.character_id=$2 AND o.fenced
               AND o.state IN ('COMMITTED','COMPENSATED') AND c.state='TERMINAL'
               AND c.source_revision <= CASE WHEN r.destination_world_id IS NOT NULL THEN $3::bigint ELSE $4::bigint END",
        ).bind(account).bind(character).bind(clearance.world).bind(clearance.sex)
            .execute(&mut **tx).await?;
        Ok(released.rows_affected() > 0)
    }
}

async fn placement_fence_exists(
    tx: &mut Transaction<'_, Postgres>,
    account: Uuid,
    character: Uuid,
) -> Result<bool, Error> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM character_placement_requests r
          JOIN character_placement_orders o USING(operation_id)
          WHERE r.account_id=$1 AND r.character_id=$2 AND o.fenced
            AND o.state IN ('COMMITTED','COMPENSATED'))",
    )
    .bind(account)
    .bind(character)
    .fetch_one(&mut **tx)
    .await?)
}

impl Services {
    pub(super) async fn reconcile_expired_placement(&self, operation: Uuid) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        sqlx::query(
            "UPDATE character_placement_orders o SET state='RECONCILE'
             FROM character_placement_requests r
             WHERE o.operation_id=$1 AND r.operation_id=o.operation_id AND o.state='PENDING'
               AND r.expires_at<=extract(epoch FROM clock_timestamp())",
        )
        .bind(operation)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn reconcile_placement_conflict(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        operation: Uuid,
        command: OptionalCommand,
        raw: &str,
    ) -> Result<&'static str, Error> {
        let receipt = OptionalReceipt::decode(codec_capabilities(), command, Some(raw.as_bytes()))?;
        let outcome = ServiceOutcome::try_from(receipt)?;
        if matches!(outcome, ServiceOutcome::Pending | ServiceOutcome::Conflict) {
            return Err(Error::Conflict);
        }
        let store = Store::new(self.clone(), Flags::default());
        let record = store.reconcile_reopened(tx, operation, outcome).await?;
        match record.state {
            State::Committed { .. } if record.reservation_id.is_some() => Ok("SETTLED"),
            State::Refused { .. } if record.reservation_id.is_some() => Ok("RELEASED"),
            State::Compensated { .. } => Ok("COMPENSATED"),
            State::Committed { .. } | State::Refused { .. } => Ok("FREE"),
            State::Pending | State::Reconcile => Err(Error::Conflict),
        }
    }

    pub(super) async fn receive_placement(
        &self,
        command: OptionalCommand,
        raw: &[u8],
    ) -> Result<(), Error> {
        let receipt = OptionalReceipt::decode(codec_capabilities(), command, Some(raw))?;
        let value = match &receipt {
            OptionalReceipt::Committed(v)
            | OptionalReceipt::Conflict(v)
            | OptionalReceipt::Refused { receipt: v, .. } => v,
            OptionalReceipt::Pending => return Err(Error::BadInput),
        };
        super::source(value, &self.settings.command_authority)?;
        let operation = wire::identifier(wire::string(value, "operation_id")?)?;
        let raw = std::str::from_utf8(raw).map_err(|_| Error::BadInput)?;
        let generation = format!(
            "{:020}",
            wire::number(wire::string(value, "recovery_generation")?, false)?
        );
        let store = Store::new(self.clone(), Flags::default());
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        restore_lock(&mut tx).await?;
        let owner = lock_payer(&mut tx, operation).await?;
        sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
            .execute(&mut *tx)
            .await?;
        let command_row: Option<(String, Uuid, String, Option<String>)> = sqlx::query_as(
            "SELECT command,account_id,intent_json,receipt_json
             FROM character_commands WHERE id=$1 FOR UPDATE",
        )
        .bind(operation)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((stored_command, account, intent, existing)) = command_row else {
            super::Restore::alarm_missing_intent(&mut tx, operation).await?;
            tx.commit().await?;
            return Err(Error::NotFound);
        };
        if stored_command != command.command() {
            return Err(Error::Conflict);
        }
        if owner != Some(account) {
            return Err(Error::Unavailable);
        }
        if let Some(existing) = existing {
            return if existing == raw {
                wire::validate_binding(value, &intent)
            } else {
                Err(Error::Conflict)
            };
        }
        if let Err(error) = wire::validate_binding(value, &intent) {
            store
                .settle_in(&mut tx, operation, ServiceOutcome::Pending)
                .await?;
            tx.commit().await?;
            return Err(error);
        }
        let latest: Option<String> = sqlx::query_scalar(
            "SELECT max(new_recovery_generation) FROM character_restore_notices",
        )
        .fetch_one(&mut *tx)
        .await?;
        let outcome = ServiceOutcome::try_from(receipt)?;
        let (reopened, held): (bool, bool) = sqlx::query_as(
            "SELECT EXISTS(SELECT FROM character_restore_reopens
                           WHERE operation_id=$1 AND new_receipt_id IS NULL),
                    EXISTS(SELECT FROM character_restore_queue
                           WHERE operation_id=$1 AND reason='character_authority.operation_conflict'
                             AND resolved_at IS NULL)",
        )
        .bind(operation)
        .fetch_one(&mut *tx)
        .await?;
        if latest.as_ref().is_some_and(|latest| generation < *latest) {
            // Earlier builds left only the alarm. An authenticated replay
            // can restore the missing conflict history, never settle the hold.
            if held && !reopened && outcome == ServiceOutcome::Conflict {
                sqlx::query(
                    "INSERT INTO character_restore_receipts
                     (operation_id,receipt_json,recovery_generation,superseded_at)
                     SELECT $1,$2,$3,clock_timestamp()
                     WHERE NOT EXISTS(SELECT FROM character_restore_receipts
                                      WHERE operation_id=$1 AND recovery_generation=$3)",
                )
                .bind(operation)
                .bind(raw)
                .bind(&generation)
                .execute(&mut *tx)
                .await?;
            }
            store
                .settle_in(&mut tx, operation, ServiceOutcome::Pending)
                .await?;
            tx.commit().await?;
            return Err(Error::Conflict);
        }
        if reopened && latest.as_deref() != Some(generation.as_str()) {
            return Err(Error::Conflict);
        }
        if reopened {
            let conflict: Option<String> = sqlx::query_scalar(
                "SELECT receipt_json FROM character_restore_receipts
                 WHERE operation_id=$1 AND recovery_generation=$2 AND superseded_at IS NOT NULL
                   AND CASE WHEN receipt_json IS JSON OBJECT
                       THEN receipt_json::jsonb->>'result_code'='CHAR_CMD_OPERATION_CONFLICT'
                       ELSE false END
                 ORDER BY id DESC LIMIT 1",
            )
            .bind(operation)
            .bind(&generation)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(conflict) = conflict {
                return if conflict == raw {
                    Ok(())
                } else {
                    Err(Error::Conflict)
                };
            }
        }
        if outcome == ServiceOutcome::Conflict {
            sqlx::query(
                "INSERT INTO character_restore_queue(operation_id,account_id,reason)
                 VALUES($1,$2,'character_authority.operation_conflict')
                 ON CONFLICT (restore_event_id,operation_id,reason) DO UPDATE SET resolved_at=NULL",
            )
            .bind(operation)
            .bind(account)
            .execute(&mut *tx)
            .await?;
            store.settle_in(&mut tx, operation, outcome).await?;
            if reopened {
                // Preserve the contradiction without answering the current reopen.
                sqlx::query(
                    "INSERT INTO character_restore_receipts
                     (operation_id,receipt_json,recovery_generation,superseded_at)
                     VALUES($1,$2,$3,clock_timestamp())",
                )
                .bind(operation)
                .bind(raw)
                .bind(&generation)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                return Ok(());
            }
        } else if held {
            // Only a later authorized reopen can replace a recorded conflict.
            // Keep Wallet and the fence held for the audited staff disposition.
            if !reopened {
                return Err(Error::Conflict);
            }
            let record = decode(&lock_record(&mut tx, operation).await?)?;
            if matches!(
                record.state,
                State::Refused { .. } | State::Compensated { .. }
            ) && matches!(outcome, ServiceOutcome::Committed { .. })
            {
                return Err(Error::Conflict);
            }
        } else {
            let record = if reopened {
                store
                    .reconcile_reopened(&mut tx, operation, outcome)
                    .await?
            } else {
                store.settle_in(&mut tx, operation, outcome).await?
            };
            if !matches!(
                record.state,
                State::Committed { .. } | State::Refused { .. } | State::Compensated { .. }
            ) {
                return Err(Error::Conflict);
            }
        }
        // On first conflict the outbox is terminal solely for immutable evidence
        // and restore classification. Its placement disposition remains held.
        sqlx::query("UPDATE character_commands SET receipt_json=$2,state='TERMINAL',updated_at=clock_timestamp() WHERE id=$1")
            .bind(operation).bind(raw).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
}

async fn lock_payer(
    tx: &mut Transaction<'_, Postgres>,
    operation: Uuid,
) -> Result<Option<Uuid>, Error> {
    Ok(sqlx::query_scalar(
        "SELECT r.account_id FROM character_placement_requests r
         JOIN accounts a ON a.id=r.account_id WHERE r.operation_id=$1 FOR SHARE OF a",
    )
    .bind(operation)
    .fetch_optional(&mut **tx)
    .await?)
}

async fn lock_record(tx: &mut Transaction<'_, Postgres>, operation: Uuid) -> Result<PgRow, Error> {
    let query = format!("{RECORD} WHERE r.operation_id=$1 FOR UPDATE OF o");
    sqlx::query(sqlx::AssertSqlSafe(query))
        .bind(operation)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(Error::NotFound)
}

fn revision(row: &PgRow, column: &str) -> Result<u64, Error> {
    row.try_get::<&str, _>(column)?
        .parse()
        .map_err(|_| Error::Unavailable)
}

fn decode(row: &PgRow) -> Result<Record, Error> {
    let change = match (
        row.try_get("destination_world_id")?,
        row.try_get::<Option<i16>, _>("requested_sex")?,
    ) {
        (Some(destination_world_id), None) => Change::WorldTransfer {
            destination_world_id,
        },
        (None, Some(1)) => Change::SexChange {
            requested_sex: Sex::Female,
        },
        (None, Some(2)) => Change::SexChange {
            requested_sex: Sex::Male,
        },
        _ => return Err(Error::Unavailable),
    };
    let state = match row.try_get::<&str, _>("state")? {
        "PENDING" => State::Pending,
        "RECONCILE" => State::Reconcile,
        "COMMITTED" => State::Committed {
            character_revision: revision(row, "result_revision")?,
        },
        "COMPENSATED" => State::Compensated {
            character_revision: revision(row, "result_revision")?,
            code: row.try_get("refusal_code")?,
        },
        "REFUSED" => State::Refused {
            code: row.try_get("refusal_code")?,
        },
        _ => return Err(Error::Unavailable),
    };
    Ok(Record {
        account_id: row.try_get("account_id")?,
        request: ConfirmedRequest {
            request_id: row.try_get("request_id")?,
            operation_id: row.try_get("operation_id")?,
            character_id: row.try_get("character_id")?,
            source_world_id: row.try_get("source_world_id")?,
            change,
            expected_character_revision: revision(row, "expected_revision")?,
            policy_revision: revision(row, "policy")?,
            expires_at: revision(row, "expiry")?,
        },
        reservation_id: row.try_get("reservation_id")?,
        state,
        fenced: row.try_get("fenced")?,
    })
}

fn valid_refusal(change: Change, code: &str) -> bool {
    match code {
        "CHAR_CMD_INTENT_INVALID"
        | "CHAR_CMD_INTENT_EXPIRED"
        | "CHAR_CMD_UNSUPPORTED"
        | "CHAR_CMD_ACCOUNT_NOT_ELIGIBLE"
        | "CHAR_CMD_CHARACTER_NOT_FOUND"
        | "CHAR_CMD_OWNER_MISMATCH"
        | "CHAR_CMD_CHARACTER_IN_SESSION"
        | "CHAR_CMD_STALE_PRECONDITION"
        | "CHAR_CMD_LIFECYCLE_CONFLICT" => true,
        "CHAR_CMD_WORLD_NOT_ACCEPTED"
        | "CHAR_CMD_CHARACTER_NOT_TRANSFERABLE"
        | "CHAR_CMD_HOUSING_NOT_PREPARED" => matches!(change, Change::WorldTransfer { .. }),
        "CHAR_CMD_SEX_CHANGE_NOT_ALLOWED" => matches!(change, Change::SexChange { .. }),
        _ => false,
    }
}

#[cfg(test)]
#[path = "world_transfer_tests.rs"]
mod tests;
