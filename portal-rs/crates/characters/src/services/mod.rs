//! Owner-only character services. Game remains the lifecycle and name authority.
mod browser;
pub mod namelock;
pub(crate) use browser::{DeletionOutcome, browser_enabled, text as browser_text};
pub(crate) mod operator;
mod projection;
#[cfg(test)]
mod tests;
mod transport;
pub mod world_transfer;
pub use crate::commands::services::{Action, Intent};
use crate::{
    commands::{self, Error, services as wire},
    restore::Restore,
};
pub use browser::{SudoProof, show, submit};
pub use operator::{operator_status, operator_status_available};
use oteryn_wallet::{AccountStateReader, AuditHook, Ledger, TransferBlockCheck, WalletFlags};
pub use projection::StaffView;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, Postgres, Row, Transaction};
pub use transport::PROJECTION_GROUP;
pub use transport::router;
use uuid::Uuid;

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub enabled: bool,
    pub schedule_deletion: bool,
    pub cancel_deletion: bool,
    pub rename: bool,
    pub namelock: bool,
    pub placement: world_transfer::Flags,
    pub projection_enabled: bool,
    /// Keep exchange enabled to drain outstanding commands when submissions stop.
    pub exchange_enabled: bool,
    pub wallet_enabled: bool,
    pub command_authority: String,
    pub projection_authority: String,
    /// Explicitly qualified clock bound and freshness; absent denies.
    pub clock_uncertainty_seconds: Option<u16>,
    pub freshness_seconds: Option<u16>,
    pub rename_price: Option<Price>,
}
#[derive(Debug, Clone)]
pub struct Price {
    pub product_id: String,
    pub version: i32,
    pub coins: i64,
}
impl Settings {
    pub fn namelock_ready(&self, projection: &Self) -> bool {
        self.permits(&Action::Rename {
            requested_name: String::new(),
        }) && projection.projection_ready()
            && self.projection_authority == projection.projection_authority
    }

    fn projection_ready(&self) -> bool {
        self.projection_enabled
            && valid_authority(&self.projection_authority)
            && self.clock_uncertainty_seconds.is_some()
            && self.freshness_seconds.is_some_and(|v| v > 0 && v <= 30)
    }
    pub fn exchange_ready(&self) -> bool {
        self.exchange_enabled && valid_authority(&self.command_authority)
    }

    fn permits(&self, action: &Action) -> bool {
        self.enabled
            && self.projection_ready()
            && self.exchange_ready()
            && match action {
                Action::Schedule => self.schedule_deletion && self.cancel_deletion,
                Action::Cancel { .. } => self.cancel_deletion,
                Action::Rename { .. } => self.rename && self.wallet_enabled,
            }
    }
}
#[derive(Debug, Clone)]
pub struct Services {
    pool: PgPool,
    coin_maturity: bool,
    pub settings: Settings,
}
#[derive(Debug, Clone)]
pub struct Request {
    pub accepted_price: Option<i64>,
    pub request_id: Uuid,
    pub character_id: Uuid,
    pub action: Action,
}
/// The character name and revision the owner saw and confirmed.
#[derive(Debug, Clone)]
pub struct OwnerConfirmation {
    pub name: String,
    pub revision: u64,
}

#[derive(serde::Serialize)]
struct DeletionConfirmation {
    name: String,
    revision: u64,
}

#[derive(Clone)]
struct RenameConfirmation {
    lock_quote: Option<String>,
    name: String,
    revision: u64,
}

impl Request {
    fn is_deletion(&self) -> bool {
        matches!(self.action, Action::Schedule | Action::Cancel { .. })
    }
}

#[derive(Debug, Clone)]
pub struct Authority;
impl AccountStateReader for Authority {
    async fn safe_return(
        &self,
        db: &mut sqlx::PgConnection,
        account: uuid::Uuid,
    ) -> oteryn_wallet::AccountState {
        match oteryn_wallet::safe_return_in(db, account).await {
            Ok(true) => oteryn_wallet::AccountState::Active,
            Ok(false) => oteryn_wallet::AccountState::Inactive,
            Err(_) => oteryn_wallet::AccountState::Unavailable,
        }
    }

    async fn state(&self, conn: &mut PgConnection, account: Uuid) -> oteryn_wallet::AccountState {
        match oteryn_wallet::value_eligible_in(conn, account).await {
            Ok(true) => oteryn_wallet::AccountState::Active,
            Ok(false) => oteryn_wallet::AccountState::Inactive,
            Err(_) => oteryn_wallet::AccountState::Unknown,
        }
    }
}
impl TransferBlockCheck for Authority {
    async fn permission(&self, _: &mut PgConnection, _: Uuid) -> oteryn_wallet::TransferPermission {
        oteryn_wallet::TransferPermission::Unknown
    }
}
impl AuditHook for Authority {
    async fn adjustment(&self, _: &mut PgConnection, _: &oteryn_wallet::AdjustmentAudit) -> bool {
        false
    }
}
type Wallet = Ledger<Authority, Authority, Authority>;
impl Services {
    pub fn new(pool: PgPool, settings: Settings) -> Self {
        Self {
            pool,
            coin_maturity: oteryn_wallet::coin_maturity_enabled(),
            settings,
        }
    }
    async fn latest_game_time(&self, tx: &mut Transaction<'_, Postgres>) -> Result<u64, Error> {
        let bound = self
            .settings
            .clock_uncertainty_seconds
            .ok_or(Error::Unavailable)?;
        now(tx)
            .await?
            .checked_add(u64::from(bound))
            .ok_or(Error::Unavailable)
    }

