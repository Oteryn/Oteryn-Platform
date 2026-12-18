//! Credential changes serialize on the account row. Authentication adapters must apply
//! CSRF and rate limits before calling this API; no account ID is accepted from a form.
use crate::{AccountId, mfa, password};
use sqlx::{PgExecutor, PgPool, Postgres, Transaction, types::time::OffsetDateTime};
use std::{future::Future, pin::Pin, sync::Arc};

pub type EffectFuture<'a> = Pin<Box<dyn Future<Output = Result<(), sqlx::Error>> + Send + 'a>>;
/// T16/T21 composition seam. Implementations must revoke authorization codes, OAuth
/// access/refresh families, remembered devices and trusted devices in this transaction.
/// They must also enforce any activated native non-rollback witness. Never commit here.
pub trait AuthorizationRevoker: Send + Sync {
    fn revoke<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: AccountId,
    ) -> EffectFuture<'a>;
}
/// Missing dependencies are unavailable, rather than silently treated as empty tables.
#[derive(Debug)]
pub struct UnavailableRevoker;
impl AuthorizationRevoker for UnavailableRevoker {
    fn revoke<'a>(
        &'a self,
        _: &'a mut Transaction<'_, Postgres>,
        _: AccountId,
    ) -> EffectFuture<'a> {
        Box::pin(async {
            Err(sqlx::Error::Protocol(
                "authorization revocation unavailable".into(),
            ))
        })
    }
}
/// Integrated authorization revocation, using the same effects as account recovery.
#[derive(Debug)]
pub struct TransactionalRevoker;
impl AuthorizationRevoker for TransactionalRevoker {
    fn revoke<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: AccountId,
    ) -> EffectFuture<'a> {
        Box::pin(async move { crate::recovery_key::revoke_authorizations(tx, account).await })
    }
}
#[derive(Clone)]
pub struct Credentials {
    pub pool: PgPool,
    pub enabled: bool,
    pub revoker: Arc<dyn AuthorizationRevoker>,
    pub notifications: Arc<oteryn_notify::Notifications>,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Changed,
    Refused,
    Invalid,
    /// The new password appears in known data breaches; nothing changed.
    Breached,
    /// The breached-password check could not run; nothing changed.
    Unavailable,
}
/// Sensitive fields are always redacted in Debug output.
pub struct PasswordChange {
    pub current_password: String,
    pub password: String,
    pub password_confirmation: String,
    /// Second proof required while a confirmed recovery key exists: an
    /// authenticator code, a backup code or the current recovery key.
    pub step_up: String,
}
impl PasswordChange {
    pub fn valid(&self) -> bool {
        !self.current_password.is_empty()
            && self.current_password.len() <= 1024
            && password::valid(&self.password)
            && self.password == self.password_confirmation
            && self.password != self.current_password
    }
}
impl Credentials {
    /// `session_hash` is SHA-256 of the server-issued browser cookie, never an account ID.
    pub async fn change(
        &self,
        session_hash: &[u8],
        input: PasswordChange,
    ) -> Result<Outcome, sqlx::Error> {
        let checker = crate::breach::Checker::from_env(self.pool.clone());
        self.change_with(&checker, session_hash, input).await
    }
    /// [`Credentials::change`] with an explicit breached-password range source.
    pub async fn change_with(
        &self,
        checker: &crate::breach::Checker,
        session_hash: &[u8],
        input: PasswordChange,
    ) -> Result<Outcome, sqlx::Error> {
        if !self.enabled {
            return Ok(Outcome::Refused);
        }
        if !input.valid() {
            return Ok(Outcome::Invalid);
        }
        // Before any transaction: no connection is held across the range request.
        match crate::breach::check(checker, &input.password).await {
            Ok(()) => {}
            Err(crate::breach::BreachError::Breached) => return Ok(Outcome::Breached),
            Err(crate::breach::BreachError::Unavailable) => return Ok(Outcome::Unavailable),
        }
        // The key comparison is Argon2 work, so it runs before the transaction;
        // `step_up::verify` rechecks the stored key under the account lock.
        let prepared = self.prepare_step_up(session_hash, &input.step_up).await?;
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        let Some((account, hash)) = authenticated(&mut tx, session_hash).await? else {
            return Ok(Outcome::Refused);
        };
        let verified = verify(input.current_password, hash).await?;
        if !verified {
            return Ok(Outcome::Refused);
        }
        // The change revokes the recovery key, so while one is confirmed the
        // password alone (which the mailbox can reset) is not enough.
        let mfa = mfa::Mfa::configured(self.pool.clone()).ok();
        if !crate::step_up::verify(
            &mut tx,
            mfa.as_ref(),
            account,
            crate::step_up::Action::RecoveryKey,
            &prepared,
            &input.step_up,
        )
        .await?
        {
            return Ok(Outcome::Refused);
        }
        let hash = tokio::task::spawn_blocking(move || password::hash(&input.password))
            .await
            .map_err(|_| sqlx::Error::Protocol("password hashing unavailable".into()))?
            .map_err(sqlx::Error::Protocol)?;
        // Revocation and the witness must succeed before any credential update commits.
        self.revoker.revoke(&mut tx, account).await?;
        crate::recovery_key::revoke_password_replacement_credentials(&mut tx, account).await?;
        crate::email_change::cancel_pending(&mut tx, account).await?;
        self.notifications
            .enqueue(
                &mut tx,
                account,
                &oteryn_notify::EmailTemplate::PasswordChanged,
            )
            .await
            .map_err(|_| sqlx::Error::Protocol("security notification unavailable".into()))?;
        sqlx::query(
            "INSERT INTO credential_security_events(account_id,kind) VALUES($1,'password_changed')",
        )
        .bind(account)
        .execute(&mut *tx)
        .await?;
        crate::mutation_actor::lock_browser_sessions(&mut tx, account).await?;
        let Some(deadline) =
            crate::mutation_actor::SessionDeadline::lock(&mut tx, account, session_hash).await?
        else {
            tx.rollback().await?;
            return Ok(Outcome::Refused);
        };
        sqlx::query("UPDATE accounts SET password_hash=$2,native_security_generation=native_security_generation+1,updated_at=now() WHERE id=$1")
            .bind(account).bind(hash).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
            .bind(account)
            .execute(&mut *tx)
            .await?;
        if !deadline.still_live(&mut tx).await? {
            tx.rollback().await?;
            return Ok(Outcome::Refused);
        }
        tx.commit().await?;
        Ok(Outcome::Changed)
    }
    async fn prepare_step_up(
        &self,
        session_hash: &[u8],
        proof: &str,
    ) -> Result<crate::step_up::Prepared, sqlx::Error> {
        if !crate::step_up::may_be_key(proof) {
            return Ok(crate::step_up::Prepared::default());
        }
        let account: Option<AccountId> =
            sqlx::query_scalar("SELECT account_id FROM web_sessions WHERE id_hash=$1")
                .bind(session_hash)
                .fetch_optional(&self.pool)
                .await?;
        let Some(account) = account else {
            return Ok(crate::step_up::Prepared::default());
        };
        let unavailable = |_| sqlx::Error::Protocol("step-up verification unavailable".into());
        let argon2 = crate::recovery_key::Argon2Slot::acquire()
            .await
            .map_err(unavailable)?;
        crate::step_up::prepare(&self.pool, &argon2, account, proof)
            .await
            .map_err(unavailable)
    }
    /// Returns the authenticated account only for a live, recently confirmed session.
    pub async fn require_sudo(
        &self,
        session_hash: &[u8],
    ) -> Result<Option<AccountId>, sqlx::Error> {
        if !self.enabled {
            return Ok(None);
        }
        sudo_account(&self.pool, session_hash).await
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SudoProof {
    Password,
    PasswordAndTotp,
}

/// Verify sudo factors under the account lock held by `authenticated`.
/// Require TOTP for enrolled accounts and for operations that mandate it.
/// The caller commits TOTP consumption together with session rotation.
pub async fn verify_sudo(
    pool: &PgPool,
    tx: &mut Transaction<'_, Postgres>,
    account: AccountId,
    current_password: String,
    password_hash: String,
    totp: Option<&str>,
    require_totp: bool,
) -> Result<Option<SudoProof>, sqlx::Error> {
    if !verify(current_password, password_hash).await? {
        return Ok(None);
    }
    if !require_totp && !mfa::confirmed(&mut **tx, account).await? {
        return Ok(Some(SudoProof::Password));
    }
    let Some(code) = totp else {
        return Ok(None);
    };
    let verified = mfa::Mfa::configured(pool.clone())?
        .verify_totp_in_connection(tx, account, code)
        .await?;
    Ok(verified.then_some(SudoProof::PasswordAndTotp))
}

/// Read current sudo on the same connection as the caller's authorization checks.
pub async fn sudo_account<'e>(
    db: impl PgExecutor<'e>,
    session_hash: &[u8],
) -> Result<Option<AccountId>, sqlx::Error> {
    sqlx::query_scalar("SELECT s.account_id FROM web_sessions s JOIN accounts a ON a.id=s.account_id WHERE s.id_hash=$1 AND s.idle_expires_at>clock_timestamp() AND s.absolute_expires_at>clock_timestamp() AND s.sudo_until>clock_timestamp() AND s.sudo_until<=clock_timestamp()+interval '15 minutes' AND a.status='active' AND a.email_verified_at IS NOT NULL")
            .bind(session_hash).fetch_optional(db).await
}

/// Record the successful sudo confirmation inside the session rotation transaction.
pub async fn record_sudo_confirmation(
    tx: &mut Transaction<'_, Postgres>,
    account: AccountId,
) -> Result<OffsetDateTime, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO credential_security_events(account_id,kind) VALUES($1,'sudo_confirmed')
         RETURNING clock_timestamp() + interval '15 minutes'",
    )
    .bind(account)
    .fetch_one(&mut **tx)
    .await
}
/// Shared with the binary sudo adapter. Hold this transaction's account lock until
/// identifier/CSRF rotation completes so a password change cannot race confirmation.
pub async fn authenticated(
    tx: &mut Transaction<'_, Postgres>,
    session_hash: &[u8],
) -> Result<Option<(AccountId, String)>, sqlx::Error> {
    if session_hash.len() != 32 {
        return Ok(None);
    }
    // Account first, session second: every credential mutation uses the same lock order.
    let row: Option<(AccountId,String)> = sqlx::query_as("SELECT a.id,a.password_hash FROM accounts a JOIN web_sessions s ON s.account_id=a.id WHERE s.id_hash=$1 AND a.status='active' AND a.email_verified_at IS NOT NULL FOR UPDATE OF a")
        .bind(session_hash).fetch_optional(&mut **tx).await?;
    let Some((id, hash)) = row else {
        return Ok(None);
    };
    let live: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM web_sessions WHERE id_hash=$1 AND account_id=$2 AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp())")
        .bind(session_hash).bind(id).fetch_one(&mut **tx).await?;
    Ok(live.then_some((id, hash)))
}
pub async fn verify(secret: String, hash: String) -> Result<bool, sqlx::Error> {
    if secret.is_empty() || secret.len() > 1024 {
        return Ok(false);
    }
    tokio::task::spawn_blocking(move || password::verify(&secret, &hash))
        .await
        .map_err(|_| sqlx::Error::Protocol("password verification unavailable".into()))
}
#[cfg(test)]
#[path = "credentials_tests.rs"]
mod tests;

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}
impl std::fmt::Debug for PasswordChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PasswordChange([redacted])")
    }
}
