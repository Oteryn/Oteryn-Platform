//! Read-only rollout checks. Public liveness and the Game API keep their contracts.
use axum::{
    Router,
    http::{HeaderMap, StatusCode},
    routing::get,
};
use oteryn_gameauth::admission::{AdmissionConfig, GrantSigner, Handles, Issuance, ServiceTokens};
use sqlx::{PgPool, Postgres, Transaction};
use std::{sync::Arc, time::Duration};

const BUDGET: Duration = Duration::from_secs(2);

pub async fn command(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let ready = match args {
        [role] if role == "gateway" => crate::gateway::check_release().await?,
        [role] if role == "serve" => serve(false).await?,
        [role, option] if role == "serve" && option == "--require-signup" => serve(true).await?,
        [role, started] if role == "worker" => {
            // Docker StartedAt is RFC3339. Do not interpret Postgres special values
            // (such as infinity or epoch) or accept a missing incarnation bound.
            let started = time::OffsetDateTime::parse(
                started,
                &time::format_description::well_known::Rfc3339,
            )
            .map_err(|_| "invalid worker start timestamp")?;
            let db = pool()?;
            tokio::time::timeout(BUDGET, worker_progress(&db, Some(started))).await??
        }
        _ => {
            return Err(
                "usage: oteryn-portal check-readiness serve [--require-signup] | gateway | worker <started-at>".into(),
            );
        }
    };
    if !ready {
        return Err("release dependency is not ready".into());
    }
    Ok(())
}

async fn serve(require_signup: bool) -> Result<bool, Box<dyn std::error::Error>> {
    let db = pool()?;
    if require_signup {
        if !crate::registration_delivery::ready() {
            return Err("registration delivery is not configured".into());
        }
        if !oteryn_identity::login::enabled() {
            return Err("browser login is not configured".into());
        }
    }
    Ok(tokio::time::timeout(BUDGET, schema(&db)).await??)
}

fn pool() -> Result<PgPool, Box<dyn std::error::Error>> {
    let config = oteryn_core::Config::from_env()?;
    Ok(oteryn_web::session::configured_pool(config.database_url())?)
}

async fn probe_transaction(db: &PgPool) -> Result<Transaction<'_, Postgres>, sqlx::Error> {
    let mut tx = db.begin().await?;
    sqlx::query("SET TRANSACTION READ ONLY")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL statement_timeout = '1500ms'")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

async fn schema(db: &PgPool) -> Result<bool, sqlx::Error> {
    let mut tx = probe_transaction(db).await?;
    let matches = ledger(&mut tx).await?.exit() == 0;
    // A valid migration ledger cannot prove the relations still exist and are
    // readable by the service role. Probe core relations without scanning rows.
    sqlx::query(
        "SELECT accounts.id, web_sessions.id_hash, editorial_pages.page_id,
                registration_work.token_hash, outbox.state, portal_worker_heartbeat.seen_at
         FROM accounts, web_sessions, editorial_pages, registration_work,
              outbox, portal_worker_heartbeat LIMIT 0",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(matches)
}

async fn worker_progress(
    db: &PgPool,
    started: Option<time::OffsetDateTime>,
) -> Result<bool, sqlx::Error> {
    let mut tx = probe_transaction(db).await?;
    let ready = sqlx::query_scalar(
        "SELECT coalesce((
             SELECT seen_at >= coalesce($1, '-infinity'::timestamptz)
                AND seen_at BETWEEN clock_timestamp() - interval '60 seconds' AND clock_timestamp()
             FROM portal_worker_heartbeat WHERE singleton
         ), false)",
    )
    .bind(started)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(ready)
}

pub fn worker_route(db: PgPool) -> Router {
    Router::new().route(
        "/release/worker",
        get(move || async move {
            ready_status(matches!(
                tokio::time::timeout(BUDGET, worker_progress(&db, None)).await,
                Ok(Ok(true))
            ))
        }),
    )
}

pub(crate) async fn gateway(
    issuer: &oteryn_gateway::issuer::IssuerClient,
    enabled: bool,
    protocol3: bool,
) -> bool {
    !enabled
        || tokio::time::timeout(BUDGET, issuer.release_ready(protocol3))
            .await
            .unwrap_or(false)
}

