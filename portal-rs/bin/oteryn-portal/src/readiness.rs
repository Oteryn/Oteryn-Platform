//! Read-only rollout checks. Public liveness and the Game API keep their contracts.
use axum::{Router, http::StatusCode, routing::get};
use oteryn_gameauth::{
    admission::{self, GrantSigner, Handles, Issuance, Protocol3, RecoveryIssuer},
    runtime,
};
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
    if require_signup && !crate::registration_delivery::ready(db.clone()) {
        return Err("registration delivery is not configured".into());
    }
    Ok(tokio::time::timeout(BUDGET, schema(&db)).await??)
}

fn pool() -> Result<PgPool, Box<dyn std::error::Error>> {
    let config = oteryn_core::Config::from_env()?;
    Ok(oteryn_web::session::configured_pool(config.database_url())?)
}

async fn probe_transaction(
    mut tx: Transaction<'_, Postgres>,
) -> Result<Transaction<'_, Postgres>, sqlx::Error> {
    sqlx::query("SET LOCAL statement_timeout = '1500ms'")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

async fn schema(db: &PgPool) -> Result<bool, sqlx::Error> {
    let mut tx = probe_transaction(db.begin().await?).await?;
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
    let mut tx = probe_transaction(db.begin().await?).await?;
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

pub fn issuer_routes(
    db: PgPool,
    issuance: &Issuance,
    projection: &oteryn_characters::lcfa::Settings,
    protocol3: Option<&Protocol3>,
    recovery: Option<&RecoveryIssuer>,
    lookup: impl Fn(&str) -> Option<String>,
) -> Router {
    let mut router = Router::new();
    if lookup("PORTAL_NATIVE_ADMISSIONS_ENABLED").as_deref() != Some("true") {
        return router;
    }
    let budget = lookup("PORTAL_NATIVE_ADMISSION_REQUESTS_PER_MINUTE")
        .map_or(Ok(120), |raw| raw.parse::<u32>());
    let configured = lookup("PORTAL_GATEWAY_TOKEN_SHA256_FILE").is_some()
        && budget.is_ok_and(|budget| (1..=600).contains(&budget))
        && issuance.permitted()
        && issuance.runtime.enabled
        && !issuance.runtime.peers.is_empty()
        && projection.enabled
        && !projection.source_authority.is_empty();
    let signer = issuance.signer.clone().filter(|_| configured);
    let probe = IssuerProbe {
        db,
        signer,
        runtime: issuance.runtime.clone(),
        projection_authority: projection.source_authority.clone(),
        handles: None,
        recovery_signer: None,
    };
    let protocol2 = probe.clone();
    router = router.route(
        "/release/health",
        get(move || async move { protocol2.status().await }),
    );
    if let Some(protocol3) = protocol3 {
        let recovery_signer = match protocol3.handles {
            Handles::Off
            | Handles::On {
                require_device_binding: true,
                devices_enabled: false,
                ..
            } => None,
            Handles::On { .. } => Some(recovery.and_then(|issuer| issuer.signer.clone())),
            Handles::Invalid => Some(None),
        };
        let protocol3 = IssuerProbe {
            handles: Some(protocol3.handles),
            recovery_signer,
            ..probe
        };
        router = router.route(
            "/release-protocol3/health",
            get(move || async move { protocol3.status().await }),
        );
    }
    router
}

#[derive(Clone)]
struct IssuerProbe {
    db: PgPool,
    signer: Option<Arc<dyn GrantSigner>>,
    runtime: runtime::Settings,
    projection_authority: String,
    handles: Option<Handles>,
    recovery_signer: Option<Option<Arc<dyn GrantSigner>>>,
}

impl IssuerProbe {
    async fn status(&self) -> StatusCode {
        ready_status(
            tokio::time::timeout(BUDGET, async {
                let Some(signer) = &self.signer else {
                    return false;
                };
                if signer.release_ready().await.is_err() {
                    return false;
                }
                match &self.recovery_signer {
                    Some(Some(signer)) if signer.release_ready().await.is_ok() => {}
                    Some(_) => return false,
                    None => {}
                }
                self.dependencies().await.is_ok()
            })
            .await
            .unwrap_or(false),
        )
    }

    async fn dependencies(&self) -> Result<(), Box<dyn std::error::Error>> {
        // Like admission, observe reports committed while the probe waited
        // for a route lock, regardless of the issuer role's default isolation.
        let tx = self
            .db
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await?;
        let mut tx = probe_transaction(tx).await?;
        admission::check_release_database(&mut tx, self.handles).await?;
        // The issuer composes the mandatory game-access guard around NativeTickets.
        sqlx::query(
            "SELECT s.account_id, s.category, s.status, s.effective_at, s.expires_at,
                    r.sanction_id, r.account_id, r.revision, r.active, r.expires_at,
                    i.sanction_id, i.kind
             FROM sanctions s, support_sanction_revisions r, support_sanction_identities i LIMIT 0",
        )
        .execute(&mut *tx)
        .await?;
        admission::release_route_ready(
            &mut tx,
            &self.projection_authority,
            &self.runtime,
            self.handles.is_some(),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

fn ready_status(ready: bool) -> StatusCode {
    if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}
