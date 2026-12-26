//! Platform account termination. No game mutation is authorized before the lifecycle gate.
//!
//! T08c is not available in the base. Its adapter must validate the authenticated actor,
//! recent sudo, CSRF and rate limit, and revoke all credential families transactionally.
//! Blocker checks must serialize with email changes, bazaar activity and wallet reserves.
//! Unknown state must return a refusal. No production adapter is assumed here.
pub mod game_closure;
pub mod receipts;
pub mod retention;
pub mod retention_archive;
pub mod status;

use crate::{AccountId, accounts::Account, password};
use receipts::event;
use sqlx::{AssertSqlSafe, PgExecutor, PgPool, Postgres, Transaction, types::time::OffsetDateTime};
use std::{future::Future, pin::Pin, sync::Arc};
use uuid::Uuid;

pub type Result<T> = std::result::Result<T, Error>;
pub type BoundaryFuture<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

#[derive(Debug)]
pub enum Error {
    Disabled,
    InvalidInput,
    Unavailable,
    NoPending,
    Unauthorized,
    UnknownState,
    EntitlementClosureProofUnavailable,
    Conflict,
    Database(sqlx::Error),
}
impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Disabled => "account termination disabled",
            Self::InvalidInput => "invalid termination input",
            Self::Unavailable => "account termination unavailable",
            Self::NoPending => "no pending termination",
            Self::Unauthorized => "termination authorization refused",
            Self::UnknownState => "termination dependencies unavailable",
            Self::EntitlementClosureProofUnavailable => {
                "Game proof for entitlement closure disposition is unavailable"
            }
            Self::Conflict => "account closure evidence conflict",
            Self::Database(_) => "termination database failure",
        })
    }
}
impl std::error::Error for Error {}

#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub enabled: bool,
    pub grace_days: i32,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            grace_days: 14,
        }
    }
}
impl Config {
    /// Invalid or ambiguous configuration fails closed; only an explicit true enables it.
    pub fn from_env() -> Result<Self> {
        let enabled = match std::env::var("PORTAL_ACCOUNT_TERMINATION_ENABLED") {
            Ok(value) if value == "true" => true,
            Ok(value) if value == "false" => false,
            Err(std::env::VarError::NotPresent) => false,
            _ => return Err(Error::InvalidInput),
        };
        let grace_days = match std::env::var("PORTAL_ACCOUNT_TERMINATION_GRACE_DAYS") {
            Ok(value) => value.parse().map_err(|_| Error::InvalidInput)?,
            Err(std::env::VarError::NotPresent) => 14,
            _ => return Err(Error::InvalidInput),
        };
        Self {
            enabled,
            grace_days,
        }
        .validate()
    }
    pub fn validate(self) -> Result<Self> {
        if !(1..=90).contains(&self.grace_days) {
            return Err(Error::InvalidInput);
        }
        Ok(self)
    }
}

/// Opaque request evidence interpreted only by the trusted T08c boundary adapter.
/// Never log this value or accept an account ID as proof of authentication.
pub struct ActorProof(pub String);
impl std::fmt::Debug for ActorProof {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ActorProof([redacted])")
    }
}

pub type RevocationAuthorization<'a> = Pin<
    Box<dyn Future<Output = Result<Option<crate::mutation_actor::SessionDeadline>>> + Send + 'a>,
>;

