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
#[path = "email_change_readiness.rs"]
pub mod readiness;
pub use mail::{Worker, text};

#[path = "email_change_settings.rs"]
mod settings;
pub use settings::{Backup, ManageAction, ManageRequest, Pending, Settings};

type FutureResult<'a, T> = Pin<Box<dyn Future<Output = Result<T, sqlx::Error>> + Send + 'a>>;
#[derive(Clone, Copy, Debug)]
pub enum VerifiedProof {
    Current,
    /// An expired signed-out proposal may be renewed until the deadline. A
    /// target-bound proof renews with a fingerprint older binaries refuse.
    RetryUntil(OffsetDateTime, bool),
}

/// Verify account-bound MFA, consume a recovery key, or renew its expired signed-out proposal.
/// A true result must be based on authoritative, replay-protected evidence.
/// Revocation must cover OAuth families and device sessions, or return false.
pub trait Security: Send + Sync {
    /// Prepare the proof without holding writer locks. The transaction must
    /// still verify that the exact proof belongs to the current account state.
    fn prepare_recovery<'a>(
        &'a self,
        pool: &'a PgPool,
        account: Option<AccountId>,
        raw: &'a str,
        retry_allowed: bool,
    ) -> FutureResult<'a, Option<String>>;
    fn proof<'a>(
        &'a self,
        db: &'a mut PgConnection,
        account: AccountId,
        recovery: bool,
        proof: &'a str,
        retry_allowed: bool,
    ) -> FutureResult<'a, Option<VerifiedProof>>;
    fn revoke<'a>(&'a self, db: &'a mut PgConnection, account: AccountId)
    -> FutureResult<'a, bool>;
}
#[derive(Debug)]
pub struct DenySecurity;
impl Security for DenySecurity {
    fn prepare_recovery<'a>(
        &'a self,
        _: &'a PgPool,
        _: Option<AccountId>,
        _: &'a str,
        _: bool,
    ) -> FutureResult<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }

    fn proof<'a>(
        &'a self,
        _: &'a mut PgConnection,
        _: AccountId,
        _: bool,
        _: &'a str,
        _: bool,
    ) -> FutureResult<'a, Option<VerifiedProof>> {
        Box::pin(async { Ok(None) })
    }
    fn revoke<'a>(&'a self, _: &'a mut PgConnection, _: AccountId) -> FutureResult<'a, bool> {
        Box::pin(async { Ok(false) })
    }
}
/// Transactional proof consumption and shared authorization revocation.
#[derive(Debug)]
pub struct TransactionalSecurity(pub crate::mfa::Mfa);
impl Security for TransactionalSecurity {
    fn prepare_recovery<'a>(
        &'a self,
        pool: &'a PgPool,
        account: Option<AccountId>,
        raw: &'a str,
        retry_allowed: bool,
    ) -> FutureResult<'a, Option<String>> {
        Box::pin(async move {
            let stored = recovery_proof(pool, account, retry_allowed)
                .await?
                .map(|(hash, _, _)| hash);
            let valid = verify_recovery_key(stored.clone(), raw).await?;
            Ok(stored.filter(|_| valid))
        })
    }

    fn proof<'a>(
        &'a self,
        db: &'a mut PgConnection,
        account: AccountId,
        recovery: bool,
        proof: &'a str,
        retry_allowed: bool,
    ) -> FutureResult<'a, Option<VerifiedProof>> {
        Box::pin(async move {
            if !recovery {
                return Ok(self
                    .0
                    .verify_totp_in_connection(db, account, proof)
                    .await?
                    .then_some(VerifiedProof::Current));
            }
            let consumed = sqlx::query(
                "UPDATE account_recovery_keys SET used_at=now(),updated_at=now()
                 WHERE account_id=$1 AND key_hash=$2 AND confirmed_at IS NOT NULL
                   AND used_at IS NULL AND revoked_at IS NULL",
            )
            .bind(account)
            .bind(proof)
            .execute(&mut *db)
            .await?
            .rows_affected()
                == 1;
            if consumed {
                sqlx::query(
                    "INSERT INTO account_recovery_key_events(account_id,kind) VALUES($1,'used')",
                )
                .bind(account)
                .execute(db)
                .await?;
                return Ok(Some(VerifiedProof::Current));
            }
            if retry_allowed
                && let Some((hash, Some(deadline), target_bound)) =
                    recovery_proof(db, Some(account), true).await?
                && hash == proof
            {
                return Ok(Some(VerifiedProof::RetryUntil(
                    deadline,
                    target_bound.unwrap_or(false),
                )));
            }
            Ok(None)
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
async fn recovery_proof<'e>(
    db: impl sqlx::PgExecutor<'e>,
    account: Option<AccountId>,
    retry_allowed: bool,
) -> Result<Option<(String, Option<OffsetDateTime>, Option<bool>)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT k.key_hash, retry.retry_until, retry.target_bound
         FROM account_recovery_keys k JOIN accounts a ON a.id=k.account_id
         LEFT JOIN LATERAL (
             SELECT c.retry_until,
                    c.retry_key_fingerprint<>sha256(convert_to(k.key_hash,'UTF8')) AS target_bound
             FROM account_email_changes c
             WHERE $2 AND k.used_at IS NOT NULL AND c.account_id=k.account_id
               AND c.old_email=a.email AND c.applied_at IS NULL
               AND c.cancelled_at IS NULL AND c.reverted_at IS NULL AND c.confirmed_at IS NULL
               AND c.retry_until>clock_timestamp() AND c.recovery_retry_until>clock_timestamp()
               AND c.revert_until>clock_timestamp() AND c.recovery_retries<3
               AND (c.expires_at<=clock_timestamp() OR EXISTS (
                   SELECT FROM account_email_change_mail m WHERE m.change_id=c.id
                     AND m.recipient=c.new_email AND m.delivered_at IS NULL
                     AND m.recovery_attempt=c.recovery_retries
                     AND (m.delivery_attempts>=3 OR m.next_attempt_at='infinity')
               ))
               AND c.recovery_key_used_at=k.used_at
               AND c.retry_generation=a.native_security_generation
               AND c.retry_key_fingerprint IN (sha256(convert_to(k.key_hash,'UTF8')),
                   identity_email_recovery_target_fingerprint(k.key_hash,c.new_email))
         ) retry ON true
         WHERE k.account_id=$1 AND k.confirmed_at IS NOT NULL AND k.revoked_at IS NULL
           AND (k.used_at IS NULL OR retry.retry_until IS NOT NULL)",
    )
    .bind(account)
    .bind(retry_allowed)
    .fetch_optional(db)
    .await
}

