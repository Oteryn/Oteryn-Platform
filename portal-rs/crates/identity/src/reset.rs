//! Single-use recovery credentials. The delivery queue contains authenticated ciphertext only.
use crate::{
    AccountId,
    accounts::{claim_lock, normalize_email},
    password,
    recovery_key::{self, Argon2Slot, Enabled, Error},
    verify::token_hash,
};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce, aead::Aead};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use subtle::ConstantTimeEq;

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Input {
    pub email: String,
    pub token: String,
    pub password: String,
    pub password_confirmation: String,
}
impl Input {
    pub fn valid(&self) -> bool {
        valid_email(&self.email)
            && valid_token(&self.token)
            && password::valid(&self.password)
            && self.password == self.password_confirmation
    }
}
pub fn valid_token(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit())
}
fn new_token() -> Result<String, sqlx::Error> {
    let mut random = [0; 32];
    getrandom::fill(&mut random).map_err(|_| unavailable())?;
    Ok(random.iter().map(|b| format!("{b:02x}")).collect())
}
pub fn valid_email(email: &str) -> bool {
    let email = normalize_email(email);
    email.len() <= 254 && email.is_ascii() && email_address::EmailAddress::is_valid(&email)
}
/// Protects queued recovery links; debug output is always redacted.
#[path = "reset_delivery_config.rs"]
mod delivery_config;
pub use delivery_config::DeliveryConfig;

#[derive(Clone)]
pub struct DeliveryKey([u8; 32]);
impl DeliveryKey {
    /// The browser and worker share the same validated delivery prerequisites.
    pub fn configured_for_browser() -> Option<Self> {
        DeliveryConfig::configured()
            .ok()
            .flatten()
            .map(|config| config.key)
    }

    /// Already-issued links can be completed while outbound mail is unavailable.
    pub fn configured_for_completion() -> Option<Self> {
        DeliveryConfig::key_from_lookup(&|key| std::env::var(key))
            .ok()
            .flatten()
    }

    pub fn parse(value: &str) -> Option<Self> {
        if value.len() != 64 {
            return None;
        }
        let mut bytes = [0; 32];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(value.get(index * 2..index * 2 + 2)?, 16).ok()?;
        }
        Some(Self(bytes))
    }
    /// Bind a normalized invitation request to its issuer and request key.
    pub fn staff_invite_request_proof(
        &self,
        issuer: uuid::Uuid,
        request: uuid::Uuid,
        email: &str,
        roles: &[uuid::Uuid],
        locale: &str,
    ) -> Result<[u8; 32], sqlx::Error> {
        use hmac::{Hmac, KeyInit, Mac};

        let mut mac = Hmac::<Sha256>::new_from_slice(&self.0).map_err(|_| unavailable())?;
        mac.update(b"oteryn.staff-invite.request.v1\0");
        mac.update(issuer.as_bytes());
        mac.update(request.as_bytes());
        mac.update(&(email.len() as u64).to_be_bytes());
        mac.update(email.as_bytes());
        mac.update(&(roles.len() as u64).to_be_bytes());
        for role in roles {
            mac.update(role.as_bytes());
        }
        mac.update(locale.as_bytes());
        Ok(mac.finalize().into_bytes().into())
    }

    /// Encrypt a one-use token for storage in a mail delivery job.
    pub fn seal(&self, token: &str) -> Result<Vec<u8>, sqlx::Error> {
        let mut nonce = [0; 12];
        getrandom::fill(&mut nonce).map_err(|_| unavailable())?;
        let mut ciphertext = ChaCha20Poly1305::new((&self.0).into())
            .encrypt(&Nonce::from(nonce), token.as_bytes())
            .map_err(|_| unavailable())?;
        let mut result = nonce.to_vec();
        result.append(&mut ciphertext);
        Ok(result)
    }
    pub fn open(&self, ciphertext: &[u8]) -> Option<String> {
        if ciphertext.len() < 28 {
            return None;
        }
        let plain = ChaCha20Poly1305::new((&self.0).into())
            .decrypt(
                &Nonce::from(<[u8; 12]>::try_from(&ciphertext[..12]).ok()?),
                &ciphertext[12..],
            )
            .ok()?;
        String::from_utf8(plain).ok()
    }
}
pub fn enabled() -> bool {
    std::env::var("OTERYN_ACCOUNT_PASSWORD_RESET").as_deref() == Ok("true")
}