/// Every method runs under the account row lock in the lifecycle transaction.
/// Implementations must fail on missing state and use only public domain APIs.
/// Revocation includes web sessions, OAuth families, devices, MFA, passkeys,
/// recovery credentials and outstanding email/reset tokens on finalization.
pub trait Boundary: std::fmt::Debug + Send + Sync {
    /// Resolution delivery outlives local cancellation and finalization.
    fn reconcile<'a>(&'a self, _: &'a PgPool, _: i64) -> BoundaryFuture<'a> {
        Box::pin(async { Ok(()) })
    }
    /// Lifecycle hooks commit with the account transaction; never perform network I/O.
    fn requested<'a>(
        &'a self,
        _: &'a mut Transaction<'_, Postgres>,
        _: &'a Termination,
    ) -> BoundaryFuture<'a> {
        Box::pin(async { Ok(()) })
    }
    fn prepare<'a>(
        &'a self,
        _: &'a mut Transaction<'_, Postgres>,
        _: &'a Termination,
    ) -> BoundaryFuture<'a> {
        Box::pin(async { Ok(()) })
    }
    /// Cancellation needs the restore fence if it can emit a Game resolution.
    fn cancellation_uses_restore(&self) -> bool {
        false
    }
    fn cancelled<'a>(
        &'a self,
        _: &'a mut Transaction<'_, Postgres>,
        _: &'a Termination,
    ) -> BoundaryFuture<'a> {
        Box::pin(async { Ok(()) })
    }

    /// Revalidate the actor and hold its authorization through the mutation.
    fn authorize<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: AccountId,
        proof: &'a ActorProof,
    ) -> BoundaryFuture<'a>;
    /// Lock browser authorization before a request revokes its own sessions.
    fn before_revocation<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: AccountId,
        proof: &'a ActorProof,
    ) -> RevocationAuthorization<'a> {
        Box::pin(async move {
            self.authorize(tx, account, proof).await?;
            Ok(None)
        })
    }

    fn check_blockers<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: AccountId,
    ) -> BoundaryFuture<'a>;
    fn revoke<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: AccountId,
        finalizing: bool,
    ) -> BoundaryFuture<'a>;
}

/// Safe wiring until the owning dependency provides a complete adapter.
#[derive(Debug)]
pub struct UnavailableBoundary;
impl Boundary for UnavailableBoundary {
    fn authorize<'a>(
        &'a self,
        _: &'a mut Transaction<'_, Postgres>,
        _: AccountId,
        _: &'a ActorProof,
    ) -> BoundaryFuture<'a> {
        Box::pin(async { Err(Error::UnknownState) })
    }
    fn check_blockers<'a>(
        &'a self,
        _: &'a mut Transaction<'_, Postgres>,
        _: AccountId,
    ) -> BoundaryFuture<'a> {
        Box::pin(async { Err(Error::UnknownState) })
    }
    fn revoke<'a>(
        &'a self,
        _: &'a mut Transaction<'_, Postgres>,
        _: AccountId,
        _: bool,
    ) -> BoundaryFuture<'a> {
        Box::pin(async { Err(Error::UnknownState) })
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Termination {
    pub id: Uuid,
    pub account_id: AccountId,
    pub scheduled_for: OffsetDateTime,
    pub cancelled_at: Option<OffsetDateTime>,
    pub finalized_at: Option<OffsetDateTime>,
}
#[derive(Debug, Clone)]
pub struct Terminations {
    pool: PgPool,
    config: Config,
    boundary: Arc<dyn Boundary>,
}
async fn check_role_survivors(
    tx: &mut Transaction<'_, Postgres>,
    account: AccountId,
) -> Result<()> {
    // Role mutations take the same fence after locking the affected accounts.
    sqlx::query("SELECT pg_advisory_xact_lock(71010)")
        .execute(&mut **tx)
        .await?;
    if !oteryn_db::protected_role_survives(tx, account, None).await? {
        return Err(Error::UnknownState);
    }
    Ok(())
}

/// The open lifecycle record fences new entitlement effects. A writer must hold
/// a conflicting lock on the account through this check and its mutation.
pub async fn pending_closure<'e>(
    executor: impl PgExecutor<'e>,
    account: Uuid,
) -> std::result::Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM account_terminations
         WHERE account_id=$1 AND cancelled_at IS NULL AND finalized_at IS NULL)",
    )
    .bind(account)
    .fetch_one(executor)
    .await
}

/// End a sweep transaction before the worker continues. A dropped transaction
/// rolls back later, and until then the sweep would skip its own account.
async fn settle(tx: Transaction<'_, Postgres>, outcome: Result<bool>) -> Result<bool> {
    if matches!(outcome, Ok(true)) {
        tx.commit().await?;
    } else if let Err(error) = tx.rollback().await {
        tracing::warn!(%error, "account closure rollback failed");
    }
    outcome
}

