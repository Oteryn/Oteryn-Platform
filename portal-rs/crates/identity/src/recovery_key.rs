//! One-time account recovery. All mutations serialize on the account row.
use crate::{
    accounts::{Account, AccountId, normalize_email},
    password,
};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use std::{future::Future, pin::Pin, sync::Arc};

/// Off unless explicitly enabled by the composition root.
#[derive(Clone, Copy, Debug, Default)]
pub struct Enabled(pub bool);
impl Enabled {
    pub fn for_browser(flags: Option<&FeatureFlags>) -> Self {
        Self(
            std::env::var("OTERYN_ACCOUNT_RECOVERY_KEYS").as_deref() == Ok("true")
                || flags.is_some_and(|flags| flags.contains(FEATURE)),
        )
    }

    pub(crate) fn check(self) -> Result<(), Error> {
        if self.0 { Ok(()) } else { Err(Error::Disabled) }
    }
}
/// Composition-root feature registry; absent or unknown entries never enable recovery.
pub type FeatureFlags = std::collections::BTreeSet<String>;
pub const FEATURE: &str = "account_recovery_keys";

#[derive(Debug)]
pub enum Error {
    Disabled,
    InvalidInput,
    Rejected,
    /// The new password appears in known data breaches; nothing changed.
    Breached,
    Unavailable,
}
impl From<sqlx::Error> for Error {
    fn from(_: sqlx::Error) -> Self {
        Self::Unavailable
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "recovery key: {self:?}")
    }
}
impl std::error::Error for Error {}

pub type ResetFuture<'a> = Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>>;
/// Runs under the account lock in the same transaction. Implementations must revoke
/// password resets, MFA secrets/codes, trusted devices, OAuth families and device sessions.
pub type SecurityReset = for<'a> fn(&'a mut PgConnection, AccountId) -> ResetFuture<'a>;