    async fn rename_issuance_open(tx: &mut Transaction<'_, Postgres>) -> Result<bool, Error> {
        // The v2 producer cannot prove freshness in a restored scope. A
        // reconciled notice still permits drain, but never opens fresh issuance.
        Ok(
            sqlx::query_scalar("SELECT NOT EXISTS (SELECT FROM character_restore_notices)")
                .fetch_one(&mut **tx)
                .await?,
        )
    }

    async fn rename_cooldown_elapsed(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        character: Uuid,
    ) -> Result<bool, Error> {
        let uncertainty = u64::from(
            self.settings
                .clock_uncertainty_seconds
                .ok_or(Error::Unavailable)?,
        );
        let earliest_game_time = now(tx)
            .await?
            .checked_sub(uncertainty)
            .ok_or(Error::Unavailable)?;
        // Use the authoritative decision time and the policy bound to each
        // order. Retries and delayed settlement cannot move the deadline.
        Ok(sqlx::query_scalar(
            "SELECT NOT EXISTS (
                 SELECT FROM character_service_orders o
                 JOIN character_commands c ON c.id=o.operation_id
                 WHERE o.character_id=$1 AND c.command='RenameCharacter'
                   AND c.receipt_json::jsonb->>'outcome'='COMMITTED'
                   AND (c.receipt_json::jsonb->>'decided_at')::numeric
                       + COALESCE(o.rename_cooldown_seconds,86400) > $2::text::numeric
             )",
        )
        .bind(character)
        .bind(earliest_game_time.to_string())
        .fetch_one(&mut **tx)
        .await?)
    }

    fn wallet(&self) -> Wallet {
        Ledger::new(
            self.pool.clone(),
            WalletFlags {
                enabled: self.settings.wallet_enabled,
            },
            Authority,
            Authority,
            Authority,
        )
        .with_coin_maturity(self.coin_maturity)
    }
    pub(crate) async fn reconcile_reserved_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        settlement: Uuid,
        payer: Uuid,
        reservation: Uuid,
        committed: bool,
    ) -> Result<&'static str, Error> {
        self.wallet()
            .reconcile_own_use_in(tx, settlement, payer, reservation, committed)
            .await
            .map_err(wallet_error)?;
        Ok(if committed { "SETTLED" } else { "RELEASED" })
    }

    /// The actor comes exclusively from the authenticated server session. All writes
    /// including coin reservation and command issuance share this transaction.
    pub async fn request(
        &self,
        actor: Uuid,
        request: Request,
    ) -> Result<commands::CommandStatus, Error> {
        self.request_in_session(actor, request, None, None).await
    }

    /// Issues a request bound to the owner-confirmed name and revision, as the browser
    /// does. Rename binds them as a [`RenameConfirmation`]; schedule and cancel bind
    /// them as a [`DeletionConfirmation`]. Used by trusted non-browser callers.
    pub async fn request_with_owner_confirmation(
        &self,
        actor: Uuid,
        request: Request,
        confirmation: OwnerConfirmation,
    ) -> Result<commands::CommandStatus, Error> {
        let OwnerConfirmation { name, revision } = confirmation;
        if request.is_deletion() {
            self.request_confirmed(
                actor,
                request,
                None,
                Some(DeletionConfirmation { name, revision }),
            )
            .await
        } else {
            self.request_in_session(
                actor,
                request,
                None,
                Some(&RenameConfirmation {
                    name,
                    revision,
                    lock_quote: None,
                }),
            )
            .await
        }
    }

    async fn request_in_session(
        &self,
        actor: Uuid,
        request: Request,
        proof: Option<&SudoProof>,
        confirmation: Option<&RenameConfirmation>,
    ) -> Result<commands::CommandStatus, Error> {
        self.issue(actor, request, proof, confirmation, None).await
    }

    async fn request_confirmed(
        &self,
        actor: Uuid,
        request: Request,
        proof: Option<&SudoProof>,
        confirmation: Option<DeletionConfirmation>,
    ) -> Result<commands::CommandStatus, Error> {
        self.issue(actor, request, proof, None, confirmation.as_ref())
            .await
    }

    async fn issue(
        &self,
        actor: Uuid,
        request: Request,
        proof: Option<&SudoProof>,
        confirmation: Option<&RenameConfirmation>,
        deletion_confirmation: Option<&DeletionConfirmation>,
    ) -> Result<commands::CommandStatus, Error> {
        if !self.settings.permits(&request.action) {
            return Err(Error::Unavailable);
        }
        wire::identifier(&actor.to_string())?;
        wire::identifier(&request.request_id.to_string())?;
        wire::identifier(&request.character_id.to_string())?;
        let mut binding = format!(
            "{}:{}",
            action_json(&request.action)?,
            request
                .accepted_price
                .map(|n| n.to_string())
                .unwrap_or_default()
        );
        if let Some(confirmed) = deletion_confirmation {
            let bytes = serde_json::to_vec(confirmed).map_err(|_| Error::BadInput)?;
            binding.push(':');
            binding.push_str(&hex::encode(Sha256::digest(bytes)));
        }
        let confirmation = if matches!(request.action, Action::Rename { .. }) {
            let confirmation = confirmation.ok_or(Error::BadInput)?;
            wire::display_name(&confirmation.name)?;
            if confirmation.revision == 0 {
                return Err(Error::BadInput);
            }
            binding.push_str(&format!(":{}:{}", confirmation.revision, confirmation.name));
            if let Some(quote) = &confirmation.lock_quote {
                binding.push_str(&format!(":namelock:{quote}"));
            }
            Some(confirmation)
        } else {
            None
        };
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        restore_lock(&mut tx).await?;
        // Account lock bounds submission rate across different characters.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,47))")
            .bind(actor.to_string())
            .execute(&mut *tx)
            .await?;
        // Same character lock across accounts also serializes old-owner requests.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,46))")
            .bind(request.character_id.to_string())
            .execute(&mut *tx)
            .await?;
        if Authority.state(&mut tx, actor).await != oteryn_wallet::AccountState::Active {
            return Err(Error::Denied);
        }
        if let Some(row)=sqlx::query("SELECT o.account_id,o.character_id,o.action_json,c.id,c.command,c.intent_json,c.receipt_json FROM character_service_orders o JOIN character_commands c ON c.id=o.operation_id WHERE o.request_id=$1").bind(request.request_id).fetch_optional(&mut *tx).await? {
            if row.try_get::<Uuid,_>("account_id")?!=actor || row.try_get::<Uuid,_>("character_id")?!=request.character_id || row.try_get::<String,_>("action_json")?!=binding { return Err(Error::Conflict); }
            if let Some(proof) = proof { proof.revalidate(&mut tx).await?; }
            return Ok(commands::CommandStatus{operation_id:row.try_get("id")?,command:row.try_get("command")?,intent_json:row.try_get("intent_json")?,receipt_json:row.try_get("receipt_json")?});
        }
        // After the replay lookup, so an order accepted earlier still answers, and
        // before the wallet, so a refused name costs nothing.
        if let Action::Rename { requested_name } = &request.action
            && crate::name_policy::check(requested_name).is_err()
        {
            return Err(Error::NameNotAllowed);
        }
        if matches!(request.action, Action::Schedule) && deletion_restore_hold(&mut tx).await? {
            return Err(Error::Unavailable);
        }
        if self.settings.namelock && confirmation.is_some() {
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 20261222))")
                .bind(request.character_id.to_string())
                .execute(&mut *tx)
                .await?;
        }
        // Bazaar custody writers take the issuer row before Character publication.
        // Read custody in a separate statement after waiting for those writers.
        let bazaar_generation: String = sqlx::query_scalar(
            "SELECT recovery_generation::text FROM bazaar_game_issuer WHERE singleton FOR SHARE",
        )
        .fetch_one(&mut *tx)
        .await?;
        // Publication precedes existing recovery credits and wallet effects on
        // both issuance and receipt paths. Never wait on it with a credit held.
        sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
            .execute(&mut *tx)
            .await?;
        if confirmation.is_some() && !Self::rename_issuance_open(&mut tx).await? {
            return Err(Error::Unavailable);
        }
        let state = self
            .owner_state(&mut tx, actor, request.character_id)
            .await?;
        let (confirmed_name, expected_character_revision) = if request.is_deletion() {
            let confirmed = deletion_confirmation.ok_or(Error::BadInput)?;
            (confirmed.name.as_str(), confirmed.revision)
        } else {
            let confirmed = confirmation.ok_or(Error::BadInput)?;
            (confirmed.name.as_str(), confirmed.revision)
        };
        if state.name != confirmed_name || state.character_revision != expected_character_revision {
            return Err(Error::Conflict);
        }
        let released_placement = self
            .reconcile_placement_in(&mut tx, actor, request.character_id, &state)
            .await?;
        check_issuance_budget(&mut tx, actor).await?;
        state.permits(&request.action, self.latest_game_time(&mut tx).await?)?;
        if awaiting_projection(&mut tx, request.character_id, state.character_revision).await? {
            return Err(Error::Unavailable);
        }
        if has_conflicting_operation(&mut tx, request.character_id).await?
            || has_bazaar_custody(&mut tx, request.character_id, &bazaar_generation).await?
        {
            return Err(Error::Conflict);
        }
        let claim = if let (Some(confirmed), Action::Rename { requested_name }) =
            (confirmation, &request.action)
        {
            if self.settings.namelock
                && (state.name.eq_ignore_ascii_case(requested_name)
                    || namelock::rename_blocked(&mut tx, request.character_id).await?)
            {
                return Err(Error::Conflict);
            }
            self.name_lock(&mut tx, request.character_id)
                .await?
                .confirm(confirmed.lock_quote.as_deref(), request.accepted_price)?
        } else {
            None
        };
        let rename_policy = if matches!(request.action, Action::Rename { .. }) {
            if claim.is_none()
                && !self
                    .rename_cooldown_elapsed(&mut tx, request.character_id)
                    .await?
            {
                return Err(Error::Conflict);
            }
            Some(
                sqlx::query_as::<_, (i64, i32)>(
                    "SELECT revision,duration_seconds FROM character_rename_cooldown_policies
                 ORDER BY revision DESC LIMIT 1",
                )
                .fetch_one(&mut *tx)
                .await?,
            )
        } else {
            None
        };
        let mut credit = None;
        let mut reservation = None;
        let mut price = None;
        if claim.is_none() && matches!(request.action, Action::Rename { .. }) {
            let accepted_price = request
                .accepted_price
                .filter(|n| *n >= 0)
                .ok_or(Error::BadInput)?;
            credit=sqlx::query_scalar::<_,Uuid>("SELECT operation_id FROM character_service_orders WHERE account_id=$1 AND character_id=$2 AND financial_state='RECOVERY_REQUIRED' AND credit_used_by IS NULL ORDER BY created_at LIMIT 1 FOR UPDATE")
                .bind(actor).bind(request.character_id).fetch_optional(&mut *tx).await?;
            if credit.is_none() {
                let p = self
                    .settings
                    .rename_price
                    .clone()
                    .ok_or(Error::Unavailable)?;
                if accepted_price != p.coins {
                    return Err(Error::Conflict);
                }
                if !p.valid() {
                    return Err(Error::Unavailable);
                }
                let id = Uuid::now_v7();
                self.wallet()
                    .reserve_in(&mut tx, id, actor, p.coins)
                    .await
                    .map_err(wallet_error)?;
                reservation = Some(id);
                price = Some(p);
            }
        }
        let intent = Intent {
            character_id: request.character_id,
            account_id: actor,
            expected_character_revision,
            action: request.action,
        };
        let command = wire::enqueue_in(
            &mut tx,
            Uuid::now_v7(),
            &format!("character-service:{}", request.request_id),
            &intent,
        )
        .await?;
        sqlx::query("INSERT INTO character_service_orders(operation_id,account_id,character_id,request_id,action_json,product_id,product_version,amount,reservation_id,settlement_id,financial_state,credit_from,intent_digest) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)")
            .bind(command.operation_id).bind(actor).bind(request.character_id).bind(request.request_id).bind(binding).bind(price.as_ref().map(|p|&p.product_id)).bind(price.as_ref().map(|p|p.version)).bind(price.as_ref().map(|p|p.coins)).bind(reservation).bind(Uuid::now_v7()).bind(if reservation.is_some(){"RESERVED"}else{"FREE"}).bind(credit).bind(Sha256::digest(command.intent_json.as_bytes()).to_vec()).execute(&mut *tx).await?;
        if let (Some((revision, duration)), Some(confirmed)) = (rename_policy, confirmation) {
            sqlx::query(
                "UPDATE character_service_orders
                 SET rename_cooldown_policy_revision=$2,rename_cooldown_seconds=$3,rename_confirmed_name=$4
                 WHERE operation_id=$1",
            )
            .bind(command.operation_id)
            .bind(revision)
            .bind(duration)
            .bind(&confirmed.name)
            .execute(&mut *tx)
            .await?;
        }
        if let Some((stream, revision)) = claim {
            sqlx::query(
                "UPDATE character_service_orders SET namelock_stream_id=$2,
                namelock_revision=$3,namelock_claim='pending' WHERE operation_id=$1",
            )
            .bind(command.operation_id)
            .bind(stream)
            .bind(revision)
            .execute(&mut *tx)
            .await?;
        }
        if let Some(credit) = credit {
            sqlx::query("UPDATE character_service_orders SET credit_used_by=$2,updated_at=now() WHERE operation_id=$1").bind(credit).bind(command.operation_id).execute(&mut *tx).await?;
        }
        // Check after all issuance waits. Revocation rolls back the pending
        // wallet and command writes, and the session lock lasts through commit.
        if let Some(proof) = proof {
            if released_placement {
                proof.revalidate_live(&mut tx).await?;
            } else {
                proof.revalidate(&mut tx).await?;
            }
        }
        tx.commit().await?;
        Ok(command)
    }
    /// Called by the purpose-bound private router. Receipt, settlement and restore
    /// history commit together. Missing receipts never release a reservation.
    pub async fn receive(&self, raw: &[u8]) -> Result<(), Error> {
        if !self.settings.exchange_enabled {
            return Err(Error::Unavailable);
        }
        let envelope = wire::parse(raw, "PublishCharacterCommandReceiptV2", 1024)?;
        if let Some(command) = wire::OptionalCommand::from_wire(wire::string(&envelope, "command")?)
        {
            return self.receive_placement(command, raw).await;
        }
        let v = wire::receipt(raw)?;
        source(&v, &self.settings.command_authority)?;
        let id = wire::identifier(wire::string(&v, "operation_id")?)?;
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        restore_lock(&mut tx).await?;
        // Locate immutable ownership without a row lock, then prepare identity
        // and the shared publication protocol before retaining the command.
        let order_account = || {
            sqlx::query_scalar::<_, Uuid>(
                "SELECT account_id FROM character_service_orders WHERE operation_id=$1",
            )
            .bind(id)
        };
        let Some(account) = order_account().fetch_optional(&mut *tx).await? else {
            sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
                .execute(&mut *tx)
                .await?;
            if order_account().fetch_optional(&mut *tx).await?.is_some() {
                // Issuance committed while we waited. Retry with the account lock first.
                return Err(Error::Unavailable);
            }
            // A wrong-version receipt for a known command is still refused,
            // but only an absent intent warrants the restore alarm.
            let known: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT FROM character_commands WHERE id=$1)")
                    .bind(id)
                    .fetch_one(&mut *tx)
                    .await?;
            if known {
                return Err(Error::NotFound);
            }
            Restore::alarm_missing_intent(&mut tx, id).await?;
            tx.commit().await?;
            return Err(Error::NotFound);
        };
        sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE")
            .bind(account)
            .execute(&mut *tx)
            .await?;
        sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
            .execute(&mut *tx)
            .await?;
        let row=sqlx::query("SELECT c.intent_json,c.receipt_json,o.account_id,o.character_id,o.reservation_id,o.settlement_id,o.financial_state,o.credit_from,o.credit_used_by,o.rename_confirmed_name,
            EXISTS(SELECT 1 FROM character_restore_queue q WHERE q.operation_id=c.id AND q.reason='character_authority.operation_conflict' AND q.resolved_at IS NULL) AS held,
            EXISTS(SELECT 1 FROM character_restore_reopens r WHERE r.operation_id=c.id AND r.new_receipt_id IS NULL) AS reopened
            FROM character_commands c JOIN character_service_orders o ON o.operation_id=c.id WHERE c.id=$1 FOR UPDATE OF c,o").bind(id).fetch_optional(&mut *tx).await?.ok_or(Error::NotFound)?;
        if row.try_get::<Uuid, _>("account_id")? != account {
            return Err(Error::Conflict);
        }
        let intent: String = row.try_get("intent_json")?;
        let existing: Option<String> = row.try_get("receipt_json")?;
        let binding = wire::validate_binding(&v, &intent);
        if existing
            .as_ref()
            .is_some_and(|stored| stored.as_bytes() == raw)
        {
            return binding;
        }
        // A differing terminal receipt is a conflict. Only a bound receipt can
        // record a stale-generation alarm.
        binding.map_err(|error| {
            if existing.is_some() {
                Error::Conflict
            } else {
                error
            }
        })?;
        if wire::string(&v, "command")? == wire::RENAME
            && wire::string(&v, "outcome")? == "COMMITTED"
            && let Some(confirmed) = row.try_get::<Option<String>, _>("rename_confirmed_name")?
            && wire::string(&v, "previous_name")? != confirmed
        {
            return Err(Error::Conflict);
        }
        let generation = format!(
            "{:020}",
            wire::number(wire::string(&v, "recovery_generation")?, false)?
        );
        let latest: Option<String> = sqlx::query_scalar(
            "SELECT max(new_recovery_generation) FROM character_restore_notices",
        )
        .fetch_one(&mut *tx)
        .await?;
        if latest.is_some_and(|g| generation < g) {
            if wire::string(&v, "command")? == wire::RENAME
                && wire::string(&v, "result_code")? != "CHAR_CMD_OPERATION_CONFLICT"
            {
                let evidence = std::str::from_utf8(raw).map_err(|_| Error::BadInput)?;
                sqlx::query(
                    "INSERT INTO character_restore_receipts
                     (operation_id,receipt_json,recovery_generation,superseded_at)
                     SELECT $1,$2,$3,clock_timestamp()
                     WHERE NOT EXISTS (
                        SELECT FROM character_restore_receipts
                        WHERE operation_id=$1 AND receipt_json=$2 AND recovery_generation=$3
                     )",
                )
                .bind(id)
                .bind(evidence)
                .bind(&generation)
                .execute(&mut *tx)
                .await?;
            }
            sqlx::query(
                "INSERT INTO character_restore_queue(operation_id,account_id,reason)
                 VALUES ($1,$2,'character_authority.command_receipt_lost_to_restore')
                 ON CONFLICT DO NOTHING",
            )
            .bind(id)
            .bind(account)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Err(Error::Conflict);
        }
        if existing.is_some() {
            return Err(Error::Conflict);
        }
        let reopened: bool = row.try_get("reopened")?;
        if reopened {
            let evidence: Option<String> = sqlx::query_scalar(
                "SELECT receipt_json FROM character_restore_receipts
                 WHERE operation_id=$1 AND recovery_generation=$2 AND superseded_at IS NOT NULL
                   AND CASE WHEN receipt_json IS JSON OBJECT
                       THEN receipt_json::jsonb->>'result_code'='CHAR_CMD_OPERATION_CONFLICT'
                       ELSE false END
                 ORDER BY id DESC LIMIT 1",
            )
            .bind(id)
            .bind(&generation)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(existing) = evidence {
                return if existing.as_bytes() == raw {
                    Ok(())
                } else {
                    Err(Error::Conflict)
                };
            }
        }
        let committed = wire::string(&v, "outcome")? == "COMMITTED";
        let financial: String = row.try_get("financial_state")?;
        let mut next = financial.clone();
        let contradictory = wire::string(&v, "result_code")? == "CHAR_CMD_OPERATION_CONFLICT";
        let raw = std::str::from_utf8(raw).map_err(|_| Error::BadInput)?;
        if contradictory {
            sqlx::query("INSERT INTO character_restore_queue(operation_id,account_id,reason) VALUES ($1,$2,'character_authority.operation_conflict') ON CONFLICT (restore_event_id,operation_id,reason) DO UPDATE SET resolved_at=NULL")
                .bind(id).bind(account).execute(&mut *tx).await?;
            if reopened {
                // Retain the exact evidence without answering any restore reopen.
                sqlx::query(
                    "INSERT INTO character_restore_receipts
                     (operation_id,receipt_json,recovery_generation,superseded_at)
                     VALUES ($1,$2,$3,clock_timestamp())",
                )
                .bind(id)
                .bind(raw)
                .bind(&generation)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                return Ok(());
            }
        }
        if !contradictory && !row.try_get::<bool, _>("held")? {
            // Drain a saved claim even after new free submissions are disabled.
            if financial == "FREE"
                && wire::string(&v, "command")? == wire::RENAME
                && row.try_get::<Option<Uuid>, _>("credit_from")?.is_none()
            {
                if reopened && committed && namelock::hold_competing_claim(&mut tx, id).await? {
                    tx.commit().await?;
                    return Err(Error::Conflict);
                }
                sqlx::query(
                    "UPDATE character_service_orders SET namelock_claim=$2
                     WHERE operation_id=$1 AND namelock_stream_id IS NOT NULL",
                )
                .bind(id)
                .bind(if committed { "consumed" } else { "released" })
                .execute(&mut *tx)
                .await?;
            }
            if committed && wire::string(&v, "command")? == wire::RENAME {
                namelock::renamed(
                    &mut tx,
                    row.try_get("character_id")?,
                    wire::string(&v, "name")?,
                )
                .await?;
            }
            if financial == "RESERVED" {
                next = self
                    .reconcile_reserved_in(
                        &mut tx,
                        row.try_get("settlement_id")?,
                        account,
                        row.try_get("reservation_id")?,
                        committed,
                    )
                    .await?
                    .into();
            } else if financial == "SETTLED" && !committed {
                // Only the existing restore trigger can reopen a terminal receipt.
                if !reopened {
                    return Err(Error::Conflict);
                }
                next = "RECOVERY_REQUIRED".into();
            } else if financial == "RELEASED" && committed {
                // Keep the actual wallet release. RECOVERY_REQUIRED grants a free
                // replacement service, which a restored commit does not require.
                if !reopened {
                    return Err(Error::Conflict);
                }
                sqlx::query(
                    "INSERT INTO character_restore_queue(restore_event_id,operation_id,account_id,reason)
                     SELECT r.restore_event_id,r.operation_id,$2,'character_authority.restore_outcome_reversed'
                     FROM character_restore_reopens r
                     JOIN character_restore_receipts prior ON prior.id=r.superseded_receipt_id
                     WHERE r.operation_id=$1 AND r.new_receipt_id IS NULL
                       AND prior.receipt_json::jsonb->>'outcome'='REJECTED'",
                )
                .bind(id)
                .bind(account)
                .execute(&mut *tx)
                .await?;
            }
            if financial == "RECOVERY_REQUIRED" && committed {
                if let Some(used) = row.try_get::<Option<Uuid>, _>("credit_used_by")? {
                    return Err(credit_claim_error(&mut tx, used).await?);
                }
                next = "SETTLED".into();
            }
            if committed && let Some(credit) = row.try_get::<Option<Uuid>, _>("credit_from")? {
                // A rejected replacement releases its claim, but restore may reopen
                // that FREE order. Revalidate and reclaim its originating credit on
                // every commit, atomically with the receipt and restore history.
                let parent = sqlx::query("SELECT account_id,character_id,financial_state,credit_used_by FROM character_service_orders WHERE operation_id=$1 FOR UPDATE")
                .bind(credit).fetch_optional(&mut *tx).await?.ok_or(Error::Conflict)?;
                if parent.try_get::<Uuid, _>("account_id")? != account
                    || parent.try_get::<Uuid, _>("character_id")?
                        != row.try_get::<Uuid, _>("character_id")?
                    || parent.try_get::<String, _>("financial_state")? != "RECOVERY_REQUIRED"
                {
                    return Err(Error::Conflict);
                }
                if let Some(used) = parent
                    .try_get::<Option<Uuid>, _>("credit_used_by")?
                    .filter(|used| *used != id)
                {
                    return Err(credit_claim_error(&mut tx, used).await?);
                }
                sqlx::query("UPDATE character_service_orders SET credit_used_by=$2,updated_at=now() WHERE operation_id=$1")
                .bind(credit).bind(id).execute(&mut *tx).await?;
            }
            if !committed && let Some(credit) = row.try_get::<Option<Uuid>, _>("credit_from")? {
                sqlx::query("UPDATE character_service_orders SET credit_used_by=NULL,updated_at=now() WHERE operation_id=$1 AND credit_used_by=$2").bind(credit).bind(id).execute(&mut *tx).await?;
            }
        }
        // The existing history trigger enforces recovery generations and immutable replay.
        sqlx::query("UPDATE character_commands SET receipt_json=$2,state='TERMINAL',updated_at=now() WHERE id=$1").bind(id).bind(raw).execute(&mut *tx).await?;
        sqlx::query("UPDATE character_service_orders SET financial_state=$2,updated_at=now() WHERE operation_id=$1").bind(id).bind(next).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
}

