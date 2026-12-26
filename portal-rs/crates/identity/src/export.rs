//! Owner-only JSON export. T08 integration seam: existing browser sessions with sudo.
//! Explicit projections omit authentication material and private session state.
#[path = "export_records.rs"]
mod records;
#[doc(hidden)]
pub use crate::navigation;
use axum::http::StatusCode;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgExecutor, PgPool};
use std::sync::Arc;
use tokio::sync::mpsc;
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

pub type JournalSnapshotFuture<'a> =
    futures_util::future::BoxFuture<'a, Result<JournalSnapshot, JournalSourceError>>;

/// The owner projection source must enforce the current privacy, ownership,
/// retention and restore fences for each family. Return only the closed
/// owner-facing projections and their unavailable, stale and gap labels.
pub trait JournalSource: Send + Sync + 'static {
    fn snapshot(&self, owner: Uuid) -> JournalSnapshotFuture<'_>;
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

/// Prepare the complete export before sending attachment headers. Keep only the
/// capped Journal projection in memory while staging the ordinary stream.
pub async fn journal_download(
    pool: &PgPool,
    config: &ExportConfig,
    session: &str,
    request: JournalRequest,
    source: &JournalExportSource,
    deadline: tokio::time::Instant,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<axum::body::Body, StatusCode> {
    use futures_util::TryStreamExt;
    use tokio::io::{AsyncSeekExt, AsyncWriteExt};

    let owner = export_account(pool, config, session).await?;
    if request.owner != Some(owner) {
        return Err(StatusCode::FORBIDDEN);
    }
    let unavailable = |_| StatusCode::SERVICE_UNAVAILABLE;
    let mut tx = pool.begin().await.map_err(unavailable)?;
    bound_transaction(&mut tx, deadline).await?;
    // A transaction-scoped lock excludes concurrent preparations across Portal
    // processes, including an owner's first request (which has no cooldown row).
    // Rollback or a dropped connection releases it without charging the window.
    let admitted: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock(hashtextextended($1::uuid::text, 22005162001))",
    )
    .bind(owner)
    .fetch_one(&mut *tx)
    .await
    .map_err(unavailable)?;
    if !admitted {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    // Take a fresh READ COMMITTED snapshot after acquiring the lock. Another
    // delivery may have committed while the lock statement was in progress.
    let cooling_down: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM journal_export_requests
         WHERE account_id=$1 AND limited_from > clock_timestamp()-interval '24 hours')",
    )
    .bind(owner)
    .fetch_one(&mut *tx)
    .await
    .map_err(unavailable)?;
    if cooling_down {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }

    let session_hash = Sha256::digest(session.as_bytes()).to_vec();
    fresh_owner(&mut *tx, &session_hash, owner).await?;
    let snapshot = source
        .0
        .snapshot(owner)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let mut journal = JournalDocument(b",\"journal\":".to_vec());
    serde_json::to_writer(&mut journal, &snapshot).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    journal.append(b"}")?;
    drop(snapshot);

    let mut ordinary = stream_download_until(pool, config, session, deadline)
        .await?
        .into_data_stream();
    let mut file = journal_spool().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let mut size = journal.0.len();
    let mut last = ordinary
        .try_next()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    while let Some(next) = ordinary
        .try_next()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    {
        let chunk = last.replace(next).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        file.write_all(&chunk)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        size += chunk.len();
    }
    if last.as_deref() != Some(b"}") {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    file.flush()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    file.rewind()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let size = i64::try_from(size).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    fresh_owner(&mut *tx, &session_hash, owner).await?;

    let pool = pool.clone();
    let (read, demand) = tokio::sync::oneshot::channel();
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    let (status_tx, status_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        // Check the proof again at handoff. An unread response releases the
        // reservation and closes the anonymous spool at the producer deadline.
        let handoff = async move {
            demand.await.map_err(|_| StatusCode::GONE)?;
            // Account mutations lock the account before revoking sessions.
            // Fence both rows in that order through the cooldown/audit commit.
            sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE")
                .bind(owner)
                .fetch_one(&mut *tx)
                .await
                .map_err(unavailable)?;
            if !sqlx::query_scalar::<_, bool>(
                "SELECT true FROM web_sessions
                 WHERE id_hash=$1 AND account_id=$2 FOR SHARE",
            )
            .bind(&session_hash)
            .bind(owner)
            .fetch_optional(&mut *tx)
            .await
            .map_err(unavailable)?
            .unwrap_or(false)
            {
                return Err(StatusCode::FORBIDDEN);
            }
            fresh_owner(&mut *tx, &session_hash, owner).await?;
            let updated = sqlx::query(
                "INSERT INTO journal_export_requests(account_id,request_id,limited_from)
                 VALUES($1,$2,clock_timestamp())
                 ON CONFLICT(account_id) DO UPDATE SET request_id=EXCLUDED.request_id, limited_from=clock_timestamp()
                 WHERE journal_export_requests.limited_from <= clock_timestamp()-interval '24 hours'",
            )
            .bind(owner)
            .bind(request.id)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
            if updated.rows_affected() != 1 {
                return Err(StatusCode::TOO_MANY_REQUESTS);
            }
            request
                .audit(&mut *tx, "delivered", StatusCode::OK, Some(size))
                .await?;
            if !oteryn_db::live_browser_session(&mut tx, owner, &session_hash)
                .await
                .map_err(unavailable)?
            {
                tx.rollback().await.map_err(unavailable)?;
                return Err(StatusCode::FORBIDDEN);
            }
            fresh_owner(&mut *tx, &session_hash, owner).await?;
            tx.commit().await.map_err(unavailable)
        };
        let outcome = tokio::time::timeout_at(deadline, handoff).await;
        drop(permit);
        let delivered = match outcome {
            Ok(Ok(())) => true,
            refused => {
                let status = refused
                    .ok()
                    .and_then(Result::err)
                    .unwrap_or(StatusCode::GATEWAY_TIMEOUT);
                if request.refuse(&pool, status).await.is_err() {
                    tracing::warn!("journal export refusal audit unavailable");
                }
                false
            }
        };
        let complete = delivered
            && tokio::time::timeout_at(deadline, async {
                use tokio::io::AsyncReadExt;
                loop {
                    let mut chunk = vec![0; 64 * 1024];
                    let len = file.read(&mut chunk).await?;
                    if len == 0 {
                        return Ok::<_, std::io::Error>(sender.send(Ok(journal.0)).await.is_ok());
                    }
                    chunk.truncate(len);
                    if sender.send(Ok(chunk)).await.is_err() {
                        return Ok(false);
                    }
                }
            })
            .await
            .is_ok_and(|result| result.unwrap_or(false));
        let _ = status_tx.send(complete);
    });
    Ok(axum::body::Body::from_stream(
        futures_util::stream::once(async move {
            let _ = read.send(());
            Ok::<_, std::io::Error>(download_chunks(receiver, status_rx))
        })
        .try_flatten(),
    ))
}

