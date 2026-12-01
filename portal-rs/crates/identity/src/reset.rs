//! Single-use recovery credentials. The delivery queue contains authenticated ciphertext only.
use crate::{
    AccountId,
    accounts::{claim_lock, normalize_email},
    password,
    recovery_key::{self, Enabled, Error},
    verify::token_hash,
};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce, aead::Aead};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, Postgres, Transaction, types::time::OffsetDateTime};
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
#[derive(Clone)]
pub struct DeliveryKey([u8; 32]);
impl DeliveryKey {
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
    fn seal(&self, token: &str) -> Result<Vec<u8>, sqlx::Error> {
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
    claim_lock(&mut tx, &email).await?;
    // Recheck address eligibility in a second statement after acquiring the account lock.
    let candidate: Option<AccountId> = sqlx::query_scalar(
        "SELECT a.id FROM accounts a WHERE lower(a.email)=$1 OR EXISTS (
            SELECT FROM account_backup_emails b WHERE b.account_id=a.id AND lower(b.email)=$1 AND b.verified_at<=clock_timestamp()
        ) ORDER BY a.id LIMIT 1 FOR UPDATE OF a",
    )
    .bind(&email)
    .fetch_optional(&mut *tx)
    .await?;
    let mut actor = None;
    if let Some(id) = candidate {
        let eligible: Option<Option<OffsetDateTime>> = sqlx::query_scalar(
            "WITH owners AS (
                SELECT a.id,a.status,lower(a.email)=$2 AS is_primary,b.verified_at FROM accounts a
                LEFT JOIN account_backup_emails b ON b.account_id=a.id AND lower(b.email)=$2
                    AND b.verified_at<=clock_timestamp()
                WHERE lower(a.email)=$2 OR b.account_id IS NOT NULL
             )
             SELECT CASE WHEN is_primary THEN NULL ELSE verified_at END FROM owners
             WHERE id=$1 AND status IN ('active','pending_verification')
               AND NOT EXISTS(SELECT FROM owners WHERE id<>$1)",
        )
        .bind(id)
        .bind(&email)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(verified_at) = eligible {
            request_channel(&mut tx, id, &email, verified_at, key, replace_live).await?;
            actor = Some(id);
        }
    }
    audit(&mut tx, actor, "identity.password_reset_requested").await?;
    tx.commit().await
}

#[derive(sqlx::FromRow)]
struct ResetState {
    token_hash: Vec<u8>,
    created_at: OffsetDateTime,
    cooling_down: bool,
    live: bool,
    confirming: bool,
    redelivered: bool,
}

