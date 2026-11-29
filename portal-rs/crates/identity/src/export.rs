//! Owner-only JSON export. T08 integration seam: existing browser sessions with sudo.
//! Explicit projections omit authentication material and private session state.
#[path = "export_records.rs"]
mod records;
#[doc(hidden)]
pub use crate::navigation;
use axum::http::StatusCode;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{PgExecutor, PgPool};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

pub const EXPORT_REAUTH_QUERY: &str = "continue=account-export";

pub const PRODUCER_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Debug, Clone, Default)]
pub struct ExportConfig {
    pub enabled: bool,
}

impl ExportConfig {
    pub fn configured() -> Self {
        Self {
            enabled: std::env::var("OTERYN_ACCOUNT_EXPORT_ENABLED").as_deref() == Ok("true"),
        }
    }
}

const MAX_JOURNAL_EXPORT_BYTES: usize = 16 * 1024 * 1024;

/// The owner projection source must enforce the current privacy, ownership,
/// retention and restore fences for each family. Return only the closed
/// owner-facing projections and their unavailable, stale and gap labels.
pub trait JournalSource: Send + Sync + 'static {
    fn snapshot(
        &self,
        owner: Uuid,
    ) -> futures_util::future::BoxFuture<'_, Result<JournalSnapshot, JournalSourceError>>;
}

#[derive(Debug, thiserror::Error)]
#[error("journal projection unavailable")]
pub struct JournalSourceError;

#[derive(serde::Serialize)]
pub struct JournalSnapshot {
    pub g9: Value,
    pub g10: Value,
    pub g11: Value,
}

/// Install a qualified source as a browser router extension. The route also
/// requires OTERYN_ACCOUNT_EXPORT_ENABLED and OTERYN_PLAYERDATA_JOURNAL_EXPORT_ENABLED.
#[derive(Clone)]
pub struct JournalExportSource(pub Arc<dyn JournalSource>);

impl std::fmt::Debug for JournalSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JournalSnapshot").finish_non_exhaustive()
    }
}

impl std::fmt::Debug for JournalExportSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JournalExportSource")
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct JournalRequest {
    owner: Option<Uuid>,
    id: Uuid,
}

impl JournalRequest {
    pub async fn start(pool: &PgPool, session: &str) -> Result<Self, StatusCode> {
        let owner = match session_access(pool, session).await {
            Ok((owner, _)) => Some(owner),
            Err(StatusCode::FORBIDDEN) => None,
            Err(status) => return Err(status),
        };
        let request = Self {
            owner,
            id: Uuid::now_v7(),
        };
        request
            .audit(pool, "requested", StatusCode::ACCEPTED, None)
            .await?;
        Ok(request)
    }

    pub async fn refuse(self, pool: &PgPool, status: StatusCode) -> Result<(), StatusCode> {
        self.audit(pool, "refused", status, None).await
    }

    async fn audit<'e>(
        self,
        executor: impl PgExecutor<'e>,
        result: &str,
        status: StatusCode,
        size: Option<i64>,
    ) -> Result<(), StatusCode> {
        sqlx::query(
            "INSERT INTO audit_log(actor,action,target,before,after,request_id)
             VALUES($1,'playerdata.journal.export.' || $2,coalesce($1::uuid::text,'account-journal'),
                    '{}'::jsonb,jsonb_build_object('families',ARRAY['g9','g10','g11'],
                    'result',$2::text,'status',$3::integer,'size',$4::bigint),$5)",
        )
        .bind(self.owner)
        .bind(result)
        .bind(i32::from(status.as_u16()))
        .bind(size)
        .bind(self.id)
        .execute(executor)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        Ok(())
    }
}