// Issuance and settlement both hold the publication lock here. A competing
// claim without authoritative terminal evidence can still be released.
async fn credit_claim_error(tx: &mut PgConnection, claimant: Uuid) -> Result<Error, Error> {
    let unresolved = sqlx::query_scalar::<_, bool>(
        "SELECT state='PENDING' OR coalesce(
             receipt_json::jsonb->>'result_code'='CHAR_CMD_OPERATION_CONFLICT',false)
         FROM character_commands WHERE id=$1",
    )
    .bind(claimant)
    .fetch_optional(tx)
    .await?;
    Ok(if unresolved == Some(true) {
        Error::Unavailable
    } else {
        Error::Conflict
    })
}
// Both issuers hold the same per-account lock through this check and publication.
async fn check_issuance_budget(
    tx: &mut Transaction<'_, Postgres>,
    account: Uuid,
) -> Result<(), Error> {
    let limited: bool = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM character_service_orders
                 WHERE account_id=$1 AND created_at>statement_timestamp()-interval '1 minute')
              + (SELECT count(*) FROM character_placement_requests
                 WHERE account_id=$1 AND created_at>statement_timestamp()-interval '1 minute') >= 10",
    )
    .bind(account)
    .fetch_one(&mut **tx)
    .await?;
    if limited {
        Err(Error::BacklogFull)
    } else {
        Ok(())
    }
}