async fn request_channel(
    tx: &mut Transaction<'_, Postgres>,
    id: AccountId,
    email: &str,
    verified_at: Option<OffsetDateTime>,
    key: &DeliveryKey,
    explicit_retry: bool,
) -> Result<(), sqlx::Error> {
    let backup = verified_at.is_some();
    let current: Option<ResetState> = sqlx::query_as(
        "SELECT token_hash,created_at,
                created_at>clock_timestamp()-interval '60 seconds' AS cooling_down,
                used_at IS NULL AND expires_at>clock_timestamp()
                    AND (recovery_email IS NULL OR recovery_email=$3)
                    AND backup_verified_at IS NOT DISTINCT FROM $4 AS live,
                coalesce(key_reissue_expires_at>clock_timestamp()
                    AND recovery_email=$3 AND backup_verified_at=$4, false) AS confirming,
                redelivered_at IS NOT NULL AS redelivered
         FROM account_password_resets WHERE account_id=$1 AND is_backup=$2 FOR UPDATE",
    )
    .bind(id)
    .bind(backup)
    .bind(email)
    .bind(verified_at)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(current) = current {
        if current.confirming {
            return Ok(());
        }
        if current.live {
            if !explicit_retry || current.redelivered {
                return Ok(());
            }
            let Some(delivery) = lock_delivery(tx, id, &current, key).await? else {
                return Ok(());
            };
            // Replacing a proof is safe only when its delivery was never claimed.
            if !delivery.never_claimed() {
                if delivery.state == "dead" && !delivery.cancelled {
                    let (ciphertext, alternate_hash) =
                        match matching_ciphertext(&delivery.payload, key, &current) {
                            Some(ciphertext) => (ciphertext, None),
                            None => {
                                // The witnessed job cannot be opened with the current key.
                                // Retain the original proof in case it was already delivered.
                                let alternate = new_token()?;
                                (key.seal(&alternate)?, Some(token_hash(&alternate)))
                            }
                        };
                    enqueue(tx, id, backup, ciphertext).await?;
                    sqlx::query(
                        "UPDATE account_password_resets SET redelivered_at=clock_timestamp(),redelivery_token_hash=$3
                         WHERE account_id=$1 AND is_backup=$2",
                    )
                    .bind(id)
                    .bind(backup)
                    .bind(alternate_hash)
                    .execute(&mut **tx)
                    .await?;
                }
                return Ok(());
            }
        }
        if current.cooling_down {
            return Ok(());
        }
    }

    let token = new_token()?;
    sqlx::query(
        "INSERT INTO account_password_resets
             (account_id,token_hash,expires_at,recovery_email,backup_verified_at,created_at)
         VALUES ($1,$2,clock_timestamp()+interval '60 minutes',$3,$4,clock_timestamp())
         ON CONFLICT(account_id,is_backup) DO UPDATE SET
             token_hash=EXCLUDED.token_hash,expires_at=EXCLUDED.expires_at,
             recovery_email=EXCLUDED.recovery_email,backup_verified_at=EXCLUDED.backup_verified_at,
             key_reissue_grant_hash=NULL,key_reissue_key_hash=NULL,key_reissue_expires_at=NULL,
             redelivered_at=NULL,redelivery_token_hash=NULL,used_at=NULL,created_at=EXCLUDED.created_at,updated_at=clock_timestamp()",
    )
    .bind(id)
    .bind(token_hash(&token))
    .bind(email)
    .bind(verified_at)
    .execute(&mut **tx)
    .await?;
    enqueue(tx, id, backup, key.seal(&token)?).await
}

#[derive(sqlx::FromRow)]
struct Delivery {
    state: String,
    attempts: i32,
    cancelled: bool,
    payload: serde_json::Value,
}

impl Delivery {
    fn never_claimed(&self) -> bool {
        self.attempts == 0 && (self.state == "pending" || (self.state == "dead" && self.cancelled))
    }
}

fn matching_ciphertext(
    payload: &serde_json::Value,
    key: &DeliveryKey,
    current: &ResetState,
) -> Option<Vec<u8>> {
    let ciphertext: Vec<u8> = serde_json::from_value(payload.get("ciphertext")?.clone()).ok()?;
    let token = key.open(&ciphertext)?;
    bool::from(current.token_hash.ct_eq(&token_hash(&token))).then_some(ciphertext)
}

async fn lock_delivery(
    tx: &mut Transaction<'_, Postgres>,
    id: AccountId,
    current: &ResetState,
    key: &DeliveryKey,
) -> Result<Option<Delivery>, sqlx::Error> {
    let account = id.to_string();
    let mut job: Option<AccountId> = sqlx::query_scalar(
        "SELECT id FROM outbox WHERE kind='email.password-reset' AND payload->>'account_id'=$1
           AND mail_reset_issued_at=$2 ORDER BY created_at DESC,id DESC LIMIT 1",
    )
    .bind(&account)
    .bind(current.created_at)
    .fetch_optional(&mut **tx)
    .await?;
    if job.is_none() {
        // Pre-witness jobs have only the encrypted proof. Match by authenticating it
        // and comparing the hash. Approximate timestamps alone cannot identify a proof.
        let legacy: Vec<(AccountId, serde_json::Value)> = sqlx::query_as(
            "SELECT id,payload FROM outbox WHERE kind='email.password-reset'
               AND payload->>'account_id'=$1 AND mail_reset_issued_at IS NULL
               AND created_at>=clock_timestamp()-interval '2 hours'
             ORDER BY created_at DESC,id DESC LIMIT 60",
        )
        .bind(account)
        .fetch_all(&mut **tx)
        .await?;
        job = legacy
            .into_iter()
            .find_map(|(id, payload)| matching_ciphertext(&payload, key, current).map(|_| id));
    }
    sqlx::query_as(
        "SELECT state,attempts,mail_cancelled_at IS NOT NULL AS cancelled,payload
         FROM outbox WHERE id=$1 FOR UPDATE SKIP LOCKED",
    )
    .bind(job)
    .fetch_optional(&mut **tx)
    .await
}