/// Prepare a single document using the existing personal-data snapshot. The
/// persistent reservation is consumed by an admitted request, even if its source
/// fails or the client disconnects. No journal payload is written to storage.
pub async fn journal_download(
    pool: &PgPool,
    config: &ExportConfig,
    session: &str,
    request: JournalRequest,
    source: &JournalExportSource,
    deadline: tokio::time::Instant,
) -> Result<axum::body::Body, StatusCode> {
    let owner = export_account(pool, config, session).await?;
    if request.owner != Some(owner) {
        return Err(StatusCode::FORBIDDEN);
    }
    let reserved = sqlx::query(
        "INSERT INTO journal_export_requests(account_id,request_id,limited_from)
         VALUES($1,$2,clock_timestamp())
         ON CONFLICT(account_id) DO UPDATE SET request_id=EXCLUDED.request_id, limited_from=clock_timestamp()
         WHERE journal_export_requests.limited_from <= clock_timestamp()-interval '24 hours'",
    )
    .bind(owner)
    .bind(request.id)
    .execute(pool)
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if reserved.rows_affected() == 0 {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }

    let ordinary = stream_download_until(pool, config, session, deadline).await?;
    let ordinary = axum::body::to_bytes(ordinary, MAX_JOURNAL_EXPORT_BYTES)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if ordinary.last() != Some(&b'}') {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let session_hash = Sha256::digest(session.as_bytes()).to_vec();
    let pool = pool.clone();
    let source = source.clone();
    let (read, demand) = tokio::sync::oneshot::channel();
    let (mut deliver, document) = tokio::sync::oneshot::channel();
    let (consumed, release) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let prepare = async {
            demand.await.map_err(|_| StatusCode::GONE)?;
            fresh_owner(&pool, &session_hash, owner).await?;
            let journal = source
                .0
                .snapshot(owner)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            let mut document = JournalDocument(Vec::from(ordinary));
            document.0.pop();
            document.append(b",\"journal\":")?;
            serde_json::to_writer(&mut document, &journal)
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            document.append(b"}")?;
            let size =
                i64::try_from(document.0.len()).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;

            // Start the successful delivery's rolling window at handoff.
            let mut tx = pool
                .begin()
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            let updated = sqlx::query(
                "UPDATE journal_export_requests SET limited_from=clock_timestamp()
                 WHERE account_id=$1 AND request_id=$2",
            )
            .bind(owner)
            .bind(request.id)
            .execute(&mut *tx)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            if updated.rows_affected() != 1 {
                return Err(StatusCode::FORBIDDEN);
            }
            fresh_owner(&mut *tx, &session_hash, owner).await?;
            request
                .audit(&mut *tx, "delivered", StatusCode::OK, Some(size))
                .await?;
            tx.commit()
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            Ok(document.0)
        };
        let outcome = tokio::select! {
            _ = deliver.closed() => Ok(Err(StatusCode::GONE)),
            result = tokio::time::timeout_at(deadline, prepare) => result,
        };
        match outcome {
            Ok(Ok(bytes)) => {
                // The producer can expire the artifact even if the body stops polling.
                let bytes = Arc::new(Mutex::new(bytes));
                if deliver.send(Arc::downgrade(&bytes)).is_ok() {
                    let _ = tokio::time::timeout_at(deadline, release).await;
                }
            }
            failed => {
                let status = failed
                    .ok()
                    .and_then(Result::err)
                    .unwrap_or(StatusCode::GATEWAY_TIMEOUT);
                if request.refuse(&pool, status).await.is_err() {
                    tracing::warn!("journal export refusal audit unavailable");
                }
                drop(deliver);
            }
        }
    });
    Ok(axum::body::Body::from_stream(futures_util::stream::once(
        async move {
            let _ = read.send(());
            let bytes = document.await.ok().and_then(|bytes| bytes.upgrade());
            let result = bytes
                .filter(|_| tokio::time::Instant::now() < deadline)
                .and_then(|bytes| {
                    bytes
                        .lock()
                        .ok()
                        .map(|mut bytes| std::mem::take(&mut *bytes))
                })
                .ok_or_else(|| std::io::Error::other("journal export failed"));
            drop(consumed);
            result
        },
    )))
}

struct JournalDocument(Vec<u8>);

impl JournalDocument {
    fn append(&mut self, bytes: &[u8]) -> Result<(), StatusCode> {
        std::io::Write::write_all(self, bytes).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
    }
}

