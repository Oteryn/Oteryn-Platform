//! Recover a lost verification response without accepting a retired session anywhere else.
use super::{BrowserSession, CommittedRotation, cookie_id, hash, random_token};
use axum::extract::Request;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Transaction, types::Uuid, types::time::OffsetDateTime};

#[derive(Clone)]
pub(crate) struct Retry {
    predecessor: String,
    token_hash: Vec<u8>,
}

impl Retry {
    pub(crate) fn from_request(request: &Request) -> Option<Self> {
        // Only exact verification routes get the sanitized token extension.
        let token_hash = request.extensions().get::<crate::verify::Token>()?.hash()?;
        let predecessor = cookie_id(request.headers()).ok()??.to_owned();
        Some(Self {
            predecessor,
            token_hash,
        })
    }

    pub(crate) async fn find(
        &self,
        session: &BrowserSession,
    ) -> Result<Option<(String, CommittedRotation)>, sqlx::Error> {
        let row: Option<(String, String, Uuid, Vec<u8>, String)> = sqlx::query_as(
            "SELECT r.predecessor_csrf,r.nonce,s.session_id,s.id_hash,s.csrf_token
             FROM web_verification_session_retries r
             JOIN web_sessions s ON s.session_id=r.successor_id
             JOIN account_email_tokens t ON t.token_hash=r.token_hash
             JOIN accounts a ON a.id=t.account_id
             WHERE r.predecessor_hash=$1 AND r.token_hash=$2 AND r.expires_at>clock_timestamp()
               AND t.expires_at>clock_timestamp() AND t.used_at IS NOT NULL
               AND a.status='active' AND a.email_verified_at IS NOT NULL AND s.account_id IS NULL
               AND s.idle_expires_at>clock_timestamp() AND s.absolute_expires_at>clock_timestamp()",
        )
        .bind(hash(&self.predecessor))
        .bind(&self.token_hash)
        .fetch_optional(&session.pool)
        .await?;
        Ok(
            row.and_then(|(expected_csrf, nonce, session_id, current_hash, csrf)| {
                let id = replacement_id(&self.predecessor, &nonce);
                // Login, revoke and later rotations end recovery. A retry can only
                // reissue the exact anonymous cookie from the original response.
                (hash(&id) == current_hash).then_some((
                    expected_csrf,
                    CommittedRotation {
                        session_id,
                        id,
                        csrf,
                        account: None,
                    },
                ))
            }),
        )
    }
}

// Both inputs are fixed-length and independently random. Neither the old
// browser nor the database can derive the replacement identifier alone.
fn replacement_id(predecessor: &str, nonce: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(b"oteryn:verify-email:guest-session:v1:");
    digest.update(nonce.as_bytes());
    digest.update(predecessor.as_bytes());
    format!("{:x}", digest.finalize())
}

/// Stage a fresh guest session and its retry record alongside token consumption.
/// A concurrent sign-in takes precedence over this session replacement.
pub(crate) async fn replace(
    session: &BrowserSession,
    tx: &mut Transaction<'_, Postgres>,
    verified_account: Uuid,
    token_hash: &[u8],
    retained_data: impl FnOnce(Value) -> Value,
) -> Result<Option<CommittedRotation>, sqlx::Error> {
    let inner = session.inner.lock().await;
    let Some(record) = &inner.record else {
        return Ok(None);
    };
    if record.account_id.is_some_and(|id| id != verified_account) {
        return Ok(None);
    }
    let previous_hash = hash(&record.id);
    let previous: Option<(Value, OffsetDateTime, OffsetDateTime)> = sqlx::query_as(
        "DELETE FROM web_sessions
         WHERE id_hash=$1 AND account_id IS NOT DISTINCT FROM $2
           AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()
         RETURNING data,idle_expires_at,absolute_expires_at",
    )
    .bind(&previous_hash)
    .bind(record.account_id)
    .fetch_optional(&mut **tx)
    .await?;

    // Activating the account can revoke its sessions in this transaction.
    // A surviving row has been rotated or is expired and must be left alone.
    if previous.is_none()
        && (record.account_id.is_none()
            || sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM web_sessions WHERE session_id=$1)",
            )
            .bind(record.session_id)
            .fetch_one(&mut **tx)
            .await?)
    {
        return Ok(None);
    }

    let nonce = random_token()?;
    let id = replacement_id(&record.id, &nonce);
    let csrf = random_token()?;
    let (data, predecessor_deadlines) = match previous {
        Some((data, idle, absolute)) => (data, Some((idle, absolute))),
        None => (Value::Null, None),
    };
    let session_id = sqlx::query_scalar(
        "INSERT INTO web_sessions
            (id_hash,csrf_token,ip,user_agent_summary,idle_expires_at,absolute_expires_at,data)
         VALUES ($1,$2,$3::text::inet,$4,
                 clock_timestamp()+make_interval(secs=>$5),
                 clock_timestamp()+make_interval(secs=>$6), $7)
         RETURNING session_id",
    )
    .bind(hash(&id))
    .bind(&csrf)
    .bind(session.ip.map(|ip| ip.to_string()))
    .bind(&session.agent)
    .bind(f64::from(session.config.idle_seconds))
    .bind(f64::from(session.config.absolute_seconds))
    .bind(retained_data(data))
    .fetch_one(&mut **tx)
    .await?;

    if record.account_id.is_none()
        && let Some((idle, absolute)) = predecessor_deadlines
    {
        sqlx::query(
            "INSERT INTO web_verification_session_retries
                (predecessor_hash,predecessor_csrf,token_hash,successor_id,nonce,expires_at)
             VALUES ($1,$2,$3,$4,$5,LEAST($6,$7,clock_timestamp()+interval '10 minutes'))",
        )
        .bind(previous_hash)
        .bind(&record.csrf)
        .bind(token_hash)
        .bind(session_id)
        .bind(nonce)
        .bind(idle)
        .bind(absolute)
        .execute(&mut **tx)
        .await?;
    }
    Ok(Some(CommittedRotation {
        session_id,
        id,
        csrf,
        account: None,
    }))
}