fn unavailable() -> sqlx::Error {
    sqlx::Error::Protocol("recovery unavailable".into())
}
pub async fn audit(
    tx: &mut Transaction<'_, Postgres>,
    account: Option<AccountId>,
    event: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO audit_log(actor,action,target,before,after,request_id) VALUES ($1,$2,'password-reset','{}','{}',$3)")
        .bind(account).bind(event).bind(uuid::Uuid::now_v7()).execute(&mut **tx).await?;
    Ok(())
}
/// Requests a reset while preserving a live link for in-process callers.
pub async fn request(pool: &PgPool, email: &str, key: &DeliveryKey) -> Result<(), sqlx::Error> {
    request_with_policy(pool, email, key, false).await
}

/// Requests a reset from the rate-limited browser flow, with a public result
/// shared by issued, suppressed and ineligible requests.
pub async fn request_with_replacement(
    pool: &PgPool,
    email: &str,
    key: &DeliveryKey,
) -> Result<(), sqlx::Error> {
    request_with_policy(pool, email, key, true).await
}

async fn request_with_policy(
    pool: &PgPool,
    email: &str,
    key: &DeliveryKey,
    replace_live: bool,
) -> Result<(), sqlx::Error> {
    let mut tx = oteryn_db::transaction::begin_mutation(pool).await?;
    if !valid_email(email) {
        audit(&mut tx, None, "identity.password_reset_bad_input").await?;
        return tx.commit().await;
    }
    let email = normalize_email(email);
    // A backup can be removed while this statement waits for the account lock.
    let candidate: Option<AccountId> = sqlx::query_scalar(
        "SELECT a.id FROM accounts a WHERE lower(a.email)=$1 OR EXISTS (
            SELECT FROM account_backup_emails b WHERE b.account_id=a.id AND lower(b.email)=$1 AND b.verified_at<=clock_timestamp()
        ) ORDER BY a.id LIMIT 1 FOR UPDATE OF a",
    )
    .bind(&email)
    .fetch_optional(&mut *tx)
    .await?;
    // Recheck eligibility and the address witness after obtaining the account lock.
    let Some((id, verified_at)) = eligible_recipient(&mut tx, candidate, &email).await? else {
        audit(&mut tx, None, "identity.password_reset_requested").await?;
        return tx.commit().await;
    };
    let retry = if replace_live {
        retry_uncertain_delivery(&mut tx, id, &email, verified_at, key).await?
    } else {
        false
    };
    if !retry {
        let legacy_jobs = if replace_live {
            matching_legacy_jobs(&mut tx, id, key).await?
        } else {
            Vec::new()
        };
        let token = new_token()?;
        // Lock the delivery witness against a worker claim. An unclaimed or
        // cancelled delivery permits a fresh proof after the cooldown, while
        // a valid proof with uncertain delivery keeps its one same-token retry.
        // A job queued without a witness counts only when its sealed token
        // matches the live proof; its witness is recorded with the request.
        let issued = sqlx::query(
            "WITH replaceable_delivery AS MATERIALIZED (
                SELECT o.id,o.state,o.mail_cancelled_at IS NOT NULL AS cancelled,
                    o.mail_reset_issued_at IS NULL AS legacy,r.created_at
                FROM outbox o JOIN account_password_resets r ON r.account_id=$1
                WHERE $5 AND r.used_at IS NULL AND r.expires_at>clock_timestamp()
                  AND o.kind='email.password-reset' AND o.payload->>'account_id'=$1::uuid::text
                  AND (o.mail_reset_issued_at=r.created_at
                    OR (o.mail_reset_issued_at IS NULL AND o.id=ANY($7)))
                  AND ((o.state='pending' AND o.attempts=0)
                    OR (o.state='dead' AND o.mail_cancelled_at IS NOT NULL AND o.attempts=0)
                    OR (o.state='dead' AND o.mail_cancelled_at IS NULL
                        AND o.last_error=$6 AND o.attempts>0
                        AND o.mail_reset_rejected_attempts=o.attempts))
                  AND NOT EXISTS (SELECT FROM outbox uncertain
                      WHERE uncertain.kind=o.kind AND uncertain.payload->>'account_id'=$1::uuid::text
                        AND (uncertain.mail_reset_issued_at=r.created_at
                            OR (uncertain.mail_reset_issued_at IS NULL AND uncertain.id=ANY($7)))
                        AND uncertain.attempts>uncertain.mail_reset_rejected_attempts)
                FOR UPDATE OF o SKIP LOCKED
             ), recovered AS (
                UPDATE outbox o SET mail_reset_issued_at=d.created_at
                FROM replaceable_delivery d WHERE d.legacy AND o.id=d.id
             )
             INSERT INTO account_password_resets(account_id,token_hash,expires_at,recovery_email,backup_verified_at)
             SELECT $1,$2,clock_timestamp()+interval '60 minutes',$3,$4
             WHERE NOT EXISTS (
                SELECT FROM account_password_resets r JOIN accounts a ON a.id=r.account_id
                WHERE r.account_id=$1 AND (
                    (r.created_at>clock_timestamp()-interval '60 seconds' AND NOT (
                        $5 AND r.used_at IS NULL AND r.expires_at>clock_timestamp() AND (
                            EXISTS(SELECT FROM replaceable_delivery WHERE state='dead' AND NOT cancelled)
                            OR ($4 IS NOT NULL AND r.backup_verified_at IS NULL
                                AND coalesce(r.recovery_email,lower(a.email))<>$3
                                AND EXISTS(SELECT FROM replaceable_delivery WHERE NOT cancelled))
                            OR (r.backup_verified_at IS NOT NULL AND NOT EXISTS(
                                SELECT FROM account_backup_emails b WHERE b.account_id=$1
                                  AND lower(b.email)=r.recovery_email AND b.verified_at=r.backup_verified_at
                                  AND b.verified_at<=clock_timestamp()))
                        )
                    ))
                    OR (r.used_at IS NULL AND r.expires_at>clock_timestamp()
                        AND NOT EXISTS(SELECT FROM replaceable_delivery) AND (
                            (r.backup_verified_at IS NULL AND coalesce(r.recovery_email,lower(a.email))=lower(a.email))
                            OR EXISTS(
                                SELECT FROM account_backup_emails b WHERE b.account_id=$1
                                  AND lower(b.email)=r.recovery_email AND b.verified_at=r.backup_verified_at
                                  AND b.verified_at<=clock_timestamp()
                            )
                        )
                    )
                )
             )
             ON CONFLICT(account_id) DO UPDATE SET token_hash=EXCLUDED.token_hash,expires_at=EXCLUDED.expires_at,
                recovery_email=EXCLUDED.recovery_email,backup_verified_at=EXCLUDED.backup_verified_at,
                delivery_retried=false,used_at=NULL,created_at=clock_timestamp(),updated_at=clock_timestamp()",
        )
        .bind(id)
        .bind(token_hash(&token))
        .bind(&email)
        .bind(verified_at)
        .bind(replace_live)
        .bind(SMTP_REJECTED)
        .bind(&legacy_jobs)
        .execute(&mut *tx)
        .await?;
        if issued.rows_affected() == 1 {
            enqueue_delivery(&mut tx, id, &key.seal(&token)?).await?;
        }
    }
    audit(&mut tx, Some(id), "identity.password_reset_requested").await?;
    tx.commit().await
}
type Timestamp = sqlx::types::time::OffsetDateTime;