/// Conservative adapter for composition roots without an integrated reset.
/// Refuses recovery whenever additional security credentials could remain live.
pub fn deny_unintegrated_security(conn: &mut PgConnection, _id: AccountId) -> ResetFuture<'_> {
    Box::pin(async move {
        for table in [
            "account_password_resets",
            "account_mfa_totp",
            "account_recovery_codes",
            "account_trusted_devices",
            "trusted_devices",
            "oauth_tokens",
            "device_sessions",
        ] {
            let present: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
                .bind(table)
                .fetch_one(&mut *conn)
                .await?;
            if present {
                return Err(Error::Unavailable);
            }
        }
        Ok(())
    })
}
/// Unconditional base revocation; extensions cannot omit these effects.
pub(crate) async fn reset_base(conn: &mut PgConnection, id: AccountId) -> Result<(), Error> {
    sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    sqlx::query("UPDATE accounts SET native_security_generation=native_security_generation+1, updated_at=now() WHERE id=$1").bind(id).execute(conn).await?;
    Ok(())
}
#[derive(Clone, Debug)]
pub struct RecoveryKeys {
    pub pool: PgPool,
    pub enabled: Enabled,
    pub reset: SecurityReset,
    /// Breached-password range source for the new password set by `recover`.
    pub breach: crate::breach::Checker,
    /// Verifies authenticator codes for the step-up on a confirmed key. Without
    /// it only backup codes satisfy the step-up of a TOTP-enrolled account.
    pub mfa: Option<crate::mfa::Mfa>,
}
impl RecoveryKeys {
    pub fn new(pool: PgPool) -> Self {
        Self {
            breach: crate::breach::Checker::from_env(pool.clone()),
            mfa: crate::mfa::Mfa::configured(pool.clone()).ok(),
            pool,
            enabled: Enabled::default(),
            reset: integrated_security,
        }
    }
    fn gate(&self) -> Result<(), Error> {
        self.enabled.check()
    }
    async fn locked(conn: &mut PgConnection, id: AccountId) -> Result<Account, Error> {
        let account: Option<Account> =
            sqlx::query_as("SELECT * FROM accounts WHERE id=$1 FOR UPDATE")
                .bind(id)
                .fetch_optional(conn)
                .await?;
        account
            .filter(|a| matches!(a.status.as_str(), "active" | "pending_verification"))
            .ok_or(Error::Rejected)
    }
    /// A recovery key is a credential of the verified owner: an account still
    /// pending verification may belong to whoever registered the address.
    async fn verified(conn: &mut PgConnection, id: AccountId) -> Result<(), Error> {
        let verified: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM accounts WHERE id=$1 AND status='active' AND email_verified_at IS NOT NULL)")
            .bind(id)
            .fetch_one(conn)
            .await?;
        if verified {
            Ok(())
        } else {
            Err(Error::Rejected)
        }
    }
    async fn verify_current(
        &self,
        id: AccountId,
        current: &str,
        argon2: &Argon2Slot,
    ) -> Result<String, Error> {
        // The caller counted this attempt; start on a connection that answers now.
        let hash: Option<String> = sqlx::query_scalar(
            "SELECT password_hash FROM accounts WHERE id=$1 AND status IN ('active','pending_verification')",
        )
        .bind(id)
        .fetch_optional(&mut *oteryn_db::tested_connection(&self.pool).await?)
        .await?;
        let hash = hash.ok_or(Error::Rejected)?;
        let current = current.to_owned();
        let (hash, verified) = argon2
            .run(move || {
                let verified = password::verify(&current, &hash);
                (hash, verified)
            })
            .await?;
        if verified {
            Ok(hash)
        } else {
            Err(Error::Rejected)
        }
    }
    // Recheck the exact password hash under the lock before acting on verification.
    async fn authorize(
        conn: &mut PgConnection,
        actor: &crate::mutation_actor::MutationActor,
        hash: &str,
    ) -> Result<(), Error> {
        let account = Self::locked(conn, actor.account).await?;
        if account.password_hash != hash || !actor.live(conn).await? {
            return Err(Error::Rejected);
        }
        Ok(())
    }
    /// A confirmed key may be replaced or revoked only with a second proof.
    /// Call under the account lock.
    async fn step_up(
        &self,
        conn: &mut PgConnection,
        id: AccountId,
        prepared: &crate::step_up::Prepared,
        proof: &str,
    ) -> Result<(), Error> {
        if crate::step_up::verify(
            conn,
            self.mfa.as_ref(),
            id,
            crate::step_up::Action::RecoveryKey,
            prepared,
            proof,
        )
        .await?
        {
            Ok(())
        } else {
            Err(Error::Rejected)
        }
    }
    /// Creates the first key with the password alone. Replacing a confirmed key
    /// fails here; use [`Self::generate_with_step_up`].
    pub async fn generate(
        &self,
        id: impl Into<crate::mutation_actor::MutationActor>,
        current: &str,
    ) -> Result<String, Error> {
        self.generate_with_step_up(id, current, "").await
    }
    /// `step_up` is an authenticator or backup code when TOTP is enrolled,
    /// otherwise the current confirmed key. It is ignored without a confirmed key.
    pub async fn generate_with_step_up(
        &self,
        id: impl Into<crate::mutation_actor::MutationActor>,
        current: &str,
        step_up: &str,
    ) -> Result<String, Error> {
        let actor = id.into();
        let id = actor.account;
        self.gate()?;
        validate_current(current)?;
        let argon2 = Argon2Slot::acquire().await?;
        let hash = self.verify_current(id, current, &argon2).await?;
        let prepared = crate::step_up::prepare(&self.pool, &argon2, id, step_up).await?;
        let (raw, digest) = argon2.generate_candidate().await?;
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        Self::authorize(&mut tx, &actor, &hash).await?;
        Self::verified(&mut tx, id).await?;
        self.step_up(&mut tx, id, &prepared, step_up).await?;

        crate::reset::clear_key_reissue(&mut tx, id).await?;
        store_candidate(&mut tx, id, &raw, &digest).await?;
        if !actor.live_before_commit(&mut tx).await? {
            tx.rollback().await?;
            return Err(Error::Rejected);
        }
        tx.commit().await?;
        Ok(raw)
    }
    /// Confirms the first key with the password alone. Confirming a replacement
    /// of a confirmed key fails here; use [`Self::confirm_with_step_up`].
    pub async fn confirm(
        &self,
        id: impl Into<crate::mutation_actor::MutationActor>,
        current: &str,
        raw: &str,
    ) -> Result<(), Error> {
        self.confirm_with_step_up(id, current, raw, "").await
    }
    pub async fn confirm_with_step_up(
        &self,
        id: impl Into<crate::mutation_actor::MutationActor>,
        current: &str,
        raw: &str,
        step_up: &str,
    ) -> Result<(), Error> {
        let actor = id.into();
        let id = actor.account;
        self.gate()?;
        validate_key(raw)?;
        validate_current(current)?;
        let argon2 = Argon2Slot::acquire().await?;
        let hash = self.verify_current(id, current, &argon2).await?;
        let prepared = crate::step_up::prepare(&self.pool, &argon2, id, step_up).await?;
        let fingerprint = candidate_fingerprint(raw);
        let digest = candidate_digest(&self.pool, id, &fingerprint)
            .await?
            .ok_or(Error::Rejected)?;
        if !argon2.matches_digest(Some(digest.clone()), raw).await? {
            return Err(Error::Rejected);
        }
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        Self::authorize(&mut tx, &actor, &hash).await?;
        Self::verified(&mut tx, id).await?;

        if candidate_digest(&mut *tx, id, &fingerprint)
            .await?
            .as_deref()
            != Some(digest.as_str())
        {
            return Err(Error::Rejected);
        }
        self.step_up(&mut tx, id, &prepared, step_up).await?;
        crate::reset::clear_key_reissue(&mut tx, id).await?;
        mark_confirmed(&mut tx, id, &digest).await?;
        if !actor.live_before_commit(&mut tx).await? {
            tx.rollback().await?;
            return Err(Error::Rejected);
        }
        tx.commit().await?;
        security_notice(
            &self.pool,
            id,
            oteryn_notify::EmailTemplate::RecoveryKeyConfirmed,
        )
        .await;
        Ok(())
    }
    /// Revokes an unconfirmed key with the password alone. Revoking a confirmed
    /// key fails here; use [`Self::revoke_with_step_up`].
    pub async fn revoke(
        &self,
        id: impl Into<crate::mutation_actor::MutationActor>,
        current: &str,
    ) -> Result<(), Error> {
        self.revoke_with_step_up(id, current, "").await
    }
    pub async fn revoke_with_step_up(
        &self,
        id: impl Into<crate::mutation_actor::MutationActor>,
        current: &str,
        step_up: &str,
    ) -> Result<(), Error> {
        let actor = id.into();
        let id = actor.account;
        self.gate()?;
        validate_current(current)?;
        let argon2 = Argon2Slot::acquire().await?;
        let hash = self.verify_current(id, current, &argon2).await?;
        let prepared = crate::step_up::prepare(&self.pool, &argon2, id, step_up).await?;
        drop(argon2);
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        Self::authorize(&mut tx, &actor, &hash).await?;
        self.step_up(&mut tx, id, &prepared, step_up).await?;

        if !revoke_key(&mut tx, id).await? {
            return Err(Error::Rejected);
        }
        crate::reset::clear_key_reissue(&mut tx, id).await?;
        if !actor.live_before_commit(&mut tx).await? {
            tx.rollback().await?;
            return Err(Error::Rejected);
        }
        tx.commit().await?;
        Ok(())
    }
    pub async fn recover(
        &self,
        email: &str,
        raw: &str,
        new_password: &str,
        confirmation: &str,
    ) -> Result<AccountId, Error> {
        self.gate()?;
        let email = normalize_email(email);
        if email.len() > 254
            || !email.is_ascii()
            || !email_address::EmailAddress::is_valid(&email)
            || !password::valid(new_password)
            || new_password != confirmation
        {
            return Err(Error::InvalidInput);
        }
        validate_key(raw)?;
        // The caller counted this attempt. Discard closed connections now, so the
        // reads below do not lose it before the key is checked.
        drop(oteryn_db::tested_connection(&self.pool).await?);
        // Check every well-formed request before any account read or transaction.
        crate::breach::check(&self.breach, new_password)
            .await
            .map_err(|error| match error {
                crate::breach::BreachError::Breached => Error::Breached,
                crate::breach::BreachError::Unavailable => Error::Unavailable,
            })?;
        // Hash on every well-formed request, including unknown accounts.
        let new_password = new_password.to_owned();
        let argon2 = Argon2Slot::acquire().await?;
        let hash = argon2
            .run(move || password::hash(&new_password))
            .await?
            .map_err(|_| Error::Unavailable)?;
        let id: Option<AccountId> = sqlx::query_scalar(
            "SELECT id FROM accounts WHERE lower(email)=$1 AND status IN ('active','pending_verification')",
        )
            .bind(&email)
            .fetch_optional(&self.pool)
            .await?;
        let id = id.ok_or(Error::Rejected)?;
        let digest = confirmed_digest(&self.pool, id)
            .await?
            .ok_or(Error::Rejected)?;
        if !argon2.matches_digest(Some(digest.clone()), raw).await? {
            return Err(Error::Rejected);
        }
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        let locked_id: Option<AccountId> =
            sqlx::query_scalar("SELECT id FROM accounts WHERE lower(email)=$1 FOR UPDATE")
                .bind(email)
                .fetch_optional(&mut *tx)
                .await?;
        if locked_id != Some(id) {
            return Err(Error::Rejected);
        }
        Self::locked(&mut tx, id).await?;
        if confirmed_digest(&mut *tx, id).await?.as_deref() != Some(digest.as_str()) {
            return Err(Error::Rejected);
        }
        reset_base(&mut tx, id).await?;
        (self.reset)(&mut tx, id).await?;
        crate::email_change::cancel_pending(&mut tx, id).await?;
        sqlx::query("UPDATE accounts SET password_hash=$2,updated_at=now() WHERE id=$1")
            .bind(id)
            .bind(hash)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE account_recovery_keys SET used_at=now(),updated_at=now() WHERE account_id=$1",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO credential_security_events(account_id,kind) VALUES($1,'password_changed')",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        event(&mut tx, id, "used").await?;
        password_notice(&self.pool, &mut tx, id).await?;
        tx.commit().await?;
        Ok(id)
    }
}

