//! One-time account recovery. All mutations serialize on the account row.
use crate::{
    accounts::{Account, AccountId, normalize_email},
    password,
};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use std::{future::Future, pin::Pin};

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
}
impl RecoveryKeys {
    pub fn new(pool: PgPool) -> Self {
        Self {
            breach: crate::breach::Checker::from_env(pool.clone()),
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
    // Keep password verification outside the writer's lock budget. The caller
    // must check this exact hash again after taking the account lock.
    async fn verify_password(&self, id: AccountId, current: &str) -> Result<String, Error> {
        if current.is_empty() || current.len() > 1024 {
            return Err(Error::InvalidInput);
        }
        let hash: String = sqlx::query_scalar(
            "SELECT password_hash FROM accounts WHERE id=$1
             AND status IN ('active','pending_verification')",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::Rejected)?;
        let current = current.to_owned();
        let (hash, verified) = expensive(move || {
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
    async fn lock_authorized(
        conn: &mut PgConnection,
        id: AccountId,
        password_hash: &str,
    ) -> Result<(), Error> {
        if Self::locked(conn, id).await?.password_hash == password_hash {
            Ok(())
        } else {
            Err(Error::Rejected)
        }
    }
    pub async fn generate(
        &self,
        id: impl Into<crate::mutation_actor::MutationActor>,
        current: &str,
    ) -> Result<String, Error> {
        let actor = id.into();
        let id = actor.account;
        self.gate()?;
        let password_hash = self.verify_password(id, current).await?;
        let (raw, digest) = generate_candidate().await?;
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        Self::lock_authorized(&mut tx, id, &password_hash).await?;
        if !actor.live(&mut tx).await? {
            return Err(Error::Rejected);
        }
        Self::verified(&mut tx, id).await?;

        crate::reset::clear_key_reissue(&mut tx, id).await?;
        store_candidate(&mut tx, id, &raw, &digest).await?;
        tx.commit().await?;
        Ok(raw)
    }
    pub async fn confirm(
        &self,
        id: impl Into<crate::mutation_actor::MutationActor>,
        current: &str,
        raw: &str,
    ) -> Result<(), Error> {
        let actor = id.into();
        let id = actor.account;
        self.gate()?;
        validate_key(raw)?;
        let password_hash = self.verify_password(id, current).await?;
        let fingerprint = candidate_fingerprint(raw);
        let digest = candidate_digest(&self.pool, id, &fingerprint)
            .await?
            .ok_or(Error::Rejected)?;
        if !matches_digest(Some(digest.clone()), raw).await? {
            return Err(Error::Rejected);
        }
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        Self::lock_authorized(&mut tx, id, &password_hash).await?;
        if !actor.live(&mut tx).await? {
            return Err(Error::Rejected);
        }
        Self::verified(&mut tx, id).await?;

        if candidate_digest(&mut *tx, id, &fingerprint)
            .await?
            .as_deref()
            != Some(digest.as_str())
        {
            return Err(Error::Rejected);
        }
        crate::reset::clear_key_reissue(&mut tx, id).await?;
        mark_confirmed(&mut tx, id, &digest).await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn revoke(
        &self,
        id: impl Into<crate::mutation_actor::MutationActor>,
        current: &str,
    ) -> Result<(), Error> {
        let actor = id.into();
        let id = actor.account;
        self.gate()?;
        let password_hash = self.verify_password(id, current).await?;
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        Self::lock_authorized(&mut tx, id, &password_hash).await?;
        if !actor.live(&mut tx).await? {
            return Err(Error::Rejected);
        }

        let result=sqlx::query("UPDATE account_recovery_keys SET revoked_at=now(),updated_at=now() WHERE account_id=$1 AND used_at IS NULL AND revoked_at IS NULL").bind(id).execute(&mut *tx).await?;
        if result.rows_affected() != 1 {
            return Err(Error::Rejected);
        }
        crate::reset::clear_key_reissue(&mut tx, id).await?;
        event(&mut tx, id, "revoked").await?;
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
        // Check every well-formed request before any account read or transaction.
        crate::breach::check(&self.breach, new_password)
            .await
            .map_err(|error| match error {
                crate::breach::BreachError::Breached => Error::Breached,
                crate::breach::BreachError::Unavailable => Error::Unavailable,
            })?;
        // Hash on every well-formed request, including unknown accounts.
        let new_password = new_password.to_owned();
        let hash = expensive(move || password::hash(&new_password))
            .await?
            .map_err(|_| Error::Unavailable)?;
        let id: AccountId = sqlx::query_scalar(
            "SELECT id FROM accounts WHERE lower(email)=$1
             AND status IN ('active','pending_verification')",
        )
        .bind(&email)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::Rejected)?;
        let digest = confirmed_digest(&self.pool, id)
            .await?
            .ok_or(Error::Rejected)?;
        if !matches_digest(Some(digest.clone()), raw).await? {
            return Err(Error::Rejected);
        }
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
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
        tx.commit().await?;
        Ok(id)
    }
}

async fn confirmed_digest<'e>(
    db: impl sqlx::PgExecutor<'e>,
    id: AccountId,
) -> Result<Option<String>, Error> {
    Ok(sqlx::query_scalar(
        "SELECT key_hash FROM account_recovery_keys WHERE account_id=$1
         AND confirmed_at IS NOT NULL AND used_at IS NULL AND revoked_at IS NULL",
    )
    .bind(id)
    .fetch_optional(db)
    .await?)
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
) -> Result<Option<String>, Error> {
    Ok(sqlx::query_scalar(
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
    .await?)
}

pub(crate) async fn generate_candidate() -> Result<(String, String), Error> {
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
    let digest = expensive(move || password::hash(&normalized))
        .await?
        .map_err(|_| Error::Unavailable)?;
    Ok((raw, digest))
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
// Argon2 verifies the derived hash with a constant-time comparison.
pub(crate) async fn matches_digest(digest: Option<String>, raw: &str) -> Result<bool, Error> {
    let normalized = normalize(raw);
    expensive(move || digest.is_some_and(|stored| password::verify(&normalized, &stored))).await
}

// The permit belongs to the blocking closure: cancelling a request must not
// admit more Argon2 work while its uncancellable computation is still running.
pub(super) static ARGON2_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
async fn expensive<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Error> {
    let permit = ARGON2_SLOTS
        .acquire()
        .await
        .map_err(|_| Error::Unavailable)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|_| Error::Unavailable)
}
/// Revoke credentials transactionally before committing recovery.
pub fn integrated_security(conn: &mut PgConnection, id: AccountId) -> ResetFuture<'_> {
    Box::pin(async move {
        for statement in [
            "DELETE FROM account_password_resets WHERE account_id=$1",
            "DELETE FROM account_mfa_tokens WHERE account_id=$1",
            "DELETE FROM account_recovery_codes WHERE account_id=$1",
            "DELETE FROM account_mfa_totp WHERE account_id=$1",
            "DELETE FROM account_passkeys WHERE account_id=$1",
            "DELETE FROM passkey_ceremonies WHERE account_id=$1",
            "UPDATE accounts SET login_mfa_required=false WHERE id=$1",
        ] {
            sqlx::query(statement).bind(id).execute(&mut *conn).await?;
        }
        revoke_authorizations(conn, id).await?;
        Ok(())
    })
}
/// Shared transactional revocation; callers retain MFA and advance the native generation.
pub async fn revoke_authorizations(
    conn: &mut PgConnection,
    id: AccountId,
) -> Result<(), sqlx::Error> {
    for statement in [
        "UPDATE account_password_resets SET used_at=coalesce(used_at,clock_timestamp()),updated_at=clock_timestamp(),
            key_reissue_grant_hash=NULL,key_reissue_key_hash=NULL,key_reissue_expires_at=NULL
         WHERE account_id=$1 AND (used_at IS NULL OR key_reissue_grant_hash IS NOT NULL)",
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