/// Reset jobs queued without an issuance witness whose sealed token matches
/// the live proof. The caller locks and rechecks their delivery state.
async fn matching_legacy_jobs(
    tx: &mut Transaction<'_, Postgres>,
    account: AccountId,
    key: &DeliveryKey,
) -> Result<Vec<uuid::Uuid>, sqlx::Error> {
    let candidates: Vec<(uuid::Uuid, Vec<u8>, Option<serde_json::Value>)> = sqlx::query_as(
        "SELECT o.id,r.token_hash,o.payload->'ciphertext'
         FROM account_password_resets r JOIN outbox o
           ON o.kind='email.password-reset' AND o.mail_reset_issued_at IS NULL
          AND o.payload->>'account_id'=$1::uuid::text
         WHERE r.account_id=$1 AND r.used_at IS NULL AND r.expires_at>clock_timestamp()
         ORDER BY o.created_at DESC,o.id DESC LIMIT 64",
    )
    .bind(account)
    .fetch_all(&mut **tx)
    .await?;
    Ok(candidates
        .into_iter()
        .filter_map(|(job, expected_hash, ciphertext)| {
            let ciphertext = serde_json::from_value::<Vec<u8>>(ciphertext?).ok()?;
            let token = key.open(&ciphertext)?;
            bool::from(token_hash(&token).ct_eq(&expected_hash)).then_some(job)
        })
        .collect())
}