impl Terminations {
    pub fn new(pool: PgPool, config: Config, boundary: Arc<dyn Boundary>) -> Result<Self> {
        Ok(Self {
            pool,
            config: config.validate()?,
            boundary,
        })
    }
    pub fn accepts_requests(&self) -> bool {
        self.config.enabled
    }
    pub async fn has_pending(&self, account: AccountId) -> Result<bool> {
        Ok(pending_closure(&self.pool, account).await?)
    }
    fn enabled(&self) -> Result<()> {
        if !self.config.enabled {
            return Err(Error::Disabled);
        }
        Ok(())
    }
    /// Repeated requests preserve the original deadline and fence after fresh authorization.
    pub async fn request(
        &self,
        account: AccountId,
        proof: &ActorProof,
        current_password: &str,
        confirmation: &str,
    ) -> Result<Termination> {
        self.enabled()?;
        if current_password.is_empty()
            || current_password.len() > 1024
            || confirmation != "TERMINATE"
        {
            return Err(Error::InvalidInput);
        }
        // Verify Argon2 before serializing requests, then bind that proof to
        // the current credential under the account lock.
        let password_hash: String = sqlx::query_scalar(
            "SELECT password_hash FROM accounts WHERE id=$1 AND status='active'",
        )
        .bind(account)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::Unavailable)?;
        verify_password(current_password, password_hash.clone()).await?;