static RECOVERY_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

async fn verify_recovery_key(stored: Option<String>, proof: &str) -> Result<bool, sqlx::Error> {
    // Match the Argon2 work for accounts without a usable key, with bounded concurrency.
    let permit = RECOVERY_SLOTS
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
pub async fn cancel_pending(
    conn: &mut PgConnection,
    account: AccountId,
) -> Result<(), sqlx::Error> {
    cancel_pending_except(conn, account, None).await
}

async fn cancel_pending_except(
    conn: &mut PgConnection,
    account: AccountId,
    retry: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE account_email_changes SET cancelled_at=now(),updated_at=now()
         WHERE account_id=$1 AND ($2::uuid IS NULL OR id<>$2)
           AND applied_at IS NULL AND cancelled_at IS NULL AND reverted_at IS NULL",
    )
    .bind(account)
    .bind(retry)
    .execute(conn)
    .await?;
    Ok(())
}
/// Closure and email mutations check their shared fence under the account row lock.
pub async fn has_pending(conn: &mut PgConnection, account: AccountId) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM account_email_changes WHERE account_id=$1
            AND (NOT initiated_by_staff OR owner_approved_at IS NOT NULL)
            AND applied_at IS NULL AND cancelled_at IS NULL AND reverted_at IS NULL
            AND expires_at>clock_timestamp())",
    )
    .bind(account)
    .fetch_one(conn)
    .await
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
    immediate: bool,
    confirmed_at: Option<OffsetDateTime>,
    initiated_by_staff: bool,
    owner_approved_at: Option<OffsetDateTime>,
    applied_at: Option<OffsetDateTime>,
    cancelled_at: Option<OffsetDateTime>,
    reverted_at: Option<OffsetDateTime>,
    apply_after: OffsetDateTime,
    expires_at: OffsetDateTime,
    revert_until: OffsetDateTime,
    previous_backup_email: Option<String>,
    previous_backup_verified_at: Option<OffsetDateTime>,
    recovery_key_used_at: Option<OffsetDateTime>,
}
pub(crate) fn valid_origin(origin: &str) -> bool {
    let Some(authority) = origin.strip_prefix("https://") else {
        return false;
    };
    origin.len() <= 2048
        && !authority.contains(['@', '/', '?', '#', '<', '>', '"', '\'', ' ', '\r', '\n'])
        && authority.parse::<axum::http::uri::Authority>().is_ok()
        && url::Url::parse(origin).is_ok()
}