/// A definite SMTP rejection is safe to recover from by issuing a fresh proof.
pub const SMTP_REJECTED: &str = "reset delivery rejected by SMTP";

async fn eligible_recipient(
    tx: &mut Transaction<'_, Postgres>,
    candidate: Option<AccountId>,
    email: &str,
) -> Result<Option<(AccountId, Option<Timestamp>)>, sqlx::Error> {
    let Some(id) = candidate else {
        return Ok(None);
    };
    sqlx::query_as(
        "WITH owners AS (
            SELECT a.id,a.status,b.verified_at FROM accounts a
            LEFT JOIN account_backup_emails b ON b.account_id=a.id AND lower(b.email)=$2
                AND b.verified_at<=clock_timestamp()
            WHERE lower(a.email)=$2 OR b.account_id IS NOT NULL
         )
         SELECT id,verified_at FROM owners WHERE id=$1 AND status IN ('active','pending_verification')
            AND NOT EXISTS(SELECT FROM owners WHERE id<>$1)",
    )
    .bind(id)
    .bind(email)
    .fetch_optional(&mut **tx)
    .await
}

async fn enqueue_delivery(
    tx: &mut Transaction<'_, Postgres>,
    id: AccountId,
    ciphertext: &[u8],
) -> Result<(), sqlx::Error> {
    let payload = serde_json::json!({"account_id": id, "ciphertext": ciphertext}).to_string();
    oteryn_db::outbox::enqueue(
        tx,
        "email.password-reset",
        &payload,
        &uuid::Uuid::now_v7().to_string(),
        Timestamp::now_utc(),
        5,
    )
    .await?;
    Ok(())
}

/// A lease or preparation failure may leave delivery uncertain. Give the current
/// proof one additional delivery job without recycling a worker's claim identity.
async fn retry_uncertain_delivery(
    tx: &mut Transaction<'_, Postgres>,
    id: AccountId,
    email: &str,
    verified_at: Option<Timestamp>,
    key: &DeliveryKey,
) -> Result<bool, sqlx::Error> {
    let live: Option<(Vec<u8>, Timestamp, bool)> = sqlx::query_as(
        "SELECT r.token_hash,r.created_at,r.delivery_retried
         FROM account_password_resets r JOIN accounts a ON a.id=r.account_id
         WHERE r.account_id=$1 AND r.used_at IS NULL AND r.expires_at>clock_timestamp()
           AND coalesce(r.recovery_email,lower(a.email))=$2 AND r.backup_verified_at IS NOT DISTINCT FROM $3",
    )
    .bind(id)
    .bind(email)
    .bind(verified_at)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((digest, issued_at, retried)) = live else {
        return Ok(false);
    };
    if retried {
        return Ok(true);
    }
    let jobs: Vec<(serde_json::Value, bool)> = sqlx::query_as(
        "SELECT payload,mail_reset_issued_at IS NULL FROM outbox
         WHERE kind='email.password-reset' AND mail_cancelled_at IS NULL
           AND payload->>'account_id'=$1::uuid::text AND (
               (mail_reset_issued_at=$2 AND (
                   (state='dead' AND attempts>mail_reset_rejected_attempts AND (
                       coalesce(last_error,'') NOT IN ($3,'reset delivery failed')
                       OR created_at<=clock_timestamp()-interval '60 seconds'))
                   OR (state='running' AND attempts>=max_attempts AND leased_until<=clock_timestamp())
               ))
               OR (state='dead' AND mail_reset_issued_at IS NULL
                   AND attempts>mail_reset_rejected_attempts
                   AND created_at>clock_timestamp()-interval '61 minutes')
           )
         ORDER BY created_at DESC FOR UPDATE",
    )
    .bind(id)
    .bind(issued_at)
    .bind(SMTP_REJECTED)
    .fetch_all(&mut **tx)
    .await?;
    for (payload, legacy) in jobs {
        let ciphertext = serde_json::from_value::<Vec<u8>>(payload["ciphertext"].clone()).ok();
        let Some(ciphertext) = ciphertext.filter(|ciphertext| {
            key.open(ciphertext)
                .is_some_and(|token| bool::from(digest.ct_eq(&token_hash(&token))))
        }) else {
            // The issuance witness can authorize a fresh proof when unreadable
            // ciphertext cannot be reused. A legacy job has no such evidence.
            if !legacy {
                break;
            }
            continue;
        };
        sqlx::query("UPDATE account_password_resets SET delivery_retried=true WHERE account_id=$1")
            .bind(id)
            .execute(&mut **tx)
            .await?;
        enqueue_delivery(tx, id, &ciphertext).await?;
        return Ok(true);
    }
    Ok(false)
}

