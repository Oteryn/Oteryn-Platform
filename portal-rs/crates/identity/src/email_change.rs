//! D14 email changes. All entry points require an explicit feature flag.
//! Security proofs and global authorization revocation are transactional ports:
//! T06/T05b and OAuth/device owners must supply them before enabling requests.
//! Unknown proof or revocation state denies; there is no production allow adapter.
use crate::{AccountId, accounts::normalize_email, password, verify::token_hash};
use sqlx::{PgConnection, PgPool, Postgres, Transaction, types::time::OffsetDateTime};
use std::{future::Future, pin::Pin, sync::Arc};
use uuid::Uuid;

#[path = "email_change_mail.rs"]
mod mail;
pub use mail::{Worker, text};

#[path = "email_change_settings.rs"]
mod settings;
pub use settings::{Backup, ManageAction, ManageRequest, Pending, Settings};

type FutureResult<'a, T> = Pin<Box<dyn Future<Output = Result<T, sqlx::Error>> + Send + 'a>>;
/// Verify account-bound MFA or consume a recovery key in the supplied transaction.
/// A true result must be based on authoritative, replay-protected evidence.
/// Revocation must cover OAuth families and device sessions, or return false.
pub trait Security: Send + Sync {
    fn proof<'a>(
        &'a self,
        db: &'a mut PgConnection,
        account: AccountId,
        recovery: bool,
        proof: &'a str,
    ) -> FutureResult<'a, bool>;
    fn resume_recovery<'a>(
        &'a self,
        _: &'a mut PgConnection,
        _: AccountId,
        _: OffsetDateTime,
        _: &'a str,
    ) -> FutureResult<'a, bool> {
        Box::pin(async { Ok(false) })
    }
    fn revoke<'a>(&'a self, db: &'a mut PgConnection, account: AccountId)
    -> FutureResult<'a, bool>;
}
#[derive(Debug)]
pub struct DenySecurity;
impl Security for DenySecurity {
    fn proof<'a>(
        &'a self,
        _: &'a mut PgConnection,
        _: AccountId,
        _: bool,
        _: &'a str,
    ) -> FutureResult<'a, bool> {
        Box::pin(async { Ok(false) })
    }
    fn revoke<'a>(&'a self, _: &'a mut PgConnection, _: AccountId) -> FutureResult<'a, bool> {
        Box::pin(async { Ok(false) })
    }
}
/// Transactional proof consumption and shared authorization revocation.
#[derive(Debug)]
pub struct TransactionalSecurity(pub crate::mfa::Mfa);
impl Security for TransactionalSecurity {
    fn proof<'a>(
        &'a self,
        db: &'a mut PgConnection,
        account: AccountId,
        recovery: bool,
        proof: &'a str,
    ) -> FutureResult<'a, bool> {
        Box::pin(async move {
            if !recovery {
                return self.0.verify_totp_in_connection(db, account, proof).await;
            }
            let stored: Option<String> = sqlx::query_scalar("SELECT key_hash FROM account_recovery_keys WHERE account_id=$1 AND confirmed_at IS NOT NULL AND used_at IS NULL AND revoked_at IS NULL FOR UPDATE").bind(account).fetch_optional(&mut *db).await?;
            let valid = verify_recovery_key(stored, proof).await?;
            if valid {
                sqlx::query("UPDATE account_recovery_keys SET used_at=now(),updated_at=now() WHERE account_id=$1").bind(account).execute(&mut *db).await?;
                sqlx::query(
                    "INSERT INTO account_recovery_key_events(account_id,kind) VALUES($1,'used')",
                )
                .bind(account)
                .execute(db)
                .await?;
            }
            Ok(valid)
        })
    }
    fn resume_recovery<'a>(
        &'a self,
        db: &'a mut PgConnection,
        account: AccountId,
        used_at: OffsetDateTime,
        proof: &'a str,
    ) -> FutureResult<'a, bool> {
        Box::pin(async move {
            let stored = sqlx::query_scalar(
                "SELECT key_hash FROM account_recovery_keys
                 WHERE account_id=$1 AND used_at=$2 AND confirmed_at IS NOT NULL
                   AND revoked_at IS NULL FOR UPDATE",
            )
            .bind(account)
            .bind(used_at)
            .fetch_optional(db)
            .await?;
            verify_recovery_key(stored, proof).await
        })
    }
    fn revoke<'a>(
        &'a self,
        db: &'a mut PgConnection,
        account: AccountId,
    ) -> FutureResult<'a, bool> {
        Box::pin(async move {
            crate::recovery_key::revoke_authorizations(db, account).await?;
            Ok(true)
        })
    }
}
async fn verify_recovery_key(stored: Option<String>, proof: &str) -> Result<bool, sqlx::Error> {
    // Match the Argon2 work for accounts without a usable key, with bounded concurrency.
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let permit = SLOTS
        .acquire()
        .await
        .map_err(|_| sqlx::Error::Protocol("proof verification unavailable".into()))?;
    let raw = crate::recovery_key::normalize(proof);
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        if let Some(hash) = stored {
            Ok(password::verify(&raw, &hash))
        } else {
            password::hash(&raw)
                .map(|_| false)
                .map_err(|_| sqlx::Error::Protocol("proof verification unavailable".into()))
        }
    })
    .await
    .map_err(|_| sqlx::Error::Protocol("proof verification unavailable".into()))?
}

