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
    sqlx::query("SET LOCAL statement_timeout = '1500ms'")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

async fn schema(db: &PgPool) -> Result<bool, sqlx::Error> {
    let mut tx = probe_transaction(db).await?;
    let applied: Vec<(i64, Vec<u8>, bool)> =
        sqlx::query_as("SELECT version, checksum, success FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&mut *tx)
            .await?;
    let expected = oteryn_db::MIGRATOR
        .iter()
        .filter(|migration| !migration.migration_type.is_down_migration())
        .map(|migration| (migration.version, migration.checksum.as_ref(), true));
    let matches = applied
        .iter()
        .map(|(version, checksum, success)| (*version, checksum.as_slice(), *success))
        .eq(expected);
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
    let configured = (1..=600).contains(&admission.requests_per_minute)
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
            if issuer_schema(&db).await.is_err() || signer.release_ready().await.is_err() {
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

async fn issuer_schema(db: &PgPool) -> Result<(), sqlx::Error> {
    let mut tx = probe_transaction(db).await?;
    sqlx::query(
        "SELECT 1 FROM native_admissions, native_admission_budgets, game_login_tickets,
                       account_character_feed, game_channels, native_runtime_status_reports,
                       native_assignment_epoch_locks, native_scope_assignments LIMIT 0",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

fn ready_status(ready: bool) -> StatusCode {
    if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}