// A committed receipt ahead of the companion snapshot cannot become a fresh precondition.
async fn awaiting_projection(
    tx: &mut Transaction<'_, Postgres>,
    character: Uuid,
    revision: u64,
) -> Result<bool, Error> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM character_service_orders o JOIN character_commands c ON c.id=o.operation_id
         WHERE o.character_id=$1 AND c.receipt_json::jsonb->>'outcome'='COMMITTED'
           AND (c.receipt_json::jsonb->>'character_revision')::numeric>$2::text::numeric)
         OR EXISTS(SELECT FROM character_placement_orders o
                   JOIN character_commands c ON c.id=o.operation_id
                   WHERE o.character_id=$1 AND o.state='COMMITTED' AND c.state='TERMINAL'
                     AND o.character_revision>$2::text::numeric)",
    )
    .bind(character)
    .bind(revision.to_string())
    .fetch_one(&mut **tx)
    .await?)
}

async fn has_conflicting_operation(
    tx: &mut Transaction<'_, Postgres>,
    character: Uuid,
) -> Result<bool, Error> {
    has_conflict_after_placement(
        tx,
        character,
        None,
        world_transfer::PlacementClearance::default(),
    )
    .await
}

async fn has_conflict_after_placement(
    tx: &mut Transaction<'_, Postgres>,
    character: Uuid,
    account: Option<Uuid>,
    clearance: world_transfer::PlacementClearance,
) -> Result<bool, Error> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM character_commands c
         WHERE binding_json::jsonb->>'character_id'=$1::uuid::text
           AND (state='PENDING' OR EXISTS(SELECT 1 FROM character_restore_queue q
                WHERE q.operation_id=c.id AND q.reason='character_authority.operation_conflict'
                  AND q.resolved_at IS NULL)))
         OR EXISTS(SELECT 1 FROM character_placement_orders o
             JOIN character_placement_requests r USING(operation_id)
             LEFT JOIN character_commands c ON c.id=o.operation_id
             WHERE o.character_id=$1 AND o.fenced
               AND (o.state NOT IN ('COMMITTED','COMPENSATED') OR c.state IS DISTINCT FROM 'TERMINAL'
                    OR r.account_id IS DISTINCT FROM $2
                    OR c.source_revision > COALESCE(
                        CASE WHEN r.destination_world_id IS NOT NULL THEN $3::bigint ELSE $4::bigint END, 0)))",
    )
    .bind(character)
    .bind(account)
    .bind(clearance.world)
    .bind(clearance.sex)
    .fetch_one(&mut **tx)
    .await?)
}