/// Cancels every unapplied email change. Password reset and recovery call this
/// with the account row locked, so a confirmation link issued before the owner
/// recovered the account cannot install the requested address afterwards.
pub(crate) async fn cancel_pending(
    conn: &mut PgConnection,
    account: AccountId,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE account_email_changes SET cancelled_at=now(),updated_at=now() WHERE account_id=$1 AND applied_at IS NULL AND cancelled_at IS NULL AND reverted_at IS NULL")
        .bind(account)
        .execute(conn)
        .await?;
    Ok(())
}
#[derive(Clone)]
pub struct Service {
    pub pool: PgPool,
    pub enabled: bool,
    pub security: Arc<dyn Security>,
    /// Canonical HTTPS portal origin, supplied by deployment configuration.
    pub origin: String,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Requested,
    Confirmed,
    Changed,
    BackupConfirmed,
    BackupRemoved,
    BackupRestored,
    Cancelled,
    Reverted,
    Refused,
}
#[derive(serde::Deserialize, Default)]
#[serde(default)]
pub struct Request {
    pub email: String,
    pub email_confirmation: String,
    pub current_password: String,
    pub proof: String,
    pub recovery: bool,
    pub backup: bool,
}
impl Request {
    fn valid(&self) -> bool {
        !self.current_password.is_empty()
            && self.current_password.len() <= 1024
            && self.valid_target()
    }