/// Result of a reset submission. Only `Completed` changes the password or uses the token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Completion {
    Completed,
    Refused,
    /// The new password appears in known data breaches.
    Breached,
    /// The breached-password check could not run.
    Unavailable,
}
pub async fn complete(pool: &PgPool, input: Input) -> Result<Completion, sqlx::Error> {
    complete_with(pool, &crate::breach::Checker::from_env(pool.clone()), input).await
}
/// [`complete`] with an explicit breached-password range source.
pub async fn complete_with(
    pool: &PgPool,
    checker: &crate::breach::Checker,
    input: Input,
) -> Result<Completion, sqlx::Error> {
    if !input.valid() {
        refusal(pool, "identity.password_reset_bad_input").await?;
        return Ok(Completion::Refused);
    }
    // Every well-formed submission is checked before the account or token is read, so
    // the answer reveals nothing about either, and nothing is consumed on refusal.
    match crate::breach::check(checker, &input.password).await {
        Ok(()) => {}
        Err(crate::breach::BreachError::Breached) => return Ok(Completion::Breached),
        Err(crate::breach::BreachError::Unavailable) => return Ok(Completion::Unavailable),
    }
    // A live link admits bounded work independently of the sign-in budget.
    // No connection is held while waiting for Argon2. Recheck under lock below.
    let email = normalize_email(&input.email);
    let candidate: Option<(AccountId, Vec<u8>, String)> = sqlx::query_as(
        "SELECT a.id,r.token_hash,a.password_hash FROM accounts a
         JOIN account_password_resets r ON r.account_id=a.id
         WHERE a.status IN ('active','pending_verification')
           AND (lower(a.email)=$1 OR EXISTS (SELECT FROM account_backup_emails b
               WHERE b.account_id=a.id AND lower(b.email)=$1 AND b.verified_at<=clock_timestamp()))
           AND (r.recovery_email IS NULL OR r.recovery_email=$1)
           AND r.used_at IS NULL AND r.expires_at>clock_timestamp()",
    )
    .bind(&email)
    .fetch_optional(pool)
    .await?;
    let Some((owner, _, previous)) =
        candidate.filter(|(_, stored, _)| bool::from(stored.ct_eq(&token_hash(&input.token))))
    else {
        refusal(pool, "identity.password_reset_refused").await?;
        return Ok(Completion::Refused);
    };
    let (count, _) =
        crate::abuse::http::charge(pool, "identity-reset-account", &owner.to_string(), 10, 60)
            .await?;
    if count > 10 {
        refusal(pool, "identity.password_reset_refused").await?;
        return Ok(Completion::Refused);
    }
    let profile = previous.clone();
    let hash = password::run_blocking(move || {
        password::PasswordConfig::default().reset(&profile, &input.password)
    })
    .await?
    .map_err(sqlx::Error::Protocol)?;
    let mut tx = oteryn_db::transaction::begin_mutation(pool).await?;
    oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
    let id = lock_reset_owner(&mut tx, &email)
        .await?
        .filter(|id| *id == owner);
    let mut accepted = false;
    if let Some(id) = id {
        let stored: Option<Vec<u8>> = sqlx::query_scalar("SELECT token_hash FROM account_password_resets WHERE account_id=$1 AND EXISTS(SELECT FROM accounts WHERE id=$1 AND password_hash=$3) AND used_at IS NULL AND expires_at>clock_timestamp() AND (recovery_email IS NULL OR recovery_email=$2) AND (backup_verified_at IS NULL OR EXISTS(SELECT 1 FROM account_backup_emails b WHERE b.account_id=$1 AND lower(b.email)=recovery_email AND b.verified_at=backup_verified_at)) FOR UPDATE")
            .bind(id).bind(&email).bind(previous).fetch_optional(&mut *tx).await?;
        if stored.is_some_and(|s| bool::from(s.ct_eq(&token_hash(&input.token)))) {
            sqlx::query("UPDATE accounts SET password_hash=$2,native_security_generation=native_security_generation+1,updated_at=now() WHERE id=$1")
                .bind(id)
                .bind(hash)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE account_password_resets SET used_at=clock_timestamp(),last_reset_at=clock_timestamp(),updated_at=now() WHERE account_id=$1").bind(id).execute(&mut *tx).await?;
            sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            crate::recovery_key::revoke_authorizations(&mut tx, id).await?;
            recovery_key::revoke_mailbox_reset_credentials(&mut tx, id).await?;
            crate::email_change::cancel_pending(&mut tx, id).await?;
            sqlx::query("INSERT INTO credential_security_events(account_id,kind) VALUES($1,'password_changed')").bind(id).execute(&mut *tx).await?;
            recovery_key::password_notice(pool, &mut tx, id).await?;
            accepted = true;
        }
    }
    audit(
        &mut tx,
        id,
        if accepted {
            "identity.password_reset_completed"
        } else {
            "identity.password_reset_refused"
        },
    )
    .await?;
    tx.commit().await?;
    Ok(if accepted {
        Completion::Completed
    } else {
        Completion::Refused
    })
}
async fn lock_reset_owner(
    conn: &mut PgConnection,
    email: &str,
) -> Result<Option<AccountId>, sqlx::Error> {
    sqlx::query_scalar("SELECT a.id FROM accounts a WHERE (lower(a.email)=$1 OR EXISTS(SELECT 1 FROM account_backup_emails b WHERE b.account_id=a.id AND lower(b.email)=$1 AND b.verified_at<=clock_timestamp())) AND NOT EXISTS(SELECT 1 FROM accounts other WHERE other.id<>a.id AND (lower(other.email)=$1 OR EXISTS(SELECT 1 FROM account_backup_emails b WHERE b.account_id=other.id AND lower(b.email)=$1 AND b.verified_at<=clock_timestamp()))) AND a.status IN ('active','pending_verification') FOR UPDATE OF a")
        .bind(email).fetch_optional(conn).await
}