impl std::io::Write for JournalDocument {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > MAX_JOURNAL_EXPORT_BYTES.saturating_sub(self.0.len()) {
            return Err(std::io::Error::other("journal export exceeds size limit"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn fresh_owner<'e>(
    executor: impl PgExecutor<'e>,
    session_hash: &[u8],
    owner: Uuid,
) -> Result<(), StatusCode> {
    let (account, sudo) = session_access_by_hash(executor, session_hash).await?;
    (account == owner && sudo)
        .then_some(())
        .ok_or(StatusCode::FORBIDDEN)
}

/// No account identifier is accepted from the caller. Ownership comes from the session.
pub async fn stream_download(
    pool: &PgPool,
    config: &ExportConfig,
    session: &str,
) -> Result<axum::body::Body, StatusCode> {
    stream_download_until(
        pool,
        config,
        session,
        tokio::time::Instant::now() + PRODUCER_DEADLINE,
    )
    .await
}

/// Stream an owner snapshot with the deadline already established by the browser adapter.
pub async fn stream_download_until(
    pool: &PgPool,
    config: &ExportConfig,
    session: &str,
    deadline: tokio::time::Instant,
) -> Result<axum::body::Body, StatusCode> {
    tokio::time::timeout_at(deadline, prepare_download(pool, config, session, deadline))
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
}

async fn prepare_download(
    pool: &PgPool,
    config: &ExportConfig,
    session: &str,
    deadline: tokio::time::Instant,
) -> Result<axum::body::Body, StatusCode> {
    validate_request(config, session)?;
    let mut tx = pool
        .begin()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    // Dropping a SQL future need not interrupt PostgreSQL. Bound the server-side
    // transaction too, so an in-flight query cannot outlive cancellation forever.
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    sqlx::query("SELECT set_config('transaction_timeout',$1,true)")
        .bind(format!("{}ms", remaining.as_millis().max(1)))
        .execute(&mut *tx)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let id = authorized_account(&mut *tx, session).await?;
    let account: Value = sqlx::query_scalar("SELECT jsonb_build_object('id',id,'email',email,'email_verified_at',email_verified_at,'status',status,'display_name',display_name,'locale',locale,'mail_locale',mail_locale,'character_profiles_hidden',character_profiles_hidden,'journal_opted_out',journal_opted_out,'login_mfa_required',login_mfa_required,'public_account_association',public_account_association,'public_status_visible',public_status_visible,'created_at',created_at,'updated_at',updated_at) FROM accounts WHERE id=$1")
        .bind(id).fetch_one(&mut *tx).await.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let (sender, receiver) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(1);
    let errors = sender.clone();
    let (status_tx, status_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let work = tokio::time::timeout_at(deadline, async move {
            let prefix = format!("{{\"schema_version\":1,\"account\":{account}");
            if sender.send(Ok(prefix.into_bytes())).await.is_err() {
                return Ok(());
            }
            for (key, query) in [
                (
                    "consents",
                    "SELECT jsonb_build_object('document_kind',document_kind,'document_version',document_version,'granted',granted,'accepted_at',accepted_at,'actor',CASE WHEN actor=$1 THEN actor END,'source',source,'ip',host(ip),'legal_page_id',legal_page_id,'legal_locale',legal_locale) FROM account_consents WHERE account_id=$1 ORDER BY document_kind,document_version,accepted_at,id",
                ),
                (
                    "sessions",
                    "SELECT jsonb_build_object('created_at',created_at,'last_seen_at',last_seen_at,'ip',host(ip),'device',user_agent_summary,'expires_at',absolute_expires_at) FROM web_sessions WHERE account_id=$1 ORDER BY created_at,id_hash",
                ),
                (
                    "notification_preferences",
                    "SELECT jsonb_build_object('category',category,'email_enabled',email_enabled,'portal_enabled',portal_enabled) FROM account_notification_prefs WHERE account_id=$1 ORDER BY category",
                ),
                (
                    "notifications",
                    "SELECT jsonb_build_object('id',id,'category',category,'subject',subject,'body',body,'read_at',read_at,'created_at',created_at) FROM notifications WHERE account_id=$1 ORDER BY created_at,id",
                ),
            ]
            .into_iter()
            .chain(records::RECORDS.iter().copied())
            {
                if sender
                    .send(Ok(format!(",\"{key}\":[").into_bytes()))
                    .await
                    .is_err()
                {
                    return Ok(());
                }
                // A server cursor bounds both PostgreSQL and application-side batches.
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "DECLARE export_rows NO SCROLL CURSOR FOR {query}"
                )))
                .bind(id)
                .execute(&mut *tx)
                .await?;
                let mut first = true;
                let (batch_size, fetch) = if key == "ticket_screenshots" {
                    (1, "FETCH FORWARD 1 FROM export_rows")
                } else {
                    (64, "FETCH FORWARD 64 FROM export_rows")
                };
                loop {
                    let rows: Vec<Value> = sqlx::query_scalar(fetch)
                        .fetch_all(&mut *tx)
                        .await?;
                    let done = rows.len() < batch_size;
                    for row in rows {
                        let chunk = format!("{}{row}", if first { "" } else { "," });
                        first = false;
                        if sender.send(Ok(chunk.into_bytes())).await.is_err() {
                            return Ok(());
                        }
                    }
                    if done {
                        break;
                    }
                }
                sqlx::query("CLOSE export_rows").execute(&mut *tx).await?;
                if sender.send(Ok(b"]".to_vec())).await.is_err() {
                    return Ok(());
                }
            }
            tx.commit().await?;
            let _ = sender.send(Ok(b"}".to_vec())).await;
            Ok::<(), sqlx::Error>(())
        });
        let outcome = tokio::select! {
            _ = errors.closed() => return,
            outcome = work => outcome,
        };
        // Terminal status is independent of data backpressure and owns no transaction.
        let _ = status_tx.send(matches!(outcome, Ok(Ok(()))));
    });
    Ok(axum::body::Body::from_stream(futures_util::stream::unfold(
        (receiver, Some(status_rx)),
        |(mut receiver, mut status)| async move {
            if let Some(chunk) = receiver.recv().await {
                return Some((chunk, (receiver, status)));
            }
            if let Some(status_rx) = status.take()
                && status_rx.await != Ok(true)
            {
                return Some((
                    Err(std::io::Error::other("account export failed")),
                    (receiver, status),
                ));
            }
            None
        },
    )))
}