    fn valid_target(&self) -> bool {
        valid_email(&normalize_email(&self.email))
            && normalize_email(&self.email) == normalize_email(&self.email_confirmation)
            && !self.proof.is_empty()
            && self.proof.len() <= 1024
    }
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
pub struct RecoveryRequest {
    pub current_email: String,
    pub email: String,
    pub email_confirmation: String,
    pub proof: String,
}

enum Requester {
    SignedIn(crate::mutation_actor::MutationActor),
    Recovery(String),
}

async fn password_matches(password: String, hash: String) -> Result<bool, sqlx::Error> {
    tokio::task::spawn_blocking(move || password::verify(&password, &hash))
        .await
        .map_err(|_| sqlx::Error::Protocol("password verifier unavailable".into()))
}

fn valid_email(email: &str) -> bool {
    email.len() <= 254 && email.is_ascii() && email_address::EmailAddress::is_valid(email)
}
pub fn valid_token(token: &str) -> bool {
    token.len() == 64
        && token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn random_token() -> Result<String, sqlx::Error> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes)
        .map_err(|_| sqlx::Error::Protocol("secure randomness unavailable".into()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}
#[derive(sqlx::FromRow)]
struct Change {
    id: Uuid,
    account_id: Uuid,
    kind: String,
    created_at: OffsetDateTime,
    old_email: String,
    new_email: String,
    confirmed_at: Option<OffsetDateTime>,
    applied_at: Option<OffsetDateTime>,
    cancelled_at: Option<OffsetDateTime>,
    reverted_at: Option<OffsetDateTime>,
    apply_after: OffsetDateTime,
    expires_at: OffsetDateTime,
    recovery_key_used_at: Option<OffsetDateTime>,
    prior_backup_email: Option<String>,
    prior_backup_verified_at: Option<OffsetDateTime>,
    revert_until: OffsetDateTime,
}
pub(crate) fn valid_origin(origin: &str) -> bool {
    origin.starts_with("https://")
        && origin.len() <= 2048
        && !origin[8..].is_empty()
        && !origin[8..].contains(['/', '?', '#', '<', '>', '"', '\'', ' ', '\r', '\n'])
}

impl Service {
    pub fn ready(&self) -> bool {
        self.enabled && valid_origin(&self.origin)
    }
    pub async fn request(
        &self,
        account: impl Into<crate::mutation_actor::MutationActor>,
        input: Request,
    ) -> Result<Outcome, sqlx::Error> {
        if !self.ready() || !input.valid() {
            return Ok(Outcome::Refused);
        }
        self.request_as(Requester::SignedIn(account.into()), input)
            .await
    }

    pub async fn recover(&self, input: RecoveryRequest) -> Result<Outcome, sqlx::Error> {
        let current = normalize_email(&input.current_email);
        let request = Request {
            email: input.email,
            email_confirmation: input.email_confirmation,
            proof: input.proof,
            recovery: true,
            ..Request::default()
        };
        if !self.ready()
            || !valid_email(&current)
            || request.proof.len() > 160
            || !request.valid_target()
        {
            return Ok(Outcome::Refused);
        }
        self.request_as(Requester::Recovery(current), request).await
    }

    async fn request_as(
        &self,
        requester: Requester,
        input: Request,
    ) -> Result<Outcome, sqlx::Error> {
        let new = normalize_email(&input.email);
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        // The address claim precedes the account row, as on registration.
        crate::accounts::claim_lock(&mut tx, &new).await?;
        let (account, current_email) = match &requester {
            Requester::SignedIn(actor) => (Some(actor.account), None),
            Requester::Recovery(email) => (None, Some(email.as_str())),
        };
        let row: Option<(Uuid, String, String, String)> = sqlx::query_as(
            "SELECT id,email,password_hash,locale FROM accounts
             WHERE (id=$1 OR lower(email)=$2) AND status='active' AND email_verified_at IS NOT NULL
             AND email_change_blocked_until<=clock_timestamp() FOR UPDATE",
        )
        .bind(account)
        .bind(current_email)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((account, old, hash, locale)) = row else {
            if current_email.is_some() {
                tx.rollback().await?;
                verify_recovery_key(None, &input.proof).await?;
            }
            return Ok(Outcome::Refused);
        };
        if let Requester::SignedIn(actor) = &requester {
            if !actor.live(&mut tx).await? {
                return Ok(Outcome::Refused);
            }
            if !password_matches(input.current_password, hash).await? {
                return Ok(Outcome::Refused);
            }
        }
        let kind = if input.backup { "backup" } else { "primary" };
        if input.recovery
            && let Some((id, used_at)) = sqlx::query_as(
                "SELECT c.id,c.recovery_key_used_at FROM account_email_changes c
                 WHERE c.account_id=$1 AND c.old_email=$2 AND c.kind=$3 AND c.recovery_key_used_at IS NOT NULL
                   AND c.applied_at IS NULL AND c.cancelled_at IS NULL AND c.reverted_at IS NULL
                   AND c.revert_until>clock_timestamp() AND c.recovery_retries<3
                   AND EXISTS(SELECT FROM account_recovery_keys k WHERE k.account_id=c.account_id
                       AND k.used_at=c.recovery_key_used_at AND k.confirmed_at IS NOT NULL
                       AND k.revoked_at IS NULL)
                   AND (c.expires_at<=clock_timestamp() OR EXISTS(
                       SELECT FROM account_email_change_mail m WHERE m.change_id=c.id
                       AND m.recipient=c.new_email AND m.delivered_at IS NULL
                       AND m.recovery_attempt=c.recovery_retries
                       AND (m.delivery_attempts>=3 OR m.next_attempt_at='infinity')
                   )) FOR UPDATE",
            )
            .bind(account)
            .bind(&old)
            .bind(kind)
            .fetch_optional(&mut *tx)
            .await?
        {
            let outcome = self
                .retry_recovery(
                    &mut tx,
                    (id, account, used_at),
                    &input.proof,
                    &old,
                    &new,
                    &locale,
                )
                .await?;
            if outcome == Outcome::Requested {
                tx.commit().await?;
            }
            return Ok(outcome);
        }

        if !self
            .security
            .proof(&mut tx, account, input.recovery, &input.proof)
            .await?
            || new == old
            || !available(&mut tx, account, &new).await?
        {
            return Ok(Outcome::Refused);
        }
        if !input.backup && has_live_primary_revert(&mut tx, account).await? {
            return Ok(Outcome::Refused);
        }
        if input.recovery {
            if !self.revoke_sessions(&mut tx, account).await? {
                return Ok(Outcome::Refused);
            }
            sqlx::query("UPDATE accounts SET native_security_generation=native_security_generation+1,updated_at=now() WHERE id=$1")
                .bind(account)
                .execute(&mut *tx)
                .await?;
            cancel_pending(&mut tx, account).await?;
        } else {
            sqlx::query("UPDATE account_email_changes SET cancelled_at=now(),updated_at=now() WHERE account_id=$1 AND kind=$2 AND applied_at IS NULL AND cancelled_at IS NULL AND reverted_at IS NULL").bind(account).bind(kind).execute(&mut *tx).await?;
        }
        let confirmation = random_token()?;
        let revert = random_token()?;
        let id = Uuid::now_v7();
        // Use the timestamp after taking the account lock, so rollback compares
        // primary requests and backup confirmations in their serialized order.
        sqlx::query(
            "INSERT INTO account_email_changes
                (id,account_id,kind,old_email,new_email,confirmation_hash,revert_hash,immediate,
                 apply_after,expires_at,revert_until,created_at,updated_at,recovery_key_used_at)
             SELECT $1,$2,$3,$4,$5,$6,$7,$8,
                    requested_at+CASE WHEN $8 THEN interval '0' ELSE interval '7 days' END,
                    requested_at+interval '8 days',requested_at+interval '30 days',
                    requested_at,requested_at,
                    (SELECT used_at FROM account_recovery_keys
                     WHERE $9 AND account_id=$2 AND used_at=now() AND revoked_at IS NULL)
             FROM (SELECT clock_timestamp() AS requested_at) stamp",
        )
        .bind(id)
        .bind(account)
        .bind(kind)
        .bind(&old)
        .bind(&new)
        .bind(token_hash(&confirmation))
        .bind(token_hash(&revert))
        .bind(input.recovery || input.backup)
        .bind(input.recovery)
        .execute(&mut *tx)
        .await?;
        mail::enqueue(
            &mut tx,
            id,
            &new,
            &locale,
            "confirm",
            &format!("{}/email-change/confirm/{confirmation}", self.origin),
        )
        .await?;
        mail::enqueue(
            &mut tx,
            id,
            &old,
            &locale,
            "revert",
            &format!("{}/email-change/revert/{revert}", self.origin),
        )
        .await?;
        tx.commit().await?;
        Ok(Outcome::Requested)
    }
    async fn retry_recovery(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        (id, account, used_at): (Uuid, AccountId, OffsetDateTime),
        proof: &str,
        old: &str,
        new: &str,
        locale: &str,
    ) -> Result<Outcome, sqlx::Error> {
        if !self
            .security
            .resume_recovery(tx, account, used_at, proof)
            .await?
            || new == old
            || !available(tx, account, new).await?
            || !self.revoke_sessions(tx, account).await?
        {
            return Ok(Outcome::Refused);
        }
        let confirmation = random_token()?;
        let renewed = sqlx::query(
            "WITH stamp AS (SELECT clock_timestamp() AS renewed)
             UPDATE account_email_changes SET new_email=$2,confirmation_hash=$3,
                 confirmed_at=NULL, apply_after=stamp.renewed,
                 expires_at=least(revert_until,stamp.renewed+interval '8 days'),
                 updated_at=stamp.renewed, recovery_retries=recovery_retries+1
             FROM stamp WHERE id=$1 AND revert_until>stamp.renewed",
        )
        .bind(id)
        .bind(new)
        .bind(token_hash(&confirmation))
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if renewed != 1 {
            return Ok(Outcome::Refused);
        }
        sqlx::query(
            "UPDATE account_email_change_mail SET body='',next_attempt_at='infinity',
                 updated_at=clock_timestamp()
             WHERE change_id=$1 AND recipient<>$2 AND delivered_at IS NULL",
        )
        .bind(id)
        .bind(old)
        .execute(&mut **tx)
        .await?;
        sqlx::query("UPDATE accounts SET native_security_generation=native_security_generation+1,updated_at=now() WHERE id=$1")
            .bind(account)
            .execute(&mut **tx)
            .await?;
        mail::enqueue(
            tx,
            id,
            new,
            locale,
            "confirm",
            &format!("{}/email-change/confirm/{confirmation}", self.origin),
        )
        .await?;
        audit(tx, account, "identity.email_recovery_retried", id).await?;
        Ok(Outcome::Requested)
    }

    pub async fn confirm(&self, token: &str) -> Result<Outcome, sqlx::Error> {
        self.token(token, false).await
    }
    pub async fn revert(&self, token: &str) -> Result<Outcome, sqlx::Error> {
        self.token(token, true).await
    }
    async fn token(&self, token: &str, revert: bool) -> Result<Outcome, sqlx::Error> {
        if !self.ready() || !valid_token(token) {
            return Ok(Outcome::Refused);
        }
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        let id: Option<(Uuid, String)> = sqlx::query_as("SELECT account_id,CASE WHEN $2 THEN old_email ELSE new_email END FROM account_email_changes WHERE (NOT $2 AND confirmation_hash=$1) OR ($2 AND revert_hash=$1)").bind(token_hash(token)).bind(revert).fetch_optional(&mut *tx).await?;
        let Some((account, address)) = id else {
            return Ok(Outcome::Refused);
        };
        // The immutable target address is claimed before the account row; the
        // claims taken below reacquire this same lock.
        crate::accounts::claim_lock(&mut tx, &address).await?;
        // Every path locks account first, then the change, including the worker.
        let active: Option<(String, OffsetDateTime, bool)> = sqlx::query_as(
            "SELECT email,email_verified_at,
                    email_change_blocked_until=email_verified_at+interval '72 hours'
             FROM accounts WHERE id=$1 AND status='active' AND email_verified_at IS NOT NULL FOR UPDATE",
        )
        .bind(account)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((current, verified_at, installed_by_change)) = active else {
            return Ok(Outcome::Refused);
        };
        let change: Option<Change> = sqlx::query_as("SELECT * FROM account_email_changes WHERE (NOT $2 AND confirmation_hash=$1) OR ($2 AND revert_hash=$1) FOR UPDATE").bind(token_hash(token)).bind(revert).fetch_optional(&mut *tx).await?;
        let Some(change) = change else {
            // A recovery retry can replace the confirmation hash while the
            // original link is waiting for the address or account lock.
            return Ok(Outcome::Refused);
        };
        let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut *tx)
            .await?;
        if change.cancelled_at.is_some() || change.reverted_at.is_some() {
            return Ok(Outcome::Refused);
        }
        let result = if revert {
            if change.revert_until <= now {
                return Ok(Outcome::Refused);
            }
            if change.applied_at.is_none() {
                sqlx::query("UPDATE account_email_changes SET cancelled_at=now(),updated_at=now() WHERE id=$1").bind(change.id).execute(&mut *tx).await?;
                Outcome::Cancelled
            } else if change.kind == "backup" {
                let removed = sqlx::query("DELETE FROM account_backup_emails WHERE account_id=$1 AND email=$2 AND verified_at=$3")
                    .bind(account).bind(&change.new_email).bind(change.applied_at).execute(&mut *tx).await?.rows_affected();
                if removed != 1 {
                    return Ok(Outcome::Refused);
                }
                let restored = restore_backup(
                    &mut tx,
                    account,
                    change
                        .prior_backup_email
                        .as_deref()
                        .zip(change.prior_backup_verified_at),
                )
                .await?;
                let Some(restored) = restored else {
                    return Ok(Outcome::Refused);
                };
                invalidate_backup_reset(&mut tx, account).await?;
                mark_reverted(&mut tx, change.id).await?;
                if restored {
                    Outcome::BackupRestored
                } else {
                    Outcome::BackupRemoved
                }
            } else {
                let Some(superseded) = primary_revert_chain(
                    &mut tx,
                    &change,
                    &current,
                    verified_at,
                    installed_by_change,
                )
                .await?
                else {
                    return Ok(Outcome::Refused);
                };
                if !self.replace(&mut tx, &change, true).await? {
                    return Ok(Outcome::Refused);
                }
                if !superseded.is_empty() {
                    sqlx::query(
                        "UPDATE account_email_changes SET cancelled_at=now(),updated_at=now()
                                 WHERE id=ANY($1) AND reverted_at IS NULL AND cancelled_at IS NULL",
                    )
                    .bind(&superseded)
                    .execute(&mut *tx)
                    .await?;
                    // An ordinary reverse swap can retain the displaced
                    // address as a backup. A compromised chain cannot.
                    sqlx::query(
                        "DELETE FROM account_backup_emails b USING accounts a
                                 WHERE b.account_id=$1 AND a.id=b.account_id
                                   AND b.verified_at=a.email_verified_at",
                    )
                    .bind(account)
                    .execute(&mut *tx)
                    .await?;
                }
                sqlx::query(
                    "UPDATE account_email_changes c
                             SET reverted_at=a.email_verified_at,updated_at=a.email_verified_at
                             FROM accounts a WHERE c.id=$1 AND a.id=c.account_id",
                )
                .bind(change.id)
                .execute(&mut *tx)
                .await?;
                Outcome::Reverted
            }
        } else {
            if change.confirmed_at.is_some()
                || change.applied_at.is_some()
                || change.expires_at <= now
                || current != change.old_email
                || !recovery_proof_still_bound(&mut tx, &change).await?
            {
                return Ok(Outcome::Refused);
            }
            sqlx::query(
                "UPDATE account_email_changes SET confirmed_at=now(),updated_at=now() WHERE id=$1",
            )
            .bind(change.id)
            .execute(&mut *tx)
            .await?;
            if change.kind == "backup" {
                crate::accounts::claim_lock(&mut tx, &change.new_email).await?;
                let live: bool = sqlx::query_scalar("SELECT $1::timestamptz>clock_timestamp()")
                    .bind(change.expires_at)
                    .fetch_one(&mut *tx)
                    .await?;
                if !live {
                    return Ok(Outcome::Refused);
                }
                if !available(&mut tx, account, &change.new_email).await? {
                    return Ok(Outcome::Refused);
                }
                // Use a timestamp taken after the lock waits. A primary
                // change requested during the wait must see this as a newer backup.
                sqlx::query(
                    "WITH stamp AS (
                        UPDATE account_email_changes
                        SET applied_at=clock_timestamp(),updated_at=clock_timestamp(),
                            (prior_backup_email,prior_backup_verified_at) =
                            (SELECT email,verified_at FROM account_backup_emails WHERE account_id=$2)
                        WHERE id=$1 RETURNING applied_at
                     )
                     INSERT INTO account_backup_emails(account_id,email,verified_at)
                     SELECT $2,$3,applied_at FROM stamp
                     ON CONFLICT(account_id) DO UPDATE SET email=EXCLUDED.email,
                         verified_at=EXCLUDED.verified_at,updated_at=EXCLUDED.verified_at",
                )
                .bind(change.id)
                .bind(account)
                .bind(&change.new_email)
                .execute(&mut *tx)
                .await?;
                invalidate_backup_reset(&mut tx, account).await?;
                Outcome::BackupConfirmed
            } else if change.apply_after <= now {
                if !self.replace(&mut tx, &change, false).await? {
                    return Ok(Outcome::Refused);
                }
                mark_applied(&mut tx, change.id).await?;
                Outcome::Changed
            } else {
                Outcome::Confirmed
            }
        };
        tx.commit().await?;
        Ok(result)
    }
    async fn replace(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        c: &Change,
        revert: bool,
    ) -> Result<bool, sqlx::Error> {
        let email = if revert { &c.old_email } else { &c.new_email };
        crate::accounts::claim_lock(tx, email).await?;
        let live: bool = sqlx::query_scalar("SELECT $1::timestamptz>clock_timestamp()")
            .bind(if revert { c.revert_until } else { c.expires_at })
            .fetch_one(&mut **tx)
            .await?;
        if !live {
            return Ok(false);
        }
        if !revert && has_live_primary_revert(tx, c.account_id).await? {
            return Ok(false);
        }
        if !available(tx, c.account_id, email).await?
            || !self.revoke_sessions(tx, c.account_id).await?
        {
            return Ok(false);
        }
        sqlx::query("WITH stamp AS (SELECT clock_timestamp() AS applied)
                     UPDATE accounts SET email=$2,email_verified_at=stamp.applied,
                         email_change_blocked_until=stamp.applied+interval '72 hours',
                         native_security_generation=native_security_generation+1,updated_at=stamp.applied
                     FROM stamp WHERE id=$1")
            .bind(c.account_id)
            .bind(email)
            .execute(&mut **tx)
            .await?;
        if revert {
            // A later verification is part of the reverted period. Follow its
            // recorded predecessors to the backup that predated the request.
            let removed: Option<(String, OffsetDateTime)> = sqlx::query_as(
                "DELETE FROM account_backup_emails WHERE account_id=$1 AND verified_at>$2
                 AND NOT (email=$3 AND verified_at IS NOT DISTINCT FROM $4)
                 RETURNING email,verified_at",
            )
            .bind(c.account_id)
            .bind(c.created_at)
            .bind(&c.old_email)
            .bind(c.applied_at)
            .fetch_optional(&mut **tx)
            .await?;
            if let Some((email, verified_at)) = removed {
                let previous: Option<(String, OffsetDateTime)> = sqlx::query_as(
                    "WITH RECURSIVE history(email, verified_at) AS (
                         VALUES ($2::text,$3::timestamptz)
                         UNION ALL
                         SELECT e.prior_backup_email,e.prior_backup_verified_at
                         FROM history h JOIN account_email_changes e ON e.account_id=$1
                           AND e.applied_at=h.verified_at
                           AND (CASE WHEN e.kind='backup' THEN e.new_email ELSE e.old_email END)=h.email
                         WHERE h.verified_at>$4 AND e.prior_backup_verified_at<h.verified_at
                     )
                     SELECT email,verified_at FROM history WHERE verified_at<=$4
                     ORDER BY verified_at DESC LIMIT 1",
                )
                .bind(c.account_id)
                .bind(email)
                .bind(verified_at)
                .bind(c.created_at)
                .fetch_optional(&mut **tx)
                .await?;
                if restore_backup(
                    tx,
                    c.account_id,
                    previous
                        .as_ref()
                        .map(|(email, stamp)| (email.as_str(), *stamp)),
                )
                .await?
                .is_none()
                {
                    return Ok(false);
                }
            }
        } else {
            // Record the former backup when a primary/backup swap replaces it.
            sqlx::query(
                "UPDATE account_email_changes c
                 SET prior_backup_email=b.email,prior_backup_verified_at=b.verified_at
                 FROM account_backup_emails b WHERE c.id=$1 AND b.account_id=c.account_id
                   AND b.email=c.new_email",
            )
            .bind(c.id)
            .execute(&mut **tx)
            .await?;
        }
        // Swapping with a verified backup preserves the previous primary as backup.
        sqlx::query("UPDATE account_backup_emails b SET email=$3,verified_at=a.email_verified_at,updated_at=a.email_verified_at FROM accounts a WHERE b.account_id=$1 AND b.email=$2 AND a.id=b.account_id").bind(c.account_id).bind(email).bind(if revert { &c.new_email } else { &c.old_email }).execute(&mut **tx).await?;
        sqlx::query("UPDATE account_email_changes SET cancelled_at=now(),updated_at=now() WHERE account_id=$1 AND id<>$2 AND applied_at IS NULL AND cancelled_at IS NULL").bind(c.account_id).bind(c.id).execute(&mut **tx).await?;
        Ok(true)
    }
    async fn revoke_sessions(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: AccountId,
    ) -> Result<bool, sqlx::Error> {
        if !self.security.revoke(tx, account).await? {
            return Ok(false);
        }
        sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
            .bind(account)
            .execute(&mut **tx)
            .await?;
        Ok(true)
    }