/// The browser displays the candidate once and must return it to confirm replacement.
pub struct KeyReissue {
    pub grant: String,
    pub recovery_key: String,
}

// Derive the grant from the secret reset token and browser identity so the
// same browser can restart without storing either credential in plaintext.
fn reissue_grant(token: &str, browser: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"oteryn:backup-key-reissue-start:");
    hash.update(browser);
    hash.update(token);
    hex::encode(hash.finalize())
}

fn reissue_grant_hash(grant: &str, browser: &[u8]) -> Vec<u8> {
    let mut hash = Sha256::new();
    hash.update(b"oteryn:backup-key-reissue:");
    hash.update(browser);
    hash.update(grant);
    hash.finalize().to_vec()
}

// Call under the account and address locks. The exact verification timestamp
// distinguishes the binding that received the link from a later enrollment.
async fn live_backup(
    conn: &mut PgConnection,
    id: AccountId,
    email: &str,
    confirming: bool,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT FROM account_password_resets r
            JOIN accounts a ON a.id=r.account_id
            JOIN account_backup_emails b ON b.account_id=r.account_id
            WHERE r.account_id=$1
              AND (CASE WHEN $3 THEN r.key_reissue_email ELSE r.recovery_email END)=$2
              AND a.status='active' AND a.email_verified_at IS NOT NULL
              AND NOT a.login_mfa_required
              AND lower(b.email)=$2
              AND b.verified_at=CASE WHEN $3 THEN r.key_reissue_backup_verified_at ELSE r.backup_verified_at END
              AND b.verified_at<=clock_timestamp()
              AND NOT EXISTS (SELECT FROM accounts WHERE lower(email)=$2)
              AND NOT EXISTS (
                  SELECT FROM account_backup_emails other
                  WHERE other.account_id<>$1 AND lower(other.email)=$2
                    AND other.verified_at<=clock_timestamp()
              )
        )",
    )
    .bind(id)
    .bind(email)
    .bind(confirming)
    .fetch_one(conn)
    .await
}