fn delivery_dispositions_enabled() -> bool {
    std::env::var("PORTAL_ADMIN_DELIVERY_DISPOSITIONS_ENABLED").as_deref() == Ok("true")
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
        let (account, current_email) = match &requester {
            Requester::SignedIn(actor) => (Some(actor.account), None),
            Requester::Recovery(email) => (None, Some(email.as_str())),
        };
        let preview: Option<(Uuid, String)> = sqlx::query_as(
            "SELECT id,password_hash FROM accounts
             WHERE (id=$1 OR lower(email)=$2) AND status='active' AND email_verified_at IS NOT NULL
               AND email_change_blocked_until<=clock_timestamp()",
        )
        .bind(account)
        .bind(current_email)
        .fetch_optional(&self.pool)
        .await?;
        let signed_in = matches!(&requester, Requester::SignedIn(_));
        let prepared = if input.recovery {
            self.security
                .prepare_recovery(
                    &self.pool,
                    preview.as_ref().map(|(id, _)| *id),
                    &input.proof,
                    true,
                )
                .await?
        } else {
            None
        };
        let Some((expected_account, expected_hash)) = preview else {
            return Ok(Outcome::Refused);
        };
        let proof = if input.recovery {
            let Some(prepared) = prepared.as_deref() else {
                return Ok(Outcome::Refused);
            };
            prepared
        } else {
            input.proof.as_str()
        };
        if signed_in {
            let password = input.current_password;
            let hash = expected_hash.clone();
            if !password_matches(password, hash).await? {
                return Ok(Outcome::Refused);
            }
        }
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        if input.recovery && delivery_dispositions_enabled() {
            oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        }
        // The address claim precedes the account row, as on registration.
        crate::accounts::claim_lock(&mut tx, &new).await?;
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
            return Ok(Outcome::Refused);
        };
        if account != expected_account || (signed_in && hash != expected_hash) {
            return Ok(Outcome::Refused);
        }
        let close_issued: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM account_terminations t
                JOIN plat3_closure_work w ON w.termination_id=t.id
                WHERE t.account_id=$1 AND t.cancelled_at IS NULL AND t.finalized_at IS NULL
                  AND w.close_operation_id IS NOT NULL)",
        )
        .bind(account)
        .fetch_one(&mut *tx)
        .await?;
        let kind = if input.backup { "backup" } else { "primary" };
        if close_issued {
            return Ok(Outcome::Refused);
        }
        if let Requester::SignedIn(actor) = &requester
            && !actor.live(&mut tx).await?
        {
            return Ok(Outcome::Refused);
        }
        let Some(verified_proof) = self
            .security
            .proof(&mut tx, account, input.recovery, proof, true)
            .await?
        else {
            return Ok(Outcome::Refused);
        };
        // A key-only proof renews its proposal in place. A target-bound proof,
        // left by the legacy backfill, replaces the proposal with a new one that
        // keeps the target fingerprint, the retry deadline and the retry count.
        let (retry, replaced) =
            if let VerifiedProof::RetryUntil(deadline, target_bound) = verified_proof {
                let proposal: Option<(Uuid, i32)> = sqlx::query_as(
                    "SELECT c.id,c.recovery_retries FROM account_email_changes c
                   JOIN account_recovery_keys k ON k.account_id=c.account_id
                   WHERE c.account_id=$1 AND c.kind=$2 AND c.old_email=$3 AND c.new_email=$4
                     AND c.recovery_key_used_at=k.used_at AND k.key_hash=$5
                     AND c.retry_until=$6 AND c.retry_until>clock_timestamp()
                     AND c.recovery_retry_until>clock_timestamp()
                     AND c.confirmed_at IS NULL AND c.applied_at IS NULL
                     AND c.cancelled_at IS NULL AND c.reverted_at IS NULL
                     AND c.recovery_retries<3 FOR UPDATE OF c",
                )
                .bind(account)
                .bind(kind)
                .bind(&old)
                .bind(&new)
                .bind(proof)
                .bind(deadline)
                .fetch_optional(&mut *tx)
                .await?;
                let Some((proposal, retries)) = proposal else {
                    return Ok(Outcome::Refused);
                };
                if target_bound {
                    (None, Some((deadline, retries + 1)))
                } else {
                    (Some(proposal), None)
                }
            } else {
                (None, None)
            };
        if new == old || !available(&mut tx, account, &new).await? {
            return Ok(Outcome::Refused);
        }
        if !input.backup && has_live_primary_revert(&mut tx, account).await? {
            return Ok(Outcome::Refused);
        }
        // Carry staff provenance only when the authenticated owner explicitly
        // requests the same address with their password and independent proof.
        let assisted: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM account_email_changes
                WHERE account_id=$1 AND kind='primary' AND old_email=$2 AND new_email=$3
                  AND initiated_by_staff AND applied_at IS NULL AND cancelled_at IS NULL
                  AND reverted_at IS NULL AND expires_at>clock_timestamp())",
        )
        .bind(account)
        .bind(&old)
        .bind(&new)
        .fetch_one(&mut *tx)
        .await?;
        let assisted = assisted && !input.backup && matches!(requester, Requester::SignedIn(_));
        let immediate = !assisted && (input.recovery || input.backup);
        if input.recovery {
            if signed_in {
                if !self.security.revoke(&mut tx, account).await? {
                    return Ok(Outcome::Refused);
                }
            } else {
                if !self.revoke_sessions(&mut tx, account).await? {
                    return Ok(Outcome::Refused);
                }
                advance_generation(&mut tx, account).await?;
            }
            cancel_pending_except(&mut tx, account, retry).await?;
        } else {
            sqlx::query("UPDATE account_email_changes SET cancelled_at=now(),updated_at=now() WHERE account_id=$1 AND kind=$2 AND applied_at IS NULL AND cancelled_at IS NULL AND reverted_at IS NULL").bind(account).bind(kind).execute(&mut *tx).await?;
        }
        let confirmation = random_token()?;
        let (id, revert) = if let Some(id) = retry {
            let renewed = sqlx::query(
                "WITH stamp AS (SELECT clock_timestamp() AS renewed)
                 UPDATE account_email_changes SET confirmation_hash=$2,
                     apply_after=stamp.renewed,expires_at=least(retry_until,recovery_retry_until,revert_until,stamp.renewed+interval '8 days'),
                     retry_generation=a.native_security_generation + $3::bigint,
                     updated_at=stamp.renewed,recovery_retries=recovery_retries+1
                 FROM stamp,accounts a WHERE account_email_changes.id=$1
                   AND a.id=account_email_changes.account_id
                   AND least(retry_until,recovery_retry_until,revert_until)>stamp.renewed",
            )
            .bind(id)
            .bind(token_hash(&confirmation))
            .bind(i64::from(signed_in))
            .execute(&mut *tx)
            .await?;
            if renewed.rows_affected() != 1 {
                return Ok(Outcome::Refused);
            }
            sqlx::query(
                "UPDATE account_email_change_mail SET body='',next_attempt_at='infinity',
                     updated_at=clock_timestamp()
                 WHERE change_id=$1 AND recipient=$2 AND delivered_at IS NULL",
            )
            .bind(id)
            .bind(&new)
            .execute(&mut *tx)
            .await?;
            audit(&mut tx, account, "identity.email_recovery_retried", id).await?;
            (id, None)
        } else {
            let key_used_at: Option<OffsetDateTime> = if input.recovery {
                sqlx::query_scalar("SELECT used_at FROM account_recovery_keys WHERE account_id=$1")
                    .bind(account)
                    .fetch_optional(&mut *tx)
                    .await?
                    .flatten()
            } else {
                None
            };
            let revert = random_token()?;
            let id = Uuid::now_v7();
            // Use the timestamp after taking the account lock, so rollback compares
            // primary requests and backup confirmations in their serialized order.
            sqlx::query(
            "INSERT INTO account_email_changes
                (id,account_id,kind,old_email,new_email,confirmation_hash,revert_hash,immediate,
                 apply_after,expires_at,revert_until,created_at,updated_at,
                 retry_key_fingerprint,retry_generation,retry_until,recovery_key_used_at,recovery_retry_until,
                 initiated_by_staff,owner_approved_at,recovery_retries)
             SELECT $1,$2,$3,$4,$5,$6,$7,$8,
                    requested_at+CASE WHEN $8 THEN interval '0' ELSE interval '7 days' END,
                    least(requested_at+interval '8 days',$15),requested_at+interval '30 days',
                    requested_at,requested_at,
                    CASE WHEN $14 THEN identity_email_recovery_target_fingerprint($10,$5)
                         WHEN $9 THEN sha256(convert_to($10,'UTF8')) END,
                    CASE WHEN $9 THEN a.native_security_generation + $11::bigint END,
                    CASE WHEN $9 THEN coalesce($15,requested_at+interval '30 days') END,$12,
                    CASE WHEN $12::timestamptz IS NOT NULL THEN coalesce($15,requested_at+interval '30 days') END,
                    $13,CASE WHEN $13 THEN requested_at END,$16
             FROM accounts a CROSS JOIN (SELECT clock_timestamp() AS requested_at) stamp
             WHERE a.id=$2",
        )
        .bind(id)
        .bind(account)
        .bind(kind)
        .bind(&old)
        .bind(&new)
        .bind(token_hash(&confirmation))
        .bind(token_hash(&revert))
        .bind(immediate)
        .bind(key_used_at.is_some() && immediate)
        .bind((key_used_at.is_some() && immediate).then_some(proof))
        .bind(i64::from(signed_in))
        .bind(key_used_at)
        .bind(assisted)
        .bind(replaced.is_some())
        .bind(replaced.map(|(deadline, _)| deadline))
        .bind(replaced.map_or(0, |(_, retries)| retries))
        .execute(&mut *tx)
        .await?;
            (id, Some(revert))
        };
        mail::enqueue(
            &mut tx,
            id,
            &new,
            &locale,
            if input.backup {
                "confirm-backup"
            } else {
                "confirm-primary"
            },
            &format!("{}/email-change/confirm/{confirmation}", self.origin),
        )
        .await?;
        if let Some(revert) = revert {
            mail::enqueue(
                &mut tx,
                id,
                &old,
                &locale,
                "revert",
                &format!("{}/email-change/revert/{revert}", self.origin),
            )
            .await?;
        }
        if let Requester::SignedIn(actor) = &requester {
            if input.recovery {
                crate::mutation_actor::lock_browser_sessions(&mut tx, account).await?;
                let Some(deadline) = actor.before_rotation(&mut tx).await? else {
                    tx.rollback().await?;
                    return Ok(Outcome::Refused);
                };
                advance_generation(&mut tx, account).await?;
                delete_browser_sessions(&mut tx, account).await?;
                if !deadline.still_live(&mut tx).await? {
                    tx.rollback().await?;
                    return Ok(Outcome::Refused);
                }
            } else if !actor.live_before_commit(&mut tx).await? {
                tx.rollback().await?;
                return Ok(Outcome::Refused);
            }
        }
        tx.commit().await?;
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
        let id: Option<(Uuid, String, bool, Uuid)> = sqlx::query_as("SELECT account_id,CASE WHEN $2 THEN old_email ELSE new_email END,kind='primary',id FROM account_email_changes WHERE (NOT $2 AND confirmation_hash=$1) OR ($2 AND revert_hash=$1)").bind(token_hash(token)).bind(revert).fetch_optional(&mut *tx).await?;
        let Some((account, address, primary, change)) = id else {
            return Ok(Outcome::Refused);
        };
        if primary && delivery_dispositions_enabled() {
            oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        }
        // Claim the immutable target address before locking the account row. A
        // primary revert can also restore an earlier backup, so claim both in a
        // stable order. The backup is read again under the account lock.
        let mut claims = vec![normalize_email(&address)];
        if revert
            && primary
            && let Some((email, verified_at)) = backup_since(&mut tx, change).await?
            && let Some((backup, _)) = backup_before(&mut tx, change, &email, verified_at).await?
        {
            claims.push(normalize_email(&backup));
        }
        claims.sort_unstable();
        for claim in &claims {
            crate::accounts::claim_lock(&mut tx, claim).await?;
        }
        // Every path locks account first, then the change, including the worker.
        // Keep the old-address safety link usable during staff suspension.
        let eligible: Option<(String, OffsetDateTime, bool)> = sqlx::query_as(
            "SELECT email,email_verified_at,
                    email_change_blocked_until=email_verified_at+interval '72 hours'
             FROM accounts WHERE id=$1 AND email_verified_at IS NOT NULL
               AND (status='active' OR ($2 AND status='suspended')) FOR UPDATE",
        )
        .bind(account)
        .bind(revert)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((current, verified_at, installed_by_change)) = eligible else {
            return Ok(Outcome::Refused);
        };
        let change: Option<Change> = sqlx::query_as(
            "SELECT * FROM account_email_changes
             WHERE (NOT $2 AND confirmation_hash=$1) OR ($2 AND revert_hash=$1) FOR UPDATE",
        )
        .bind(token_hash(token))
        .bind(revert)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(change) = change else {
            // A retry can replace the confirmation hash while this request waits.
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
                // The predecessor is discovered under the account lock. An
                // address-first writer may already hold its claim.
                if let Some(email) = change.previous_backup_email.as_deref()
                    && !crate::accounts::try_claim_lock(&mut tx, email).await?
                {
                    return Ok(Outcome::Refused);
                }
                let restored = restore_backup(
                    &mut tx,
                    account,
                    change.previous_backup_email.as_deref(),
                    change.previous_backup_verified_at,
                )
                .await?;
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
            if (change.initiated_by_staff && change.owner_approved_at.is_none())
                || change.confirmed_at.is_some()
                || change.applied_at.is_some()
                || change.expires_at <= now
                || current != change.old_email
            {
                return Ok(Outcome::Refused);
            }
            if let Some(used_at) = change.recovery_key_used_at {
                let bound: bool = sqlx::query_scalar(
                    "SELECT EXISTS(
                    SELECT 1 FROM account_recovery_keys WHERE account_id=$1 AND used_at=$2
                      AND confirmed_at IS NOT NULL AND revoked_at IS NULL)",
                )
                .bind(account)
                .bind(used_at)
                .fetch_one(&mut *tx)
                .await?;
                if !bound {
                    return Ok(Outcome::Refused);
                }
            }
            sqlx::query(
                r#"UPDATE account_email_changes c SET confirmed_at=now(),updated_at=now(),
                   expires_at=COALESCE((
                     SELECT LEAST(GREATEST(c.expires_at,m.delivered_at+interval '8 days'),c.revert_until)
                     FROM account_email_change_mail m
                     WHERE m.change_id=c.id AND m.recipient=c.old_email AND m.delivered_at IS NOT NULL
                       AND c.expires_at>m.delivered_at AND c.kind='primary' AND NOT c.immediate
                       AND NOT to_jsonb(c) @> '{"initiated_by_staff":true,"owner_approved_at":null}'
                     ORDER BY m.delivered_at DESC LIMIT 1),c.expires_at)
                   WHERE c.id=$1"#,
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
                            (previous_backup_email,previous_backup_verified_at)=(
                                SELECT email,verified_at FROM account_backup_emails WHERE account_id=$2)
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
            } else if change.immediate && change.apply_after <= now {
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
        let mut previous_backup: Option<(String, OffsetDateTime)> = None;
        if revert {
            // The swap itself and mark_applied share the installation timestamp.
            if let Some((email, verified_at)) = backup_since(tx, c.id).await? {
                sqlx::query(
                    "DELETE FROM account_backup_emails
                     WHERE account_id=$1 AND email=$2 AND verified_at=$3",
                )
                .bind(c.account_id)
                .bind(&email)
                .bind(verified_at)
                .execute(&mut **tx)
                .await?;
                previous_backup = backup_before(tx, c.id, &email, verified_at).await?;
            }
        }
        if !revert {
            sqlx::query(
                "UPDATE account_email_changes c
                 SET previous_backup_email=b.email,previous_backup_verified_at=b.verified_at
                 FROM account_backup_emails b
                 WHERE c.id=$1 AND b.account_id=c.account_id AND b.email=c.new_email",
            )
            .bind(c.id)
            .execute(&mut **tx)
            .await?;
        }
        // The caller claimed this backup before the account row. Address-first
        // writers wait for that row and for the security revocation counter, so
        // never wait here if the backup changed in between.
        if let Some((backup, _)) = &previous_backup
            && !crate::accounts::try_claim_lock(tx, backup).await?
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
        if let Some((backup, verified_at)) = previous_backup {
            invalidate_backup_reset(tx, c.account_id).await?;
            restore_backup(tx, c.account_id, Some(&backup), Some(verified_at)).await?;
        }
        // Swapping with a verified backup preserves the previous primary as backup.
        let swapped = sqlx::query("UPDATE account_backup_emails b SET email=$3,verified_at=a.email_verified_at,updated_at=a.email_verified_at FROM accounts a WHERE b.account_id=$1 AND b.email=$2 AND a.id=b.account_id").bind(c.account_id).bind(email).bind(if revert { &c.new_email } else { &c.old_email }).execute(&mut **tx).await?;
        if swapped.rows_affected() != 0 {
            invalidate_backup_reset(tx, c.account_id).await?;
        }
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
        delete_browser_sessions(tx, account).await?;
        Ok(true)
    }

    /// A delayed change needs a full cancellation window after SMTP accepts the old-address notice.
    pub async fn apply_due(&self) -> Result<usize, sqlx::Error> {
        if !self.ready() {
            return Ok(0);
        }
        let ids: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
            "SELECT c.id,c.account_id,c.new_email
             FROM account_email_changes c JOIN accounts a ON a.id=c.account_id
             WHERE a.status='active' AND a.email_verified_at IS NOT NULL
               AND a.email_change_blocked_until<=clock_timestamp() AND a.email=c.old_email
               AND c.kind='primary' AND c.confirmed_at IS NOT NULL
               AND (NOT c.initiated_by_staff OR c.owner_approved_at IS NOT NULL)
               AND c.applied_at IS NULL AND c.cancelled_at IS NULL AND c.reverted_at IS NULL
               AND c.apply_after<=clock_timestamp() AND c.expires_at>clock_timestamp()
               AND (c.immediate OR (c.revert_until>clock_timestamp() AND EXISTS (
                    SELECT FROM account_email_change_mail m
                    WHERE m.change_id=c.id AND m.recipient=c.old_email
                      AND m.delivered_at<=clock_timestamp()-interval '168 hours'
               )))
             ORDER BY c.next_attempt_at,c.apply_after,c.id LIMIT 100 FOR UPDATE OF a,c SKIP LOCKED",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut count = 0;
        for (id, account, address) in ids {
            let mut tx = crate::account_sweep::begin(&self.pool).await?;
            let rotated = sqlx::query(
                "WITH candidate AS (
                SELECT id FROM account_email_changes WHERE id=$1 AND applied_at IS NULL
                  AND cancelled_at IS NULL AND reverted_at IS NULL FOR UPDATE SKIP LOCKED)
                UPDATE account_email_changes SET next_attempt_at=clock_timestamp()
                WHERE id=(SELECT id FROM candidate)",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            tx.commit().await?;
            if rotated == 0 {
                continue;
            }
            match self.apply_one(id, account, &address).await {
                Ok(applied) => count += usize::from(applied),
                Err(error) if crate::account_sweep::contested(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(count)
    }

    async fn apply_one(&self, id: Uuid, account: Uuid, address: &str) -> Result<bool, sqlx::Error> {
        let mut tx = crate::account_sweep::begin(&self.pool).await?;
        if delivery_dispositions_enabled() {
            oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        }
        // Address claim before the account row, as in request and confirmation.
        crate::accounts::claim_lock(&mut tx, address).await?;
        let current: Option<String> = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1 AND status='active' AND email_verified_at IS NOT NULL AND email_change_blocked_until<=clock_timestamp() FOR UPDATE").bind(account).fetch_optional(&mut *tx).await?;
        let c: Option<Change> =
            sqlx::query_as("SELECT * FROM account_email_changes WHERE id=$1 FOR UPDATE")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(c) = c else { return Ok(false) };
        let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut *tx)
            .await?;
        if current.as_deref() != Some(&c.old_email)
            || c.confirmed_at.is_none()
            || (c.initiated_by_staff && c.owner_approved_at.is_none())
            || c.applied_at.is_some()
            || c.cancelled_at.is_some()
            || c.reverted_at.is_some()
            || c.apply_after > now
            || c.expires_at <= now
        {
            return Ok(false);
        }
        if !c.immediate {
            // A delayed change needs a full cancellation window after SMTP accepts
            // the old-address notice. Owner approval creates a new change ID, so a
            // staff proposal's notice and the new-address confirmation cannot qualify.
            let notice_ready: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT FROM account_email_change_mail
                    WHERE change_id=$1 AND recipient=$2
                      AND delivered_at<=$3::timestamptz-interval '168 hours'
                )",
            )
            .bind(id)
            .bind(&c.old_email)
            .bind(now)
            .fetch_one(&mut *tx)
            .await?;
            if !notice_ready || c.revert_until <= now {
                return Ok(false);
            }
        }
        let applied = self.replace(&mut tx, &c, false).await?;
        if applied {
            mark_applied(&mut tx, id).await?;
        }
        tx.commit().await?;
        Ok(applied)
    }
}
async fn advance_generation(
    conn: &mut PgConnection,
    account: AccountId,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE accounts SET native_security_generation=native_security_generation+1,updated_at=now() WHERE id=$1")
        .bind(account)
        .execute(conn)
        .await?;
    Ok(())
}