    /// Worker applies only confirmed requests, with authoritative revocation available.
    pub async fn apply_due(&self) -> Result<usize, sqlx::Error> {
        if !self.ready() {
            return Ok(0);
        }
        let ids: Vec<(Uuid,Uuid,String)> = sqlx::query_as("SELECT c.id,c.account_id,c.new_email FROM account_email_changes c JOIN accounts a ON a.id=c.account_id WHERE a.status='active' AND a.email_verified_at IS NOT NULL AND a.email_change_blocked_until<=clock_timestamp() AND a.email=c.old_email AND kind='primary' AND confirmed_at IS NOT NULL AND applied_at IS NULL AND cancelled_at IS NULL AND reverted_at IS NULL AND apply_after<=clock_timestamp() AND expires_at>clock_timestamp() ORDER BY next_attempt_at,apply_after,c.id LIMIT 100 FOR UPDATE OF c SKIP LOCKED").fetch_all(&self.pool).await?;
        let mut count = 0;
        for (id, account, address) in ids {
            match self.apply_candidate(id, account, &address).await {
                Ok(applied) => count += usize::from(applied),
                Err(error) if crate::worker_lock::contended(&error) => {
                    let mut tx = crate::worker_lock::begin(&self.pool).await?;
                    match rotate_application(&mut tx, id).await {
                        Ok(()) => tx.commit().await?,
                        Err(error) if crate::worker_lock::contended(&error) => {
                            tx.rollback().await?
                        }
                        Err(error) => return Err(error),
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(count)
    }

    async fn apply_candidate(
        &self,
        id: Uuid,
        account: Uuid,
        address: &str,
    ) -> Result<bool, sqlx::Error> {
        let mut tx = crate::worker_lock::begin(&self.pool).await?;
        // Address claim before the account row, as in request and confirmation.
        crate::accounts::claim_lock(&mut tx, address).await?;
        let current: Option<String> = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1 AND status='active' AND email_verified_at IS NOT NULL AND email_change_blocked_until<=clock_timestamp() FOR UPDATE").bind(account).fetch_optional(&mut *tx).await?;
        let c: Option<Change> =
            sqlx::query_as("SELECT * FROM account_email_changes WHERE id=$1 FOR UPDATE")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(c) = c else {
            return Ok(false);
        };
        rotate_application(&mut tx, id).await?;
        let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut *tx)
            .await?;
        if current.as_deref() != Some(&c.old_email)
            || c.confirmed_at.is_none()
            || c.applied_at.is_some()
            || c.cancelled_at.is_some()
            || c.reverted_at.is_some()
            || c.apply_after > now
            || c.expires_at <= now
        {
            tx.commit().await?;
            return Ok(false);
        }
        let applied = self.replace(&mut tx, &c, false).await?;
        if applied {
            mark_applied(&mut tx, id).await?;
        }
        tx.commit().await?;
        Ok(applied)
    }
}
// Keep a reset link invalidated when restoring an older verification stamp.
async fn invalidate_backup_reset(
    tx: &mut Transaction<'_, Postgres>,
    account: AccountId,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE account_password_resets
         SET used_at=coalesce(used_at,clock_timestamp()),updated_at=clock_timestamp(),
             key_reissue_grant_hash=NULL,key_reissue_key_hash=NULL,key_reissue_expires_at=NULL
         WHERE account_id=$1 AND backup_verified_at IS NOT NULL
           AND (used_at IS NULL OR key_reissue_grant_hash IS NOT NULL)",
    )
    .bind(account)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn restore_backup(
    tx: &mut Transaction<'_, Postgres>,
    account: AccountId,
    previous: Option<(&str, OffsetDateTime)>,
) -> Result<Option<bool>, sqlx::Error> {
    let Some((email, verified_at)) = previous else {
        return Ok(Some(false));
    };
    let primary: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
        .bind(account)
        .fetch_one(&mut **tx)
        .await?;
    if normalize_email(&primary) == normalize_email(email) {
        return Ok(Some(false));
    }
    // Restoration is the only path that discovers the address under the
    // account lock. Never wait behind an address-first writer in this order.
    if !crate::accounts::try_claim_lock(tx, email).await? {
        return Ok(None);
    }
    let available = available(tx, account, email).await?;
    if available {
        sqlx::query(
            "INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,$2,$3)",
        )
        .bind(account)
        .bind(email)
        .bind(verified_at)
        .execute(&mut **tx)
        .await?;
    }
    Ok(Some(available))
}

async fn recovery_proof_still_bound(
    tx: &mut Transaction<'_, Postgres>,
    change: &Change,
) -> Result<bool, sqlx::Error> {
    let Some(used_at) = change.recovery_key_used_at else {
        return Ok(true);
    };
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM account_recovery_keys WHERE account_id=$1 AND used_at=$2
                       AND confirmed_at IS NOT NULL AND revoked_at IS NULL)",
    )
    .bind(change.account_id)
    .bind(used_at)
    .fetch_one(&mut **tx)
    .await
}

async fn audit(
    tx: &mut Transaction<'_, Postgres>,
    account: AccountId,
    action: &str,
    subject: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
         VALUES($1,$2,$3,'{}','{}',$4)",
    )
    .bind(account)
    .bind(action)
    .bind(subject.to_string())
    .bind(Uuid::now_v7())
    .execute(&mut **tx)
    .await?;
    Ok(())
}
async fn rotate_application(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE account_email_changes SET next_attempt_at=clock_timestamp()
                  WHERE id=$1 AND applied_at IS NULL AND cancelled_at IS NULL AND reverted_at IS NULL")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
/// Called under the account row lock before creating or applying a primary
/// change. Keep the first revert link usable for its entire lifetime.
async fn has_live_primary_revert(
    tx: &mut Transaction<'_, Postgres>,
    account: AccountId,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT FROM account_email_changes WHERE account_id=$1 AND kind='primary'
              AND applied_at IS NOT NULL AND cancelled_at IS NULL AND reverted_at IS NULL
              AND revert_until>clock_timestamp()
        )",
    )
    .bind(account)
    .fetch_one(&mut **tx)
    .await
}