async fn confirmed_digest<'e>(
    db: impl sqlx::PgExecutor<'e>,
    id: AccountId,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT key_hash FROM account_recovery_keys WHERE account_id=$1
         AND confirmed_at IS NOT NULL AND used_at IS NULL AND revoked_at IS NULL",
    )
    .bind(id)
    .fetch_optional(db)
    .await
}

pub(crate) fn validate_current(current: &str) -> Result<(), Error> {
    if current.is_empty() || current.len() > 1024 {
        Err(Error::InvalidInput)
    } else {
        Ok(())
    }
}

// The key contains 160 random bits. The fingerprint selects a single Argon2
// hash for verification even when several replacement pages are open.
fn candidate_fingerprint(raw: &str) -> [u8; 32] {
    Sha256::digest(normalize(raw)).into()
}

async fn candidate_digest<'e>(
    db: impl sqlx::PgExecutor<'e>,
    id: AccountId,
    fingerprint: &[u8],
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COALESCE(
            (SELECT key_hash FROM account_recovery_key_candidates
             WHERE account_id=$1 AND fingerprint=$2 AND expires_at>clock_timestamp()),
            (SELECT key_hash FROM account_recovery_keys WHERE account_id=$1
             AND confirmed_at IS NULL AND used_at IS NULL AND revoked_at IS NULL)
        )",
    )
    .bind(id)
    .bind(fingerprint)
    .fetch_one(db)
    .await
}
// Callers hold the account lock. Initial enrollment keeps the established
// row shape, including the ability to acknowledge pre-migration candidates.
async fn store_candidate(
    conn: &mut PgConnection,
    id: AccountId,
    raw: &str,
    digest: &str,
) -> Result<(), Error> {
    if !write_candidate(conn, id, digest, false).await? {
        sqlx::query(
            "DELETE FROM account_recovery_key_candidates
             WHERE account_id=$1 AND expires_at<=clock_timestamp()",
        )
        .bind(id)
        .execute(&mut *conn)
        .await?;
        let inserted = sqlx::query(
            "INSERT INTO account_recovery_key_candidates (account_id,fingerprint,key_hash)
             SELECT $1,$2,$3
             WHERE (SELECT count(*) FROM account_recovery_key_candidates WHERE account_id=$1)<10",
        )
        .bind(id)
        .bind(candidate_fingerprint(raw).as_slice())
        .bind(digest)
        .execute(&mut *conn)
        .await?;
        if inserted.rows_affected() != 1 {
            return Err(Error::Rejected);
        }
    }
    event(conn, id, "generated").await
}