fn journal_spool() -> std::io::Result<tokio::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    let path = std::env::temp_dir().join(format!("oteryn-export-{}", Uuid::now_v7()));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    // Unlink before writing any account data. Closing the file releases it.
    std::fs::remove_file(path)?;
    Ok(tokio::fs::File::from_std(file))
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
    let entitlements_enabled = entitlement_export_enabled(|key| std::env::var(key).ok());
    tokio::time::timeout_at(
        deadline,
        prepare_download(pool, config, session, deadline, entitlements_enabled),
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
}

async fn bound_transaction(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    deadline: tokio::time::Instant,
) -> Result<(), StatusCode> {
    // Dropping a SQL future need not interrupt PostgreSQL. Bound the server-side
    // transaction too, so an in-flight query cannot outlive cancellation forever.
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    sqlx::query("SELECT set_config('transaction_timeout',$1,true)")
        .bind(format!("{}ms", remaining.as_millis().max(1)))
        .execute(&mut **tx)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(())
}

fn entitlement_export_enabled(lookup: impl FnOnce(&str) -> Option<String>) -> bool {
    // Match the opt-in in Store's EntitlementLedgerFlags. Store depends on Identity.
    lookup("PRODUCTS_ENTITLEMENTS_GENERIC_LEDGER_ENABLED").as_deref() == Some("true")
}

type DownloadSender = mpsc::Sender<Result<Vec<u8>, std::io::Error>>;