async fn available(
    tx: &mut Transaction<'_, Postgres>,
    account: Uuid,
    email: &str,
) -> Result<bool, sqlx::Error> {
    crate::accounts::address_available(tx, Some(account), email).await
}
async fn mark_applied(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE account_email_changes c SET applied_at=a.email_verified_at,
            updated_at=clock_timestamp()
           FROM accounts a WHERE c.id=$1 AND a.id=c.account_id",
    )
    .bind(id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
/// Trace installations made before the live-revert guard. The account lock
/// serializes this read with applications and reverts. The final installation
/// stamp, the intervening addresses and the original 72-hour hold all have to
/// match. An unrelated re-verification or address reuse cannot revive a link.
async fn primary_revert_chain(
    tx: &mut Transaction<'_, Postgres>,
    change: &Change,
    current: &str,
    verified_at: OffsetDateTime,
    installed_by_change: bool,
) -> Result<Option<Vec<Uuid>>, sqlx::Error> {
    let Some(applied_at) = change.applied_at else {
        return Ok(None);
    };
    if applied_at == verified_at && change.new_email == current {
        return Ok(Some(Vec::new()));
    }
    let history: Vec<Change> = sqlx::query_as(
        "SELECT * FROM account_email_changes WHERE account_id=$1 AND kind='primary'
           AND applied_at>$2 AND applied_at<=$3 ORDER BY applied_at,id",
    )
    .bind(change.account_id)
    .bind(applied_at)
    .bind(verified_at)
    .fetch_all(&mut **tx)
    .await?;
    let mut events: Vec<_> = history
        .iter()
        .flat_map(|entry| {
            // A legacy revert transaction may have begun while the
            // installation still held the account lock.
            let revert = entry
                .reverted_at
                .zip(entry.applied_at)
                .map(|(reverted, applied)| reverted.max(applied));
            [(entry.applied_at, false, entry), (revert, true, entry)]
        })
        .filter_map(|(stamp, revert, entry)| stamp.map(|stamp| (stamp, revert, entry)))
        .collect();
    events.sort_unstable_by_key(|(stamp, revert, entry)| (*stamp, *revert, entry.id));
    let mut installed = (&change.new_email, applied_at);
    let mut path = vec![change.id];
    let mut last_was_revert = false;
    for (stamp, revert, entry) in events {
        if stamp < installed.1 || stamp > verified_at {
            return Ok(None);
        }
        if revert {
            let Some(index) = path.iter().position(|id| *id == entry.id) else {
                return Ok(None);
            };
            path.truncate(index);
            installed = (&entry.old_email, stamp);
        } else {
            if &entry.old_email != installed.0
                || entry.created_at < installed.1 + std::time::Duration::from_secs(72 * 3600)
            {
                return Ok(None);
            }
            path.push(entry.id);
            installed = (&entry.new_email, stamp);
        }
        last_was_revert = revert;
    }
    // Older workers recorded the transaction start for reverts. A matching
    // hold proves the current stamp is from a primary replacement.
    let legacy_revert = last_was_revert && installed_by_change && installed.1 < verified_at;
    Ok((!history.is_empty()
        && installed.0 == current
        && (installed.1 == verified_at || legacy_revert))
        .then(|| history.into_iter().map(|entry| entry.id).collect()))
}

async fn mark_reverted(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE account_email_changes SET reverted_at=now(),updated_at=now() WHERE id=$1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
/// Consumer seam for wallet and bazaar: call inside their transaction before trade.
/// The shared account lock serializes the check with an email change. Missing state denies.
pub async fn trade_allowed(db: &mut PgConnection, account: AccountId) -> Result<bool, sqlx::Error> {
    oteryn_wallet::value_eligible_in(db, account).await
}
#[cfg(test)]
#[path = "email_change_tests.rs"]
mod tests;

impl std::fmt::Debug for Service {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EmailChangeService { redacted }")
    }
}
impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EmailChangeRequest { redacted }")
    }
}
impl std::fmt::Debug for RecoveryRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EmailRecoveryRequest { redacted }")
    }
}
/// Wallet adapter for D14. The wallet's independent account and feature guards
/// still apply; database errors and absent identity rows deny transfer.
#[derive(Debug)]
pub struct TransferRestrictions;
impl oteryn_wallet::TransferBlockCheck for TransferRestrictions {
    async fn permission(
        &self,
        db: &mut PgConnection,
        account: Uuid,
    ) -> oteryn_wallet::TransferPermission {
        match trade_allowed(db, account).await {
            Ok(true) => oteryn_wallet::TransferPermission::Allowed,
            Ok(false) => oteryn_wallet::TransferPermission::Blocked,
            Err(_) => oteryn_wallet::TransferPermission::Unknown,
        }
    }
}

/// Only a confirmed, current backup earns security-assessment credit.
pub async fn confirmed_backup(pool: &PgPool, id: AccountId) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM account_backup_emails WHERE account_id=$1 AND verified_at<=clock_timestamp())").bind(id).fetch_one(pool).await
}