async fn has_bazaar_custody(
    conn: &mut PgConnection,
    character: Uuid,
    generation: &str,
) -> Result<bool, Error> {
    // A staged transfer can still be unresolved after its publication deadline.
    // A commercial listing's terminal state alone does not release its Game lock.
    Ok(sqlx::query_scalar(
        "WITH character_listings AS (
             SELECT a.listing_id FROM bazaar_authority_assets a
             JOIN bazaar_listings l ON l.id=a.listing_id
             WHERE a.asset_id=$1 AND l.kind='character'
         ), custody_commands AS (
             SELECT o.listing_id,o.command,o.source_revision,r.outcome,
                    r.receipt::jsonb->'result_data'->>'lock_id' AS lock_id,
                    r.receipt::jsonb->>'result_code' AS result_code
             FROM character_listings l JOIN bazaar_game_outbox o USING(listing_id)
             LEFT JOIN bazaar_authority_receipts r
               ON r.operation_id=o.operation_id AND r.intent_digest=o.binding_digest
              AND r.recovery_generation=$2::text::numeric
              AND r.recovery_generation >= (SELECT coalesce(max(new_recovery_generation)::numeric,0)
                                            FROM character_restore_notices)
              AND EXISTS(SELECT 1 FROM bazaar_authority_decisions d
                         WHERE d.operation_id=r.operation_id AND d.recovery_generation=r.recovery_generation)
              AND NOT EXISTS(SELECT 1 FROM bazaar_authority_conflicts c WHERE c.operation_id=o.operation_id)
             WHERE o.command IN ('LockBazaarCharacter','UnlockBazaarCharacter')
         )
         SELECT EXISTS(
             SELECT 1 FROM character_listings l JOIN bazaar_current_transfers t USING(listing_id)
             WHERE NOT EXISTS(SELECT 1 FROM character_commands c WHERE c.id=t.operation_id AND c.state='TERMINAL')
         ) OR EXISTS(
             SELECT 1 FROM custody_commands locked
             WHERE locked.command='LockBazaarCharacter'
               AND NOT coalesce(locked.outcome='REJECTED' AND locked.result_code<>'CHAR_CMD_OPERATION_CONFLICT',false)
               AND NOT EXISTS(
                   SELECT 1 FROM custody_commands released
                   WHERE released.listing_id=locked.listing_id AND released.command='UnlockBazaarCharacter'
                     AND released.source_revision>locked.source_revision AND released.outcome='COMMITTED'
                     AND released.lock_id=locked.lock_id
               )
         )",
    )
    .bind(character)
    .bind(generation)
    .fetch_one(conn)
    .await?)
}