pub async fn issue_key_reissue(
    pool: &PgPool,
    enabled: Enabled,
    email: &str,
    token: &str,
    browser: &[u8],
) -> Result<KeyReissue, Error> {
    enabled.check()?;
    if !valid_email(email) || !valid_token(token) {
        return Err(Error::InvalidInput);
    }
    let email = normalize_email(email);
    let grant = reissue_grant(token, browser);
    let grant_hash = reissue_grant_hash(&grant, browser);
    let token = token_hash(token);
    // The browser that started a replacement can restart it with the same link
    // until that start expires, for example after losing the response.
    let has_candidate: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM account_password_resets
         WHERE recovery_email=$1 AND token_hash=$2 AND backup_verified_at IS NOT NULL
           AND expires_at>clock_timestamp()
           AND (used_at IS NULL OR
                (key_reissue_grant_hash=$3 AND key_reissue_expires_at>clock_timestamp())))",
    )
    .bind(&email)
    .bind(&token)
    .bind(&grant_hash)
    .fetch_one(pool)
    .await?;
    if !has_candidate {
        return Err(Error::Rejected);
    }
    let argon2 = Argon2Slot::acquire().await?;
    let (recovery_key, digest) = argon2.generate_candidate().await?;
    let mut tx = oteryn_db::transaction::begin_mutation(pool).await?;
    claim_lock(&mut tx, &email).await?;
    let id = lock_reset_owner(&mut tx, &email)
        .await?
        .ok_or(Error::Rejected)?;
    // A confirmed key is changed only with the signed-in step-up, so the
    // backup mailbox is not offered a replacement it could never confirm.
    if !live_backup(&mut tx, id, &email, false).await? || confirmed_key(&mut tx, id).await? {
        return Err(Error::Rejected);
    }
    let stored: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT token_hash FROM account_password_resets WHERE account_id=$1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    if !stored.is_some_and(|stored| bool::from(stored.ct_eq(&token))) {
        return Err(Error::Rejected);
    }
    // A restart replaces only the candidate. The grant stays browser-bound and
    // keeps its first deadline, and the link stays spent for password reset.
    let consumed = sqlx::query(
        "UPDATE account_password_resets SET used_at=coalesce(used_at,clock_timestamp()),
            updated_at=clock_timestamp(),
            key_reissue_grant_hash=$2,key_reissue_key_hash=$3,
            key_reissue_email=recovery_email,key_reissue_backup_verified_at=backup_verified_at,
            key_reissue_expires_at=CASE WHEN used_at IS NULL
                THEN LEAST(expires_at,clock_timestamp()+interval '10 minutes')
                ELSE key_reissue_expires_at END
         WHERE account_id=$1 AND expires_at>clock_timestamp()
           AND (used_at IS NULL OR
                (key_reissue_grant_hash=$2 AND key_reissue_expires_at>clock_timestamp()))",
    )
    .bind(id)
    .bind(&grant_hash)
    .bind(digest)
    .execute(&mut *tx)
    .await?;
    if consumed.rows_affected() != 1 {
        return Err(Error::Rejected);
    }
    audit(&mut tx, Some(id), "identity.recovery_key_reissue_started").await?;
    tx.commit().await?;
    Ok(KeyReissue {
        grant,
        recovery_key,
    })
}

/// Whether the account holds a confirmed, live recovery key.
async fn confirmed_key(conn: &mut sqlx::PgConnection, id: AccountId) -> Result<bool, Error> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM account_recovery_keys WHERE account_id=$1
           AND confirmed_at IS NOT NULL AND used_at IS NULL AND revoked_at IS NULL)",
    )
    .bind(id)
    .fetch_one(conn)
    .await?)
}

