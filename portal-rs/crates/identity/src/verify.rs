//! One-use verification tokens, looked up by SHA-256 digest.
use crate::accounts::{AccountId, Accounts};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
pub fn token_hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}
/// Generate an opaque one-use email credential.
pub fn new_token() -> Result<String, sqlx::Error> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|_| sqlx::Error::Protocol("secure randomness unavailable".into()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Caller must hold the account lock when replacing an existing token.
pub async fn issue(
    tx: &mut Transaction<'_, Postgres>,
    id: AccountId,
    locale: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE account_email_tokens SET used_at=now(),updated_at=now() WHERE account_id=$1 AND purpose='verify_email' AND used_at IS NULL").bind(id).execute(&mut **tx).await?;
    queue_new_token(tx, id, locale).await
}

async fn queue_new_token(
    tx: &mut Transaction<'_, Postgres>,
    id: AccountId,
    locale: &str,
) -> Result<(), sqlx::Error> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|_| sqlx::Error::Protocol("secure randomness unavailable".into()))?;
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    sqlx::query("INSERT INTO account_email_tokens (account_id,token_hash,purpose,expires_at) VALUES ($1,$2,'verify_email',now()+interval '24 hours')").bind(id).bind(token_hash(&token)).execute(&mut **tx).await?;
    enqueue(tx, id, locale, &token).await
}
async fn enqueue(
    tx: &mut Transaction<'_, Postgres>,
    id: AccountId,
    locale: &str,
    token: &str,
) -> Result<(), sqlx::Error> {
    let payload = serde_json::json!({"account_id":id,"locale":locale,"token":token}).to_string();
    oteryn_db::outbox::enqueue(
        tx,
        "email.verify",
        &payload,
        &uuid::Uuid::now_v7().to_string(),
        sqlx::types::time::OffsetDateTime::now_utc(),
        5,
    )
    .await?;
    Ok(())
}
/// Check whether to present the confirmation form without consuming the link.
pub async fn available(pool: &PgPool, token: &str) -> Result<bool, sqlx::Error> {
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(false);
    }
    sqlx::query_scalar("SELECT EXISTS(SELECT FROM account_email_tokens t JOIN accounts a ON a.id=t.account_id WHERE t.token_hash=$1 AND t.purpose='verify_email' AND t.used_at IS NULL AND t.expires_at>clock_timestamp() AND a.status='pending_verification' AND a.email_verified_at IS NULL)")
        .bind(token_hash(token)).fetch_one(pool).await
}
/// Activate only when the same request proves mailbox and credential possession.
pub async fn consume(
    pool: &PgPool,
    token: &str,
    password: &str,
) -> Result<Option<AccountId>, sqlx::Error> {
    if token.len() != 64
        || !token.bytes().all(|b| b.is_ascii_hexdigit())
        || password.is_empty()
        || password.len() > 1024
    {
        return Ok(None);
    }
    let hash = token_hash(token);
    let pending: Option<(AccountId, String)> = sqlx::query_as(
        "SELECT a.id,a.password_hash FROM account_email_tokens t JOIN accounts a ON a.id=t.account_id
         WHERE t.token_hash=$1 AND t.purpose='verify_email' AND t.used_at IS NULL
         AND t.expires_at>clock_timestamp() AND a.status='pending_verification'
         AND a.email_verified_at IS NULL",
    )
    .bind(&hash)
    .fetch_optional(pool)
    .await?;
    let Some((id, password_hash)) = pending else {
        return Ok(None);
    };
    let verified =
        crate::password::verify_blocking(password.to_owned(), password_hash.clone()).await?;
    if !verified {
        return Ok(None);
    }
    let mut tx = pool.begin().await?;
    oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
    // Same lock order as resend. Refuse if the credential changed during
    // verification, including while awaiting the lock.
    let current: Option<AccountId> =
        sqlx::query_scalar("SELECT id FROM accounts WHERE id=$1 AND password_hash=$2 FOR UPDATE")
            .bind(id)
            .bind(password_hash)
            .fetch_optional(&mut *tx)
            .await?;
    if current.is_none() {
        return Ok(None);
    }
    let used = sqlx::query(
        "UPDATE account_email_tokens SET used_at=now(),updated_at=now()
         WHERE token_hash=$1 AND account_id=$2 AND purpose='verify_email'
         AND used_at IS NULL AND expires_at>clock_timestamp()",
    )
    .bind(hash)
    .bind(id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if used != 1 || !Accounts::mark_verified(&mut tx, id).await? {
        return Ok(None);
    }
    // An earlier delivered link can win while a resend is still queued.
    // Finish all outstanding deliveries under the account lock so the
    // terminal outbox trigger removes their tokens in this transaction.
    sqlx::query(
        "UPDATE outbox SET state='done', leased_until=NULL, last_error=NULL,
             updated_at=clock_timestamp()
         WHERE kind='email.verify' AND state IN ('pending','running')
           AND jsonb_typeof(payload)='object' AND payload ? 'token'
           AND payload->>'account_id'=$1",
    )
    .bind(id.to_string())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(id))
}
pub async fn resend(
    pool: &PgPool,
    id: impl Into<crate::mutation_actor::MutationActor>,
) -> Result<bool, sqlx::Error> {
    let actor = id.into();
    let id = actor.account;
    let mut tx = pool.begin().await?;
    let locale:Option<String>=sqlx::query_scalar("SELECT locale FROM accounts WHERE id=$1 AND status='pending_verification' AND email_verified_at IS NULL FOR UPDATE").bind(id).fetch_optional(&mut *tx).await?;
    let Some(locale) = locale else {
        return Ok(false);
    };
    if !actor.live(&mut tx).await? {
        return Ok(false);
    }
    resend_locked(tx, id, &locale, actor).await
}