fn wallet_error(e: oteryn_wallet::Error) -> Error {
    match e {
        oteryn_wallet::Error::Refused(
            oteryn_wallet::Refusal::InsufficientFunds | oteryn_wallet::Refusal::DebtOutstanding,
        ) => Error::Denied,
        _ => Error::Unavailable,
    }
}
// The restore writer takes this scope's lock exclusively. Acknowledgement
// drains the notice, but v2 still cannot prove a fresh schedule in generation
// 2+. Game may commit a cancel bound to the exact retained pending schedule and
// character revision in the current generation, so cancel is not held here.
async fn deletion_restore_hold(tx: &mut Transaction<'_, Postgres>) -> Result<bool, Error> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT FROM character_restore_notices)")
            .fetch_one(&mut **tx)
            .await?,
    )
}

async fn restore_lock(tx: &mut Transaction<'_, Postgres>) -> Result<(), Error> {
    if sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR SHARE")
        .fetch_optional(&mut **tx)
        .await?
        .is_none()
    {
        return Err(Error::Unavailable);
    }
    Ok(())
}
async fn now(tx: &mut Transaction<'_, Postgres>) -> Result<u64, Error> {
    let n: i64 = sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
        .fetch_one(&mut **tx)
        .await?;
    u64::try_from(n).map_err(|_| Error::Unavailable)
}
fn source(v: &oteryn_internal_api::canonical::Value, expected: &str) -> Result<(), Error> {
    use subtle::ConstantTimeEq;
    if expected.is_empty()
        || !bool::from(
            wire::string(v, "source_authority")?
                .as_bytes()
                .ct_eq(expected.as_bytes()),
        )
    {
        return Err(Error::Unauthorized);
    }
    Ok(())
}
/// Platform's syntax check only. Game decides uniqueness and policy.
pub fn valid_requested_name(name: &str) -> bool {
    (2..=29).contains(&name.len())
        && name
            .split(' ')
            .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphabetic()))
}
fn action_json(action: &Action) -> Result<String, Error> {
    let v = match action {
        Action::Schedule => serde_json::json!({"action":"schedule"}),
        Action::Cancel {
            deletion_operation_id,
        } => {
            wire::identifier(&deletion_operation_id.to_string())?;
            serde_json::json!({"action":"cancel","deletion_operation_id":deletion_operation_id.to_string()})
        }
        Action::Rename { requested_name } => {
            if !valid_requested_name(requested_name) {
                return Err(Error::BadInput);
            }
            serde_json::json!({"action":"rename","requested_name":requested_name})
        }
    };
    Ok(v.to_string())
}
pub use browser::{configure_exchange, configured, recent};

pub use transport::router_with_restore;

fn valid_authority(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
}

impl Price {
    fn valid(&self) -> bool {
        self.coins > 0
            && self.version > 0
            && !self.product_id.is_empty()
            && self.product_id.len() <= 64
            && self
                .product_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
    }
}