pub async fn confirm_key_reissue(
    pool: &PgPool,
    enabled: Enabled,
    grant: &str,
    raw: &str,
    current_password: &str,
    browser: &[u8],
) -> Result<(), Error> {
    enabled.check()?;
    if !valid_token(grant) {
        return Err(Error::InvalidInput);
    }
    recovery_key::validate_key(raw)?;
    recovery_key::validate_current(current_password)?;
    let hash = reissue_grant_hash(grant, browser);
    // A newer reset can change recovery_email while this grant is still live.
    let candidate: Option<(AccountId, String, String, String)> = sqlx::query_as(
        "SELECT a.id,r.key_reissue_email,r.key_reissue_key_hash,a.password_hash
         FROM account_password_resets r JOIN accounts a ON a.id=r.account_id
         WHERE r.key_reissue_grant_hash=$1 AND r.key_reissue_expires_at>clock_timestamp()
           AND r.key_reissue_key_hash IS NOT NULL AND NOT a.login_mfa_required",
    )
    .bind(&hash)
    .fetch_optional(pool)
    .await?;
    let (id, email, digest, password_hash) = candidate.ok_or(Error::Rejected)?;
    let argon2 = Argon2Slot::acquire().await?;
    let current_password = current_password.to_owned();
    let (password_hash, verified) = argon2
        .run(move || {
            let verified = password::verify(&current_password, &password_hash);
            (password_hash, verified)
        })
        .await?;
    if !verified || !argon2.matches_digest(Some(digest.clone()), raw).await? {
        return Err(Error::Rejected);
    }
    let mut tx = oteryn_db::transaction::begin_mutation(pool).await?;
    claim_lock(&mut tx, &email).await?;
    oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
    // Recheck the verified password and MFA policy under the account lock.
    let locked_hash: Option<String> =
        sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    if locked_hash.as_deref() != Some(password_hash.as_str())
        || !live_backup(&mut tx, id, &email, true).await?
    {
        return Err(Error::Rejected);
    }
    // A reissue grant proves only the backup mailbox. It never replaces a
    // confirmed key; changing that key needs the signed-in step-up.
    if confirmed_key(&mut tx, id).await? {
        return Err(Error::Rejected);
    }
    let consumed = sqlx::query(
        "UPDATE account_password_resets SET key_reissue_grant_hash=NULL,
            key_reissue_key_hash=NULL,key_reissue_expires_at=NULL,
            key_reissue_email=NULL,key_reissue_backup_verified_at=NULL
         WHERE account_id=$1 AND key_reissue_grant_hash=$2 AND key_reissue_key_hash=$3
           AND key_reissue_expires_at>clock_timestamp()",
    )
    .bind(id)
    .bind(&hash)
    .bind(&digest)
    .execute(&mut *tx)
    .await?;
    if consumed.rows_affected() != 1 {
        return Err(Error::Rejected);
    }
    recovery_key::install_reissued_key(&mut tx, id, &digest).await?;
    sqlx::query("UPDATE accounts SET native_security_generation=native_security_generation+1,updated_at=now() WHERE id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    recovery_key::revoke_sessions(&mut tx, id).await?;
    tx.commit().await?;
    recovery_key::security_notice(pool, id, oteryn_notify::EmailTemplate::RecoveryKeyConfirmed)
        .await;
    Ok(())
}

pub(crate) async fn clear_key_reissue(
    conn: &mut PgConnection,
    id: AccountId,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE account_password_resets SET key_reissue_grant_hash=NULL,
            key_reissue_key_hash=NULL,key_reissue_expires_at=NULL,
            key_reissue_email=NULL,key_reissue_backup_verified_at=NULL
         WHERE account_id=$1 AND key_reissue_grant_hash IS NOT NULL",
    )
    .bind(id)
    .execute(conn)
    .await?;
    Ok(())
}

async fn refusal(pool: &PgPool, event: &str) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    audit(&mut tx, None, event).await?;
    tx.commit().await
}
#[cfg(test)]
#[path = "reset_tests.rs"]
mod tests;

impl std::fmt::Debug for Input {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ResetInput([redacted])")
    }
}
impl std::fmt::Debug for KeyReissue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeyReissue([redacted])")
    }
}
impl std::fmt::Debug for DeliveryKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DeliveryKey([redacted])")
    }
}
