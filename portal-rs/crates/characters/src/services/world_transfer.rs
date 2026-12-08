//! Persistence for confirmed character service quotes and qualified Game outcomes.
use super::{Authority, Services, has_bazaar_custody, has_conflicting_operation, restore_lock};
use super::{wallet_error, wire};
use crate::commands::Error;
use oteryn_wallet::{AccountState, AccountStateReader};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use uuid::Uuid;

const TRANSFER_PRICE: i64 = 750;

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

    /// The caller supplies the authenticated account and the exact confirmed
    /// quote from Game. The quote must already prove ownership, offline state,
    /// and command capability (including the transfer logout barrier capability).
    pub async fn bind_request(
        &self,
        account: Uuid,
        request: ConfirmedRequest,
    ) -> Result<Record, Error> {
        let (destination, sex) = match request.change {
            Change::WorldTransfer {
                destination_world_id,
            } => (Some(destination_world_id), None),
            Change::SexChange { requested_sex } => (None, Some(requested_sex as i16)),
        };
        self.permits(request.change)?;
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

        let mut tx = self.services.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        restore_lock(&mut tx).await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,47))")
            .bind(account.to_string())
            .execute(&mut *tx)
            .await?;
        let existing = format!("{RECORD} WHERE r.account_id=$1 AND r.request_id=$2");
        if let Some(row) = sqlx::query(sqlx::AssertSqlSafe(existing))
            .bind(account)
            .bind(request.request_id)
            .fetch_optional(&mut *tx)
            .await?
        {
            let record = decode(&row)?;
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
        let fenced = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM character_placement_orders WHERE character_id=$1 AND fenced)",
        )
        .bind(request.character_id)
        .fetch_one(&mut *tx)
        .await?;
        if super::awaiting_projection(
            &mut tx,
            request.character_id,
            request.expected_character_revision,
        )
        .await?
        {
            return Err(Error::Unavailable);
        }
        if fenced
            || has_conflicting_operation(&mut tx, request.character_id).await?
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
    /// provenance, recovery generation, and any logout barrier before mapping
    /// to a terminal outcome. Pending and conflicting evidence keep the fence.
    pub async fn settle(
        &self,
        operation_id: Uuid,
        outcome: ServiceOutcome,
    ) -> Result<Record, Error> {
        let mut tx = self.services.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        restore_lock(&mut tx).await?;
        let row = lock_record(&mut tx, operation_id).await?;
        let mut record = decode(&row)?;
        self.permits(record.request.change)?;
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
            tx.commit().await?;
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
                .reconcile_own_use_in(&mut tx, key, record.account_id, reservation, capture)
                .await
                .map_err(wallet_error)?;
            if capture {
                oteryn_wallet::reserve_incoming_in(
                    &mut tx,
                    operation_id,
                    record.account_id,
                    row.try_get("amount")?,
                )
                .await
                .map_err(wallet_error)?;
            }
        }
        sqlx::query(
            "UPDATE character_placement_orders SET state=$2,character_revision=$3::text::numeric,
             refusal_code=$4 WHERE operation_id=$1",
        )
        .bind(operation_id)
        .bind(state)
        .bind(revision)
        .bind(refusal)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        record.state = next;
        Ok(record)
    }

    /// Compensate a captured transfer after the caller verifies a current
    /// restore decision proving that placement was lost and this operation
    /// can never commit. Ordinary refusals must enter through `settle`.
    pub async fn compensate_after_restore(
        &self,
        operation_id: Uuid,
        code: String,
    ) -> Result<Record, Error> {
        let mut tx = self.services.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        restore_lock(&mut tx).await?;
        let row = lock_record(&mut tx, operation_id).await?;
        let mut record = decode(&row)?;
        self.permits(record.request.change)?;
        if !valid_refusal(record.request.change, &code) {
            return Err(Error::BadInput);
        }
        let character_revision = match &record.state {
            State::Compensated { .. } => {
                tx.commit().await?;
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
        if !oteryn_wallet::safe_return_in(&mut tx, record.account_id).await? {
            return Err(Error::Denied);
        }
        // Lock the existing Wallet row before consuming its incoming capacity.
        sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
            .bind(record.account_id)
            .fetch_one(&mut *tx)
            .await?;
        let tracked: bool = sqlx::query_scalar(
            "SELECT reason IS NOT DISTINCT FROM 'same-account-service'
             FROM wallet_operations WHERE id=$1 AND kind='reserve'",
        )
        .bind(record.reservation_id)
        .fetch_one(&mut *tx)
        .await?;
        if tracked {
            let capacity = sqlx::query(
                "DELETE FROM wallet_incoming_capacity WHERE id=$1 AND account_id=$2 AND amount=$3",
            )
            .bind(operation_id)
            .bind(record.account_id)
            .bind(amount)
            .execute(&mut *tx)
            .await?;
            if capacity.rows_affected() != 1 {
                return Err(Error::Unavailable);
            }
            // Return the original allocations so the refund preserves lot provenance.
            self.services
                .wallet()
                .refund_own_use_in(
                    &mut tx,
                    compensation_id,
                    record.account_id,
                    capture_id,
                    amount,
                )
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
            .execute(&mut *tx)
            .await?;
            oteryn_wallet::credit_reserved_payout_in(
                &mut tx,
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
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        record.state = State::Compensated {
            character_revision,
            code,
        };
        record.fenced = true;
        Ok(record)
    }

    /// Clear the durable service fence after the caller confirms that routing
    /// and admission agree with the current decision and financial disposition.
    /// The expected state binds this acknowledgement to the settled decision.
    pub async fn clear_fence(&self, operation_id: Uuid, expected: &State) -> Result<Record, Error> {
        let mut tx = self.services.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        restore_lock(&mut tx).await?;
        let row = lock_record(&mut tx, operation_id).await?;
        let mut record = decode(&row)?;
        self.permits(record.request.change)?;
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