        let mut tx = self.pool.begin().await?;
        oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        lock_restore(&mut tx).await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let locked = lock(&mut tx, account).await?.ok_or(Error::Unavailable)?;
        if locked.status != "active" || locked.password_hash != password_hash {
            return Err(Error::Unavailable);
        }
        self.boundary.authorize(&mut tx, account, proof).await?;
        if let Some(pending) = pending(&mut tx, account).await? {
            tx.commit().await?;
            return Ok(pending);
        }
        self.boundary.check_blockers(&mut tx, account).await?;
        check_role_survivors(&mut tx, account).await?;
        // Sudo may have expired while waiting for one of the blocker locks.
        self.boundary.authorize(&mut tx, account, proof).await?;
        // Commit the new-effects fence with the account's pending lifecycle record.
        let termination: Termination = sqlx::query_as("INSERT INTO account_terminations (account_id,scheduled_for) VALUES ($1,now()+make_interval(days=>$2)) RETURNING *")
            .bind(account).bind(self.config.grace_days).fetch_one(&mut *tx).await?;
        self.boundary.requested(&mut tx, &termination).await?;
        event(&mut tx, termination.id, "requested").await?;
        let deadline = self
            .boundary
            .before_revocation(&mut tx, account, proof)
            .await?;
        self.boundary.revoke(&mut tx, account, false).await?;
        sqlx::query("UPDATE accounts SET native_security_generation=native_security_generation+1,updated_at=now() WHERE id=$1")
            .bind(account).execute(&mut *tx).await?;
        if let Some(deadline) = deadline
            && !deadline.still_live(&mut tx).await?
        {
            tx.rollback().await?;
            return Err(Error::Unauthorized);
        }
        tx.commit().await?;
        Ok(termination)
    }
    /// Cancellation is permitted after the deadline until a worker commits finalization.
    pub async fn cancel(
        &self,
        account: AccountId,
        proof: &ActorProof,
        current_password: &str,
    ) -> Result<()> {
        // Password verification is expensive. Keep it outside the account lock
        // so cancellation and finalization only contend during their mutations.
        let password_hash: String = sqlx::query_scalar(
            "SELECT password_hash FROM accounts WHERE id=$1 AND status IN ('active','suspended')",
        )
        .bind(account)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::Unavailable)?;
        verify_password(current_password, password_hash.clone()).await?;

        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        if self.boundary.cancellation_uses_restore() {
            lock_restore(&mut tx).await?;
            oteryn_db::mutation_budget(&mut tx).await?;
        }
        let locked = lock(&mut tx, account).await?.ok_or(Error::Unavailable)?;
        if !matches!(locked.status.as_str(), "active" | "suspended")
            || locked.password_hash != password_hash
        {
            return Err(Error::Unavailable);
        }
        let termination = pending(&mut tx, account).await?;
        self.boundary.authorize(&mut tx, account, proof).await?;
        let termination = termination.ok_or(Error::NoPending)?;
        self.boundary.cancelled(&mut tx, &termination).await?;
        // Remove only the closure fence. The next effect must pass its ledger
        // eligibility checks under the account lock, with unchanged commercial history.
        sqlx::query(
            "UPDATE account_terminations SET cancelled_at=now(),updated_at=now() WHERE id=$1",
        )
        .bind(termination.id)
        .execute(&mut *tx)
        .await?;
        event(&mut tx, termination.id, "cancelled").await?;
        if let Err(error) = self.boundary.authorize(&mut tx, account, proof).await {
            tx.rollback().await?;
            return Err(error);
        }
        tx.commit().await?;
        Ok(())
    }
    /// Worker-only operation; retries and concurrent cancellation serialize on the account.
    async fn finalize(&self, account: AccountId) -> Result<bool> {
        // Persist the immutable close intent independently of proof availability. Network
        // delivery is an outbox concern outside both account-lock transactions.
        let mut tx = crate::account_sweep::begin(&self.pool).await?;
        let prepared = self.prepare_close(&mut tx, account).await;
        if !settle(tx, prepared).await? {
            return Ok(false);
        }
        let mut tx = crate::account_sweep::begin(&self.pool).await?;
        let closed = self.close(&mut tx, account).await;
        settle(tx, closed).await
    }
    async fn prepare_close(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: AccountId,
    ) -> Result<bool> {
        let Some(locked) = lock_lifecycle_for_sweep(tx, account).await? else {
            return Ok(false);
        };
        if let Some(termination) = pending(tx, account).await? {
            // Status refusals and closed no-ops stay owned by the finalizing transaction.
            let eligible = matches!(locked.status.as_str(), "active" | "suspended");
            let due: bool = sqlx::query_scalar("SELECT $1::timestamptz <= now()")
                .bind(termination.scheduled_for)
                .fetch_one(&mut **tx)
                .await?;
            if eligible && due {
                self.boundary.check_blockers(tx, account).await?;
                if crate::email_change::has_pending(tx, account).await? {
                    return Err(Error::UnknownState);
                }
                check_role_survivors(tx, account).await?;
                require_entitlement_closure_proof(tx, account).await?;
                self.boundary.prepare(tx, &termination).await?;
            }
        }
        Ok(true)
    }
    async fn close(&self, tx: &mut Transaction<'_, Postgres>, account: AccountId) -> Result<bool> {
        oteryn_db::admin_delivery::lock_authority_writer(tx).await?;
        let Some(locked) = lock_lifecycle_for_sweep(tx, account).await? else {
            return Ok(false);
        };
        if locked.status == "closed" {
            return Ok(false);
        }
        if !matches!(locked.status.as_str(), "active" | "suspended") {
            return Err(Error::Unavailable);
        }
        let Some(termination) = pending(tx, account).await? else {
            return Ok(false);
        };
        let due: bool = sqlx::query_scalar("SELECT $1::timestamptz <= now()")
            .bind(termination.scheduled_for)
            .fetch_one(&mut **tx)
            .await?;
        if !due {
            return Ok(false);
        }
        self.boundary.check_blockers(tx, account).await?;
        check_role_survivors(tx, account).await?;
        require_entitlement_closure_proof(tx, account).await?;
        self.boundary.revoke(tx, account, true).await?;
        // Retain only the verified address digests needed to dispose of
        // invitations whose recipient is an address rather than an account ID.
        sqlx::query(
            "UPDATE account_terminations SET disposal_addresses = ARRAY(
                SELECT sha256(convert_to(lower(email), 'UTF8')) FROM accounts WHERE id = $2
                UNION
                SELECT sha256(convert_to(lower(email), 'UTF8')) FROM account_backup_emails
                WHERE account_id = $2
             ) WHERE id = $1",
        )
        .bind(termination.id)
        .bind(account)
        .execute(&mut **tx)
        .await?;
        sqlx::query("DELETE FROM account_backup_emails WHERE account_id=$1")
            .bind(account)
            .execute(&mut **tx)
            .await?;
        sqlx::query("UPDATE tickets SET status='closed',closed_at=now(),updated_at=now(),lock_version=lock_version+1 WHERE account_id=$1 AND status IN ('open','waiting_staff','waiting_user')")
            .bind(account).execute(&mut **tx).await?;
        event(tx, termination.id, "finalized").await?;
        // Closed status and a non-PHC password prevent credential use even after a retry.
        sqlx::query("UPDATE accounts SET email=$2,password_hash='!closed',status='closed',email_verified_at=NULL,display_name='',profile_display_name='',public_account_association=false,public_status_visible=false,native_security_generation=native_security_generation+1,updated_at=now() WHERE id=$1")
            .bind(account).bind(format!("terminated+{account}")).execute(&mut **tx).await?;
        // Disposal uses this cutoff to attribute address-only invitations.
        // Sample it after acquiring the RBAC fence shared with their issuers.
        sqlx::query(
            "UPDATE account_terminations SET finalized_at=statement_timestamp(),updated_at=statement_timestamp() WHERE id=$1",
        )
        .bind(termination.id)
        .execute(&mut **tx)
        .await?;
        Ok(true)
    }
    /// Bounded sweep. Blocked rows stay pending and are retried by the next schedule.
    pub async fn run_worker(&self, limit: i64) -> Result<WorkerResult> {
        if !(1..=1000).contains(&limit) {
            return Err(Error::InvalidInput);
        }
        if let Err(error) = self.boundary.reconcile(&self.pool, limit).await {
            tracing::warn!(%error, "account closure reconciliation deferred");
        }
        let accounts: Vec<AccountId> = sqlx::query_scalar("SELECT t.account_id FROM account_terminations t JOIN accounts a ON a.id=t.account_id WHERE t.cancelled_at IS NULL AND t.finalized_at IS NULL AND t.scheduled_for<=now() ORDER BY t.updated_at,t.account_id LIMIT $1 FOR UPDATE OF a,t SKIP LOCKED")
            .bind(limit).fetch_all(&self.pool).await?;
        let mut result = WorkerResult::default();
        for account in accounts {
            match self.finalize(account).await {
                Ok(true) => result.finalized += 1,
                Ok(false) => {}
                Err(Error::Database(error)) if !matches!(error, sqlx::Error::Database(_)) => {
                    return Err(Error::Database(error));
                }
                Err(_) => {
                    result.blocked += 1;
                    // Rotate refused work so a full blocked batch cannot starve later rows.
                    let mut tx = crate::account_sweep::begin(&self.pool).await?;
                    let rotated = sqlx::query("WITH candidate AS (
                        SELECT id FROM account_terminations WHERE account_id=$1 AND cancelled_at IS NULL
                          AND finalized_at IS NULL FOR UPDATE SKIP LOCKED)
                        UPDATE account_terminations SET updated_at=clock_timestamp()
                        WHERE id=(SELECT id FROM candidate)")
                        .bind(account).execute(&mut *tx).await;
                    match rotated {
                        Ok(_) => tx.commit().await?,
                        Err(error) if crate::account_sweep::contested(&error) => {
                            tx.rollback().await?
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }
        Ok(result)
    }
}

/// Run under the account lock, before preparing a Game close and again before
/// committing local finalization. The existing CloseAccount proof covers the
/// account and detached portfolio. No accepted proof binds the disposition
/// of generic ledger rights or deliveries to that decision.
async fn require_entitlement_closure_proof(
    tx: &mut Transaction<'_, Postgres>,
    account: AccountId,
) -> Result<()> {
    let ledger: String = sqlx::query_scalar(
        "SELECT pg_catalog.format('%I', CASE WHEN pg_catalog.current_schema() = 'public'
            THEN 'entitlement' ELSE 'entitlement_' || pg_catalog.md5(pg_catalog.current_schema()::text) END)",
    )
    .fetch_one(&mut **tx)
    .await?;
    // History can carry delivered value after a right expires or is revoked.
    // Historical beneficiary and projected ownership are candidate evidence
    // only. Neither establishes the authoritative character disposition.
    let affected: bool = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT EXISTS (SELECT FROM {ledger}.current_rights WHERE account_id = $1)
             OR EXISTS (SELECT FROM {ledger}.historical_character_issuance WHERE account_id = $1)
             OR EXISTS (SELECT FROM {ledger}.account_reservation_history WHERE account_id = $1)
             OR EXISTS (
                 SELECT FROM account_characters c
                 JOIN {ledger}.current_rights r ON r.character_id = c.character_id
                 WHERE c.account_id = $1)"
    )))
    .bind(account)
    .fetch_one(&mut **tx)
    .await?;
    if affected {
        return Err(Error::EntitlementClosureProofUnavailable);
    }
    Ok(())
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct WorkerResult {
    pub finalized: usize,
    pub blocked: usize,
}
impl oteryn_db::outbox::Cleanup for Terminations {
    fn clean(&self) -> oteryn_db::outbox::CleanupFuture<'_> {
        Box::pin(async {
            self.run_worker(100)
                .await
                .map_err(|error| error.to_string())?;
            if let (Some(origin), Ok(sender)) = (
                oteryn_notify::smtp::configured_public_origin(),
                oteryn_notify::SmtpSender::configured_with_portal_sender(),
            ) {
                receipts::dispatch(&self.pool, &sender, &origin)
                    .await
                    .map_err(|error| error.to_string())?;
            }
            Ok(())
        })
    }
}
async fn verify_password(candidate: &str, hash: String) -> Result<()> {
    if candidate.is_empty() || candidate.len() > 1024 {
        return Err(Error::InvalidInput);
    }
    if !password::verify_blocking(candidate.to_owned(), hash)
        .await
        .map_err(|_| Error::Unavailable)?
    {
        return Err(Error::Unauthorized);
    }
    Ok(())
}
/// Restore dispositions take this row exclusively before locking the actor and RBAC.
async fn lock_restore(tx: &mut Transaction<'_, Postgres>) -> Result<()> {
    sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR SHARE")
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(Error::UnknownState)?;
    Ok(())
}