async fn delete_browser_sessions(
    conn: &mut PgConnection,
    account: AccountId,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
        .bind(account)
        .execute(conn)
        .await?;
    Ok(())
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

async fn invalidate_backup_reset(
    tx: &mut Transaction<'_, Postgres>,
    account: AccountId,
) -> Result<(), sqlx::Error> {
    crate::reset::clear_key_reissue(tx, account).await?;
    sqlx::query(
        "UPDATE account_password_resets SET used_at=clock_timestamp(),updated_at=clock_timestamp()
         WHERE account_id=$1 AND backup_verified_at IS NOT NULL AND used_at IS NULL",
    )
    .bind(account)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The current backup, if it was installed after an applied primary change was
/// requested and is not that change's own swap. A revert replaces only this one.
async fn backup_since(
    tx: &mut Transaction<'_, Postgres>,
    change: Uuid,
) -> Result<Option<(String, OffsetDateTime)>, sqlx::Error> {
    // Legacy requests used the transaction start timestamp for both the change
    // and its mail. The database generated those mail IDs after acquiring the
    // account lock. Their truncated timestamp is a lower bound, so it only
    // preserves demonstrably earlier backups.
    sqlx::query_as(
        "SELECT b.email,b.verified_at
         FROM account_email_changes c JOIN account_backup_emails b ON b.account_id=c.account_id
         WHERE c.id=$1 AND c.applied_at IS NOT NULL
           AND b.verified_at > GREATEST(c.created_at, (
                SELECT min(uuid_extract_timestamp(m.id))
                FROM account_email_change_mail m
                WHERE m.change_id=c.id AND m.created_at=c.created_at
           ))
           AND NOT (b.email=c.old_email AND b.verified_at=c.applied_at)",
    )
    .bind(change)
    .fetch_optional(&mut **tx)
    .await
}

/// Follow the verified installations from a backup back to the one in place when
/// a primary change was requested. Legacy gaps terminate the chain.
async fn backup_before(
    tx: &mut Transaction<'_, Postgres>,
    change: Uuid,
    email: &str,
    verified_at: OffsetDateTime,
) -> Result<Option<(String, OffsetDateTime)>, sqlx::Error> {
    sqlx::query_as(
        "WITH RECURSIVE target AS (
            SELECT account_id,created_at FROM account_email_changes WHERE id=$1
        ), history(email,verified_at) AS (
            SELECT $2::text,$3::timestamptz
            UNION ALL
            SELECT c.previous_backup_email,c.previous_backup_verified_at
            FROM history h CROSS JOIN target t JOIN account_email_changes c
              ON c.account_id=t.account_id AND c.applied_at=h.verified_at
             AND CASE WHEN c.kind='backup' THEN c.new_email ELSE c.old_email END=h.email
            WHERE h.verified_at>t.created_at AND c.previous_backup_verified_at<h.verified_at
        )
        SELECT h.email,h.verified_at FROM history h CROSS JOIN target t
        WHERE h.verified_at<=t.created_at
        ORDER BY h.verified_at DESC LIMIT 1",
    )
    .bind(change)
    .bind(email)
    .bind(verified_at)
    .fetch_optional(&mut **tx)
    .await
}

// The caller holds the predecessor address claim.
async fn restore_backup(
    tx: &mut Transaction<'_, Postgres>,
    account: AccountId,
    email: Option<&str>,
    verified_at: Option<OffsetDateTime>,
) -> Result<bool, sqlx::Error> {
    let (Some(email), Some(verified_at)) = (email, verified_at) else {
        return Ok(false);
    };
    if !available(tx, account, email).await? {
        return Ok(false);
    }
    let restored = sqlx::query(
        "INSERT INTO account_backup_emails(account_id,email,verified_at)
         SELECT id,$2,$3 FROM accounts WHERE id=$1 AND lower(email)<>lower($2)",
    )
    .bind(account)
    .bind(email)
    .bind(verified_at)
    .execute(&mut **tx)
    .await?;
    Ok(restored.rows_affected() == 1)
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