pub fn issuer_routes(
    db: PgPool,
    issuance: &Issuance,
    projection: &oteryn_characters::lcfa::Settings,
    admission: &AdmissionConfig,
) -> Router {
    let mut router = Router::new();
    if !admission.enabled {
        return router;
    }
    let configured = admission.budget_in_range()
        && issuance.permitted()
        && issuance.runtime.enabled
        && !issuance.runtime.peers.is_empty()
        && projection.enabled
        && !projection.source_authority.is_empty();
    let signer = issuance.signer.clone().filter(|_| configured);
    let protocol2_db = db.clone();
    let protocol2_signer = signer.clone();
    let tokens = admission.tokens.clone();
    let protocol2_tokens = tokens.clone();
    router = router.route(
        "/release/health",
        get(move |headers: HeaderMap| async move {
            issuer(
                protocol2_db,
                protocol2_signer,
                None,
                protocol2_tokens,
                headers,
            )
            .await
        }),
    );
    if let Some(protocol3) = &admission.protocol3 {
        let recovery_signer = match protocol3.handles {
            Handles::Off
            | Handles::On {
                require_device_binding: true,
                devices_enabled: false,
                ..
            } => None,
            Handles::On { .. } => Some(
                admission
                    .recovery
                    .as_ref()
                    .and_then(|issuer| issuer.signer.clone()),
            ),
            Handles::Invalid => Some(None),
        };
        router = router.route(
            "/release-protocol3/health",
            get(move |headers: HeaderMap| async move {
                issuer(db, signer, recovery_signer, tokens, headers).await
            }),
        );
    }
    router
}

async fn issuer(
    db: PgPool,
    signer: Option<Arc<dyn GrantSigner>>,
    recovery: Option<Option<Arc<dyn GrantSigner>>>,
    tokens: Option<ServiceTokens>,
    headers: HeaderMap,
) -> StatusCode {
    let Some(tokens) = tokens else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    if !tokens.authenticates(&headers) {
        return StatusCode::UNAUTHORIZED;
    }
    ready_status(
        tokio::time::timeout(BUDGET, async {
            let Some(signer) = signer else {
                return false;
            };
            if issuer_schema(&db, recovery.is_some()).await.is_err()
                || signer.release_ready().await.is_err()
            {
                return false;
            }
            match recovery {
                None => true,
                Some(Some(signer)) => signer.release_ready().await.is_ok(),
                Some(None) => false,
            }
        })
        .await
        .unwrap_or(false),
    )
}