async fn prepare_download(
    pool: &PgPool,
    config: &ExportConfig,
    session: &str,
    deadline: tokio::time::Instant,
    entitlements_enabled: bool,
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
    bound_transaction(&mut tx, deadline).await?;
    let id = authorized_account(&mut *tx, session).await?;
    let account: Value = sqlx::query_scalar("SELECT jsonb_build_object('id',id,'email',email,'email_verified_at',email_verified_at,'status',status,'display_name',display_name,'display_name_before_mirroring',display_name_before_mirroring,'locale',locale,'mail_locale',mail_locale,'character_profiles_hidden',character_profiles_hidden,'journal_opted_out',journal_opted_out,'login_mfa_required',login_mfa_required,'public_account_association',public_account_association,'public_status_visible',public_status_visible,'created_at',created_at,'updated_at',updated_at) FROM accounts WHERE id=$1")
        .bind(id).fetch_one(&mut *tx).await.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let (sender, receiver) = mpsc::channel(1);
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
                let single_row = key == "ticket_screenshots";
                if !send_records(&mut tx, &sender, id, &format!(",\"{key}\":["), query, single_row).await? {
                    return Ok(());
                }
            }
            if entitlements_enabled && !send_entitlements(&mut tx, &sender, id).await? {
                return Ok(());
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
    Ok(axum::body::Body::from_stream(download_chunks(
        receiver, status_rx,
    )))
}

async fn send_entitlements(
    tx: &mut PgConnection,
    sender: &DownloadSender,
    owner: Uuid,
) -> Result<bool, sqlx::Error> {
    let schema = records::entitlement_schema(tx).await?;
    for (prefix, query) in records::ENTITLEMENTS {
        let query = query.replace("{ledger_schema}", &schema);
        if !send_records(tx, sender, owner, prefix, &query, false).await? {
            return Ok(false);
        }
    }
    Ok(sender.send(Ok(b"}".to_vec())).await.is_ok())
}

async fn send_records(
    tx: &mut PgConnection,
    sender: &DownloadSender,
    owner: Uuid,
    prefix: &str,
    query: &str,
    single_row: bool,
) -> Result<bool, sqlx::Error> {
    if sender.send(Ok(prefix.as_bytes().to_vec())).await.is_err() {
        return Ok(false);
    }
    // A server cursor bounds both PostgreSQL and application-side batches.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DECLARE export_rows NO SCROLL CURSOR FOR {query}"
    )))
    .bind(owner)
    .execute(&mut *tx)
    .await?;
    let (batch_size, fetch) = if single_row {
        (1, "FETCH FORWARD 1 FROM export_rows")
    } else {
        (64, "FETCH FORWARD 64 FROM export_rows")
    };
    let mut first = true;
    loop {
        let rows: Vec<Value> = sqlx::query_scalar(fetch).fetch_all(&mut *tx).await?;
        let done = rows.len() < batch_size;
        for row in rows {
            let chunk = format!("{}{row}", if first { "" } else { "," });
            first = false;
            if sender.send(Ok(chunk.into_bytes())).await.is_err() {
                return Ok(false);
            }
        }
        if done {
            break;
        }
    }
    sqlx::query("CLOSE export_rows").execute(&mut *tx).await?;
    Ok(sender.send(Ok(b"]".to_vec())).await.is_ok())
}

fn download_chunks(
    receiver: tokio::sync::mpsc::Receiver<Result<Vec<u8>, std::io::Error>>,
    status_rx: tokio::sync::oneshot::Receiver<bool>,
) -> impl futures_util::Stream<Item = Result<Vec<u8>, std::io::Error>> {
    futures_util::stream::unfold(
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
    )
}

/// Whether this browser session can reach the owner’s export confirmation.
pub async fn browser_link_available(
    pool: &PgPool,
    session: &str,
    account: Uuid,
    password_confirmation: bool,
) -> bool {
    if validate_request(&ExportConfig { enabled: true }, session).is_err() {
        return false;
    }
    session_access(pool, session)
        .await
        .is_ok_and(|(owner, confirmed)| owner == account && (confirmed || password_confirmation))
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
    sqlx::query_as("SELECT a.id, COALESCE(s.sudo_until > statement_timestamp(), false) FROM web_sessions s JOIN accounts a ON a.id=s.account_id WHERE s.id_hash=$1 AND s.idle_expires_at>statement_timestamp() AND s.absolute_expires_at>statement_timestamp() AND a.status='active' AND a.email_verified_at IS NOT NULL")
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

/// An active account with a live session can be sent to password confirmation.
pub async fn needs_password_confirmation(
    pool: &PgPool,
    config: &ExportConfig,
    session: &str,
) -> Result<bool, StatusCode> {
    validate_request(config, session)?;
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM web_sessions s JOIN accounts a ON a.id=s.account_id
         WHERE s.id_hash=$1 AND s.idle_expires_at>now() AND s.absolute_expires_at>now()
           AND a.status='active' AND a.email_verified_at IS NOT NULL
           AND (s.sudo_until IS NULL OR s.sudo_until<=now()))",
    )
    .bind(Sha256::digest(session.as_bytes()).to_vec())
    .fetch_one(pool)
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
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