async fn enqueue(
    tx: &mut Transaction<'_, Postgres>,
    id: AccountId,
    backup: bool,
    ciphertext: Vec<u8>,
) -> Result<(), sqlx::Error> {
    let payload = serde_json::json!({"account_id": id, "backup": backup, "ciphertext": ciphertext})
        .to_string();
    // A new ID keeps a stale worker's attempt fence distinct from the new job.
    oteryn_db::outbox::enqueue(
        tx,
        "email.password-reset",
        &payload,
        &uuid::Uuid::now_v7().to_string(),
        OffsetDateTime::now_utc(),
        5,
    )
    .await?;
    Ok(())
}
#[derive(sqlx::FromRow)]
struct ProofHashes {
    token_hash: Vec<u8>,
    redelivery_token_hash: Option<Vec<u8>>,
}

impl ProofHashes {
    fn accepts(&self, token: &str) -> bool {
        let hash = token_hash(token);
        bool::from(self.token_hash.ct_eq(&hash))
            || self
                .redelivery_token_hash
                .as_ref()
                .is_some_and(|alternate| bool::from(alternate.ct_eq(&hash)))
    }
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
    let hash = tokio::task::spawn_blocking(move || password::hash(&input.password))
        .await
        .map_err(|_| unavailable())?
        .map_err(sqlx::Error::Protocol)?;
    let mut tx = oteryn_db::transaction::begin_mutation(pool).await?;
    let email = normalize_email(&input.email);
    claim_lock(&mut tx, &email).await?;
    let id = lock_reset_owner(&mut tx, &email).await?;
    let mut accepted = false;
    if let Some(id) = id {
        let stored: Option<ProofHashes> = sqlx::query_as(
            "SELECT r.token_hash,r.redelivery_token_hash FROM account_password_resets r JOIN accounts a ON a.id=r.account_id
             WHERE r.account_id=$1 AND r.used_at IS NULL AND r.expires_at>clock_timestamp()
               AND CASE WHEN r.is_backup THEN lower(a.email)<>$2 AND r.recovery_email=$2 AND EXISTS(
                   SELECT FROM account_backup_emails b WHERE b.account_id=$1
                     AND lower(b.email)=$2 AND b.verified_at=r.backup_verified_at
                     AND b.verified_at<=clock_timestamp()
               ) ELSE lower(a.email)=$2 AND (r.recovery_email IS NULL OR r.recovery_email=$2) END
             FOR UPDATE OF r",
        )
        .bind(id)
        .bind(&email)
        .fetch_optional(&mut *tx)
        .await?;
        if stored.is_some_and(|hashes| hashes.accepts(&input.token)) {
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
            crate::email_change::cancel_pending(&mut tx, id).await?;
            sqlx::query("INSERT INTO credential_security_events(account_id,kind) VALUES($1,'password_changed')").bind(id).execute(&mut *tx).await?;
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
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT FROM account_password_resets r
            JOIN accounts a ON a.id=r.account_id
            JOIN account_backup_emails b ON b.account_id=r.account_id
            WHERE r.account_id=$1 AND r.recovery_email=$2
              AND a.status='active' AND a.email_verified_at IS NOT NULL
              AND lower(b.email)=$2 AND b.verified_at=r.backup_verified_at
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
    let mut tx = oteryn_db::transaction::begin_mutation(pool).await?;
    claim_lock(&mut tx, &email).await?;
    let id = lock_reset_owner(&mut tx, &email)
        .await?
        .ok_or(Error::Rejected)?;
    if !live_backup(&mut tx, id, &email).await? {
        return Err(Error::Rejected);
    }
    let stored: Option<ProofHashes> = sqlx::query_as(
        "SELECT token_hash,redelivery_token_hash FROM account_password_resets
         WHERE account_id=$1 AND is_backup AND used_at IS NULL AND expires_at>clock_timestamp()",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if !stored.is_some_and(|hashes| hashes.accepts(token)) {
        return Err(Error::Rejected);
    }
    let (recovery_key, digest) = recovery_key::generate_candidate().await?;
    let grant = new_token()?;
    let consumed = sqlx::query(
        "UPDATE account_password_resets SET used_at=clock_timestamp(),updated_at=clock_timestamp(),
            key_reissue_grant_hash=$2,key_reissue_key_hash=$3,
            key_reissue_expires_at=LEAST(expires_at,clock_timestamp()+interval '10 minutes')
         WHERE account_id=$1 AND is_backup AND used_at IS NULL AND expires_at>clock_timestamp()",
    )
    .bind(id)
    .bind(reissue_grant_hash(&grant, browser))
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

pub async fn confirm_key_reissue(
    pool: &PgPool,
    enabled: Enabled,
    grant: &str,
    raw: &str,
    browser: &[u8],
) -> Result<(), Error> {
    enabled.check()?;
    if !valid_token(grant) {
        return Err(Error::InvalidInput);
    }
    recovery_key::validate_key(raw)?;
    let hash = reissue_grant_hash(grant, browser);
    let mut tx = oteryn_db::transaction::begin_mutation(pool).await?;
    let owner: Option<(AccountId, String)> = sqlx::query_as(
        "SELECT account_id,recovery_email FROM account_password_resets
         WHERE key_reissue_grant_hash=$1 AND key_reissue_expires_at>clock_timestamp()",
    )
    .bind(&hash)
    .fetch_optional(&mut *tx)
    .await?;
    let (id, email) = owner.ok_or(Error::Rejected)?;
    claim_lock(&mut tx, &email).await?;
    let account: Option<AccountId> =
        sqlx::query_scalar("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    if account.is_none() || !live_backup(&mut tx, id, &email).await? {
        return Err(Error::Rejected);
    }
    let digest: Option<String> = sqlx::query_scalar(
        "SELECT key_reissue_key_hash FROM account_password_resets
         WHERE account_id=$1 AND key_reissue_grant_hash=$2 AND key_reissue_expires_at>clock_timestamp()",
    )
    .bind(id)
    .bind(&hash)
    .fetch_optional(&mut *tx)
    .await?;
    let digest = digest.ok_or(Error::Rejected)?;
    if !recovery_key::matches_digest(Some(digest.clone()), raw).await? {
        return Err(Error::Rejected);
    }
    let consumed = sqlx::query(
        "UPDATE account_password_resets SET key_reissue_grant_hash=NULL,
            key_reissue_key_hash=NULL,key_reissue_expires_at=NULL
         WHERE account_id=$1 AND key_reissue_grant_hash=$2 AND key_reissue_expires_at>clock_timestamp()",
    )
    .bind(id)
    .bind(&hash)
    .execute(&mut *tx)
    .await?;
    if consumed.rows_affected() != 1 {
        return Err(Error::Rejected);
    }
    recovery_key::store_candidate(&mut tx, id, &digest).await?;
    recovery_key::mark_confirmed(&mut tx, id).await?;
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn clear_key_reissue(
    conn: &mut PgConnection,
    id: AccountId,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE account_password_resets SET key_reissue_grant_hash=NULL,
            key_reissue_key_hash=NULL,key_reissue_expires_at=NULL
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