async fn write_candidate(
    conn: &mut PgConnection,
    id: AccountId,
    digest: &str,
    replace: bool,
) -> Result<bool, Error> {
    Ok(sqlx::query(
        "INSERT INTO account_recovery_keys (account_id,key_hash) VALUES ($1,$2)
         ON CONFLICT (account_id) DO UPDATE
         SET key_hash=EXCLUDED.key_hash,confirmed_at=NULL,used_at=NULL,revoked_at=NULL,
             created_at=now(),updated_at=now()
         WHERE $3 OR account_recovery_keys.used_at IS NOT NULL
                  OR account_recovery_keys.revoked_at IS NOT NULL",
    )
    .bind(id)
    .bind(digest)
    .bind(replace)
    .execute(conn)
    .await?
    .rows_affected()
        == 1)
}

pub(crate) async fn install_reissued_key(
    conn: &mut PgConnection,
    id: AccountId,
    digest: &str,
) -> Result<(), Error> {
    write_candidate(conn, id, digest, true).await?;
    event(conn, id, "generated").await?;
    mark_confirmed(conn, id, digest).await
}

async fn mark_confirmed(conn: &mut PgConnection, id: AccountId, digest: &str) -> Result<(), Error> {
    sqlx::query(
        "UPDATE account_recovery_keys
         SET key_hash=$2, confirmed_at=now(), updated_at=now(),
             created_at=COALESCE(
                 (SELECT created_at FROM account_recovery_key_candidates
                  WHERE account_id=$1 AND key_hash=$2), created_at)
         WHERE account_id=$1",
    )
    .bind(id)
    .bind(digest)
    .execute(&mut *conn)
    .await?;
    event(conn, id, "confirmed").await
}
async fn event(conn: &mut PgConnection, id: AccountId, kind: &str) -> Result<(), Error> {
    sqlx::query("INSERT INTO account_recovery_key_events (account_id,kind) VALUES ($1,$2)")
        .bind(id)
        .bind(kind)
        .execute(conn)
        .await?;
    Ok(())
}