fn validate_request(config: &ExportConfig, session: &str) -> Result<(), StatusCode> {
    if !config.enabled {
        return Err(StatusCode::NOT_FOUND);
    }
    if session.len() != 64
        || !session
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(())
}

async fn session_access<'e>(
    executor: impl PgExecutor<'e>,
    session: &str,
) -> Result<(Uuid, bool), StatusCode> {
    session_access_by_hash(executor, &Sha256::digest(session.as_bytes())).await
}

async fn session_access_by_hash<'e>(
    executor: impl PgExecutor<'e>,
    session_hash: &[u8],
) -> Result<(Uuid, bool), StatusCode> {
    sqlx::query_as("SELECT a.id, COALESCE(s.sudo_until > now(), false) FROM web_sessions s JOIN accounts a ON a.id=s.account_id WHERE s.id_hash=$1 AND s.idle_expires_at>now() AND s.absolute_expires_at>now() AND a.status='active' AND a.email_verified_at IS NOT NULL")
        .bind(session_hash)
        .fetch_optional(executor)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::FORBIDDEN)
}

async fn authorized_account<'e>(
    executor: impl PgExecutor<'e>,
    session: &str,
) -> Result<Uuid, StatusCode> {
    let (account, sudo) = session_access(executor, session).await?;
    sudo.then_some(account).ok_or(StatusCode::FORBIDDEN)
}

/// Check whether the owner can download now or needs to confirm their password.
pub async fn confirmation_access(
    pool: &PgPool,
    config: &ExportConfig,
    session: &str,
) -> Result<bool, StatusCode> {
    Ok(export_confirmation(pool, config, session).await?.is_some())
}

pub async fn export_confirmation(
    pool: &PgPool,
    config: &ExportConfig,
    session: &str,
) -> Result<Option<Uuid>, StatusCode> {
    validate_request(config, session)?;
    let (id, confirmed) = session_access(pool, session).await?;
    Ok(confirmed.then_some(id))
}

/// Resolve the same sudo-authorized account used by the streaming snapshot.
pub async fn export_account(
    pool: &PgPool,
    config: &ExportConfig,
    session: &str,
) -> Result<Uuid, StatusCode> {
    validate_request(config, session)?;
    authorized_account(pool, session).await
}

#[cfg(test)]
#[path = "export_http.rs"]
mod http;

#[cfg(test)]
#[path = "export_tests.rs"]
mod tests;

#[cfg(test)]
pub async fn download(
    pool: &PgPool,
    config: &ExportConfig,
    session: &str,
) -> Result<Value, StatusCode> {
    let body = stream_download(pool, config, session).await?;
    let bytes = axum::body::to_bytes(body, usize::MAX)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    serde_json::from_slice(&bytes).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}