async fn lock_lifecycle_account(
    tx: &mut Transaction<'_, Postgres>,
    account: AccountId,
) -> Result<Option<Account>> {
    lock_restore(tx).await?;
    lock(tx, account).await
}

async fn lock_lifecycle_for_sweep(
    tx: &mut Transaction<'_, Postgres>,
    account: AccountId,
) -> Result<Option<Account>> {
    lock_restore(tx).await?;
    lock_for_sweep(tx, account).await
}

async fn lock(tx: &mut Transaction<'_, Postgres>, account: AccountId) -> Result<Option<Account>> {
    Ok(
        sqlx::query_as("SELECT * FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(account)
            .fetch_optional(&mut **tx)
            .await?,
    )
}

// Match the sweep's candidate selection: an account owned by another worker
// or a foreground mutation stays pending for a future sweep.
async fn lock_for_sweep(
    tx: &mut Transaction<'_, Postgres>,
    account: AccountId,
) -> Result<Option<Account>> {
    Ok(
        sqlx::query_as("SELECT * FROM accounts WHERE id=$1 FOR UPDATE SKIP LOCKED")
            .bind(account)
            .fetch_optional(&mut **tx)
            .await?,
    )
}

async fn pending(
    tx: &mut Transaction<'_, Postgres>,
    account: AccountId,
) -> Result<Option<Termination>> {
    Ok(sqlx::query_as("SELECT * FROM account_terminations WHERE account_id=$1 AND cancelled_at IS NULL AND finalized_at IS NULL").bind(account).fetch_optional(&mut **tx).await?)
}
#[cfg(test)]
#[path = "termination_tests.rs"]
mod tests;