async fn revoke_key(conn: &mut PgConnection, id: AccountId) -> Result<bool, sqlx::Error> {
    revoke_key_where(conn, id, false).await
}

async fn revoke_key_where(
    conn: &mut PgConnection,
    id: AccountId,
    unconfirmed_only: bool,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "WITH revoked AS (
             UPDATE account_recovery_keys SET revoked_at=now(),updated_at=now()
             WHERE account_id=$1 AND used_at IS NULL AND revoked_at IS NULL
               AND (NOT $2 OR confirmed_at IS NULL)
             RETURNING account_id
         )
         INSERT INTO account_recovery_key_events (account_id,kind)
         SELECT account_id,'revoked' FROM revoked",
    )
    .bind(id)
    .bind(unconfirmed_only)
    .execute(conn)
    .await?;
    Ok(result.rows_affected() == 1)
}
pub fn normalize(raw: &str) -> String {
    raw.bytes()
        .filter(u8::is_ascii_alphanumeric)
        .map(|b| char::from(b.to_ascii_uppercase()))
        .collect()
}
pub(crate) fn validate_key(raw: &str) -> Result<(), Error> {
    if raw.is_empty() || raw.len() > 160 {
        Err(Error::InvalidInput)
    } else if normalize(raw).is_empty() {
        Err(Error::Rejected)
    } else {
        Ok(())
    }
}
const ARGON2_CONCURRENCY: u32 = 2;
pub(super) static ARGON2_SLOTS: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(ARGON2_CONCURRENCY as usize);