/// Public resend targets the submitted address, including after concurrent corrections.
pub async fn resend_to_email(pool: &PgPool, email: &str) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let account: Option<(AccountId, String)> = sqlx::query_as(
        "SELECT id,locale FROM accounts WHERE lower(email)=$1
         AND status='pending_verification' AND email_verified_at IS NULL FOR UPDATE",
    )
    .bind(email)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((id, locale)) = account else {
        return Ok(false);
    };
    resend_locked(tx, id, &locale, id.into()).await
}

async fn resend_locked(
    mut tx: Transaction<'_, Postgres>,
    id: AccountId,
    locale: &str,
    actor: crate::mutation_actor::MutationActor,
) -> Result<bool, sqlx::Error> {
    let recent: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM account_email_tokens WHERE account_id=$1 AND purpose='verify_email' AND updated_at>clock_timestamp()-interval '60 seconds')").bind(id).fetch_one(&mut *tx).await?;
    if recent {
        return Ok(false);
    }
    // A pending delivery still holds the bearer. Reuse it without giving the
    // account a second valid link. Terminal delivery history erases the bearer.
    // Lock the token before the delivery, in the same order as expiry cleanup.
    let active: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT token_hash FROM account_email_tokens
         WHERE account_id=$1 AND purpose='verify_email' AND used_at IS NULL
           AND expires_at>clock_timestamp()+interval '1 hour'
         ORDER BY created_at DESC LIMIT 1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(hash) = active
        && let Some((job, token)) = sqlx::query_as::<_, (uuid::Uuid, String)>(
            "SELECT id,payload->>'token' FROM outbox
             WHERE kind='email.verify' AND payload->>'account_id'=$1 AND state='pending'
               AND jsonb_typeof(payload)='object' AND payload ? 'token'
               AND sha256(convert_to(payload->>'token', 'UTF8'))=$2
             ORDER BY created_at DESC,id DESC LIMIT 1 FOR UPDATE",
        )
        .bind(id.to_string())
        .bind(&hash)
        .fetch_optional(&mut *tx)
        .await?
    {
        // Replace the pending delivery atomically. The outbox trigger erases
        // the bearer from the retired job.
        sqlx::query(
            "UPDATE outbox SET state='dead', updated_at=clock_timestamp(),
                    last_error='superseded by verification resend' WHERE id=$1",
        )
        .bind(job)
        .execute(&mut *tx)
        .await?;
        enqueue(&mut tx, id, locale, &token).await?;
        sqlx::query(
            "UPDATE account_email_tokens SET updated_at=clock_timestamp() WHERE token_hash=$1",
        )
        .bind(hash)
        .execute(&mut *tx)
        .await?;
    } else {
        // Preserve previously delivered links until expiry.
        queue_new_token(&mut tx, id, locale).await?;
    }
    if !actor.live_before_commit(&mut tx).await? {
        tx.rollback().await?;
        return Ok(false);
    }
    tx.commit().await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn verification_finishes_outstanding_mail_once() -> Result<(), Box<dyn std::error::Error>>
    {
        let db = crate::credentials_test_db::Database::open()
            .await?
            .ok_or("PostgreSQL required")?;
        let password = "verification test password";
        let mut tx = db.pool.begin().await?;
        let id = Accounts::create(
            &mut tx,
            "pending@example.test",
            &crate::password::hash(password)?,
            "en",
        )
        .await?
        .ok_or("account")?
        .id;
        issue(&mut tx, id, "en").await?;
        let original = new_token()?;
        sqlx::query(
            "INSERT INTO account_email_tokens(account_id,token_hash,purpose,expires_at)
                     VALUES($1,$2,'verify_email',now()+interval '1 hour')",
        )
        .bind(id)
        .bind(token_hash(&original))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        assert_eq!(consume(&db.pool, &original, "wrong").await?, None);
        let job = oteryn_db::outbox::claim(&db.pool, 1, 60)
            .await?
            .pop()
            .ok_or("pending mail")?;
        let (a, b) = tokio::join!(
            consume(&db.pool, &original, password),
            consume(&db.pool, &original, password)
        );
        let results = [a?, b?];
        assert!(results.contains(&Some(id)) && results.contains(&None));
        assert!(!oteryn_db::outbox::finish(&db.pool, &job, None, false).await?);
        assert!(sqlx::query_scalar::<_,bool>("SELECT state='done' AND NOT (payload ? 'token') AND payload ? 'token_sha256' FROM outbox WHERE id=$1")
            .bind(job.id).fetch_one(&db.pool).await?);
        db.close().await
    }

    #[tokio::test]
    async fn verification_token_bad_input_is_refused_before_database_access()
    -> Result<(), sqlx::Error> {
        let pool =
            sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
        pool.close().await;
        for token in [
            "".to_owned(),
            "a".repeat(63),
            "g".repeat(64),
            "é".repeat(32),
        ] {
            assert!(!available(&pool, &token).await?);
            assert_eq!(consume(&pool, &token, "password").await?, None);
        }
        Ok(())
    }
}