async fn issuer_schema(db: &PgPool, recovery: bool) -> Result<(), sqlx::Error> {
    let mut tx = probe_transaction(db).await?;
    sqlx::query(
        "SELECT 1 FROM native_admissions, native_admission_budgets, game_login_tickets,
                       account_character_feed, game_channels, native_runtime_status_reports,
                       native_assignment_epoch_locks, native_scope_assignments LIMIT 0",
    )
    .execute(&mut *tx)
    .await?;
    // Both login versions share attempt IDs with recovery and advance play generation.
    sqlx::query(
        "SELECT 1 FROM accounts, account_characters, native_recoveries,
                       native_play_generations, native_recovery_handles LIMIT 0",
    )
    .execute(&mut *tx)
    .await?;
    if recovery {
        sqlx::query("SELECT 1 FROM native_recovery_locators, device_sessions LIMIT 0")
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

fn ready_status(ready: bool) -> StatusCode {
    if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

#[derive(Debug, Default, PartialEq)]
struct Ledger {
    installed: usize,
    pending: usize,
    dirty: usize,
    unknown: usize,
    checksum: usize,
    malformed: bool,
}

impl Ledger {
    fn exit(&self) -> u8 {
        if self.malformed || self.dirty + self.unknown + self.checksum > 0 {
            1
        } else if self.pending > 0 {
            3
        } else {
            0
        }
    }
}

async fn ledger(tx: &mut Transaction<'_, Postgres>) -> Result<Ledger, sqlx::Error> {
    let mut expected: std::collections::BTreeMap<i64, &[u8]> = oteryn_db::MIGRATOR
        .iter()
        .filter(|m| !m.migration_type.is_down_migration())
        .map(|m| (m.version, m.checksum.as_ref()))
        .collect();
    let mut report = Ledger::default();
    let limit = expected.len() + 1;
    if sqlx::query_scalar::<_, bool>("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
        .fetch_one(&mut **tx)
        .await?
    {
        // One surplus row proves drift. Bound even a malformed checksum on the server.
        let applied: Vec<(i64, Vec<u8>, bool)> = sqlx::query_as(
            "SELECT version, substring(checksum from 1 for 49), success
             FROM _sqlx_migrations ORDER BY version LIMIT $1",
        )
        .bind(limit as i64)
        .fetch_all(&mut **tx)
        .await?;
        report.malformed = applied.len() == limit;
        let mut previous = None;
        for (version, checksum, success) in applied {
            report.malformed |= previous == Some(version) || version <= 0;
            previous = Some(version);
            report.dirty += usize::from(!success);
            match expected.remove(&version) {
                None => report.unknown += 1,
                Some(bytes) if bytes != checksum => report.checksum += 1,
                Some(_) => report.installed += usize::from(success),
            }
        }
    }
    report.pending = expected.len();
    Ok(report)
}

async fn inspect(db: &PgPool) -> Result<Ledger, sqlx::Error> {
    let mut tx = probe_transaction(db).await?;
    let report = ledger(&mut tx).await?;
    tx.commit().await?;
    Ok(report)
}

pub async fn migration_status() -> std::process::ExitCode {
    let Ok(db) = pool() else {
        eprintln!(
            "check OTERYN_DATABASE_URL OTERYN_DATABASE_MAX_CONNECTIONS OTERYN_ENV OTERYN_BIND OTERYN_TEST_SERVER_NOTICE"
        );
        return std::process::ExitCode::FAILURE;
    };
    let Ok(Ok(report)) = tokio::time::timeout(BUDGET, inspect(&db)).await else {
        eprintln!("migration ledger unavailable");
        return std::process::ExitCode::FAILURE;
    };
    println!(
        "installed={} pending={} dirty={} unknown={} checksum_mismatch={} malformed={}",
        report.installed,
        report.pending,
        report.dirty,
        report.unknown,
        report.checksum,
        report.malformed
    );
    report.exit().into()
}

#[test]
fn ledger_exit_distinguishes_pending_and_drift() {
    let mut ledger = Ledger::default();
    assert_eq!(ledger.exit(), 0);
    ledger.pending = 1;
    assert_eq!(ledger.exit(), 3);
    ledger.unknown = 1;
    assert_eq!(ledger.exit(), 1);
}

#[tokio::test]
async fn postgres_migration_status_is_read_only_and_bounded()
-> Result<(), Box<dyn std::error::Error>> {
    let db = crate::worker::tests::Database::new()
        .await?
        .ok_or("PostgreSQL required")?;
    let (first, second) = tokio::try_join!(inspect(&db.pool), inspect(&db.pool))?;
    assert_eq!(first.exit(), 0);
    assert_eq!(first, second);
    sqlx::query(
        "DELETE FROM _sqlx_migrations WHERE version=(SELECT max(version) FROM _sqlx_migrations)",
    )
    .execute(&db.pool)
    .await?;
    assert_eq!(inspect(&db.pool).await?.exit(), 3);
    sqlx::query("UPDATE _sqlx_migrations SET success=false,checksum='x'::bytea WHERE version=(SELECT min(version) FROM _sqlx_migrations)").execute(&db.pool).await?;
    sqlx::query("UPDATE _sqlx_migrations SET version=-1 WHERE version=(SELECT max(version) FROM _sqlx_migrations)").execute(&db.pool).await?;
    let report = inspect(&db.pool).await?;
    assert_eq!(
        (report.exit(), report.dirty, report.checksum, report.unknown),
        (1, 1, 1, 1)
    );
    assert_eq!(inspect(&db.pool).await?, report);
    let mut lock = db.pool.begin().await?;
    sqlx::query("LOCK TABLE _sqlx_migrations IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await?;
    assert!(
        tokio::time::timeout(BUDGET, inspect(&db.pool))
            .await?
            .is_err()
    );
    lock.rollback().await?;
    assert_eq!(inspect(&db.pool).await?, report);
    db.close().await
}