/// Bound the Argon2 work for a recovery request before it opens its transaction.
/// The small bound keeps recovery from filling the queue shared with sign-in.
pub(crate) struct Argon2Slot(Arc<tokio::sync::SemaphorePermit<'static>>);

impl Argon2Slot {
    pub(crate) async fn acquire() -> Result<Self, Error> {
        let permit = ARGON2_SLOTS
            .acquire()
            .await
            .map_err(|_| Error::Unavailable)?;
        Ok(Self(Arc::new(permit)))
    }

    pub(crate) async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, Error> {
        // Cancelling the caller must keep the slot reserved until blocking work ends.
        // The work also queues for the process-wide bound; slot first, then gate.
        let permit = Arc::clone(&self.0);
        password::run_blocking(move || {
            let _permit = permit;
            work()
        })
        .await
        .map_err(|_| Error::Unavailable)
    }

    pub(crate) async fn generate_candidate(self) -> Result<(String, String), Error> {
        let mut bytes = [0u8; 20];
        getrandom::fill(&mut bytes).map_err(|_| Error::Unavailable)?;
        let mut raw = String::from("OTERYN");
        for group in bytes.chunks(4) {
            raw.push('-');
            for byte in group {
                raw.push_str(&format!("{byte:02X}"));
            }
        }
        let normalized = normalize(&raw);
        let digest = self
            .run(move || password::hash(&normalized))
            .await?
            .map_err(|_| Error::Unavailable)?;
        Ok((raw, digest))
    }

    // Argon2 verifies the derived hash with a constant-time comparison.
    pub(crate) async fn matches_digest(
        self,
        digest: Option<String>,
        raw: &str,
    ) -> Result<bool, Error> {
        let normalized = normalize(raw);
        self.run(move || digest.is_some_and(|stored| password::verify(&normalized, &stored)))
            .await
    }
}
/// Revoke credentials transactionally before committing recovery.
pub fn integrated_security(conn: &mut PgConnection, id: AccountId) -> ResetFuture<'_> {
    Box::pin(async move {
        for statement in [
            "DELETE FROM account_password_resets WHERE account_id=$1",
            "DELETE FROM account_mfa_tokens WHERE account_id=$1",
            "DELETE FROM account_recovery_codes WHERE account_id=$1",
            "DELETE FROM account_mfa_totp WHERE account_id=$1",
            "UPDATE accounts SET login_mfa_required=false WHERE id=$1",
        ] {
            sqlx::query(statement).bind(id).execute(&mut *conn).await?;
        }
        revoke_passkeys(conn, id).await?;
        revoke_authorizations(conn, id).await?;
        Ok(())
    })
}

async fn revoke_passkeys(conn: &mut PgConnection, id: AccountId) -> Result<(), sqlx::Error> {
    for statement in [
        "DELETE FROM account_passkeys WHERE account_id=$1",
        "DELETE FROM passkey_ceremonies WHERE account_id=$1",
    ] {
        sqlx::query(statement).bind(id).execute(&mut *conn).await?;
    }
    Ok(())
}

/// Call under the account lock when replacing its password. These credentials
/// may have been enrolled using the old password, even when their routes are disabled now.
pub(crate) async fn revoke_password_replacement_credentials(
    conn: &mut PgConnection,
    id: AccountId,
) -> Result<(), sqlx::Error> {
    revoke_passkeys(conn, id).await?;
    revoke_key(conn, id).await?;
    Ok(())
}

/// Call under the account lock when an e-mailed reset replaces the password.
/// Passkeys, an unconfirmed key and pending replacement candidates are discarded.
/// A confirmed recovery key and TOTP stay only when at least one second factor
/// was confirmed more than 8 days earlier; otherwise the key, TOTP and its
/// backup codes are revoked too, as no factor has been in place long enough.
pub(crate) async fn revoke_mailbox_reset_credentials(
    conn: &mut PgConnection,
    id: AccountId,
) -> Result<(), sqlx::Error> {
    revoke_passkeys(conn, id).await?;
    sqlx::query("DELETE FROM account_recovery_key_candidates WHERE account_id=$1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    let established: bool = sqlx::query_scalar(SECOND_FACTOR_ESTABLISHED)
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
    if established {
        revoke_key_where(conn, id, true).await?;
        return Ok(());
    }
    revoke_key(conn, id).await?;
    for statement in [
        "DELETE FROM account_recovery_codes WHERE account_id=$1",
        "DELETE FROM account_mfa_totp WHERE account_id=$1",
        "UPDATE accounts SET login_mfa_required=false,updated_at=now() WHERE id=$1",
    ] {
        sqlx::query(statement).bind(id).execute(&mut *conn).await?;
    }
    Ok(())
}

/// True when the account has a live second factor confirmed more than 8 days
/// ago, the same hold as an e-mail change. Measured by the database clock.
const SECOND_FACTOR_ESTABLISHED: &str = "SELECT EXISTS(
        SELECT 1 FROM account_recovery_keys
        WHERE account_id=$1 AND used_at IS NULL AND revoked_at IS NULL
          AND confirmed_at < clock_timestamp()-interval '8 days')
    OR EXISTS(
        SELECT 1 FROM account_mfa_totp
        WHERE account_id=$1 AND confirmed
          AND coalesce(confirmed_at,created_at) < clock_timestamp()-interval '8 days')";

/// The caller holds the owner lock. Pending signups have no verified recipient.
pub(crate) async fn password_notice(
    pool: &PgPool,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: AccountId,
) -> Result<(), sqlx::Error> {
    let eligible: bool = sqlx::query_scalar(
        "SELECT status='active' AND email_verified_at IS NOT NULL FROM accounts WHERE id=$1",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await?;
    if eligible {
        let unavailable = || sqlx::Error::Protocol("security notification unavailable".into());
        crate::sessions::security_notifications(pool.clone())
            .map_err(|_| unavailable())?
            .enqueue(tx, id, &oteryn_notify::EmailTemplate::PasswordChanged)
            .await
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)?;
    }
    Ok(())
}

/// Queues a security notice outside any transaction that holds locks. Delivery
/// is best effort: the confirmation it reports has already committed.
pub(crate) async fn security_notice(
    pool: &sqlx::PgPool,
    id: AccountId,
    template: oteryn_notify::EmailTemplate,
) {
    let queued = async {
        let notifications = crate::sessions::security_notifications(pool.clone())
            .map_err(|_| sqlx::Error::Protocol("security notification unavailable".into()))?;
        let mut tx = pool.begin().await?;
        notifications
            .enqueue(&mut tx, id, &template)
            .await
            .map_err(|_| sqlx::Error::Protocol("security notification unavailable".into()))?;
        tx.commit().await
    }
    .await;
    if queued.is_err() {
        tracing::warn!(kind = "security_notice", "security notice was not queued");
    }
}

/// Shared transactional revocation; callers retain MFA and advance the native generation.
pub async fn revoke_authorizations(
    conn: &mut PgConnection,
    id: AccountId,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE account_password_resets SET used_at=coalesce(used_at,clock_timestamp()),updated_at=clock_timestamp(),
            key_reissue_grant_hash=NULL,key_reissue_key_hash=NULL,key_reissue_expires_at=NULL,
            key_reissue_email=NULL,key_reissue_backup_verified_at=NULL
         WHERE account_id=$1 AND (used_at IS NULL OR key_reissue_grant_hash IS NOT NULL)")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    revoke_sessions(conn, id).await
}

pub(crate) async fn revoke_sessions(
    conn: &mut PgConnection,
    id: AccountId,
) -> Result<(), sqlx::Error> {
    for statement in [
        "UPDATE oauth_authorization_codes SET revoked_at=now(),updated_at=now() WHERE account_id=$1 AND revoked_at IS NULL",
        "UPDATE oauth_token_families SET revoked_at=now(),updated_at=now() WHERE account_id=$1 AND revoked_at IS NULL",
        "UPDATE device_sessions SET revoked_at=coalesce(revoked_at,floor(extract(epoch FROM clock_timestamp()))::bigint),updated_at=now() WHERE account_id=$1",
        "DELETE FROM account_mfa_tokens WHERE account_id=$1",
    ] {
        sqlx::query(statement).bind(id).execute(&mut *conn).await?;
    }
    Ok(())
}
#[cfg(test)]
#[path = "recovery_key_tests.rs"]
mod tests;
