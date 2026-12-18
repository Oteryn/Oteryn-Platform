use crate::{
    analytics::IngestAvailability,
    audit_evidence::EXPORT_MINUTE_QUOTA,
    control::controls::{STEP_UP_RATE_LIMIT, STEP_UP_RATE_POLICY, STEP_UP_RATE_WINDOW_SECONDS},
    downloads::PUBLICATION_MINUTE_QUOTA,
    rbac::Permission,
    staff_quotas, web,
};
use askama::Template;
use axum::{
    Extension, Router,
    extract::{RawQuery, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use oteryn_web::ratelimit::NamedPolicy;
use serde::Deserialize;
use sqlx::{PgConnection, PgPool};
use std::{future::Future, pin::Pin, time::Duration};
use tokio::time::Instant;

type Rows = Vec<Vec<String>>;
/// Presence of the private mTLS listener, reported after successful startup.
#[derive(Clone, Copy, Debug)]
pub struct InternalListenerRunning(pub bool);

/// Whether the shared internal routing registry accepted its identity configuration.
#[derive(Clone, Copy, Debug)]
pub struct InternalRoutingAccepted(pub bool);

/// Availability of an export with its required password-confirmation route.
#[derive(Clone, Copy, Debug)]
pub struct AccountExportReachable(pub bool);

/// Whether the staff player panel, and so its rolling quotas, is mounted.
#[derive(Clone, Copy)]
struct PlayersQuotas(bool);

type ReadResult = Result<Response, StatusCode>;

pub fn configured_router(pool: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    operations_router(pool, IngestAvailability::configured()?, &|key| {
        std::env::var(key).ok()
    })
}

fn operations_router(
    pool: PgPool,
    ingest: IngestAvailability,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Router, Box<dyn std::error::Error>> {
    let stats = Router::new()
        .route("/admin/operations/statistics", get(statistics))
        .layer(Extension(StatisticsSlots::new()));
    let limits = Router::new()
        .route("/admin/operations/rate-limits", get(rate_limits))
        .route("/admin/operations/rate-limits.csv", get(rate_export))
        .layer(Extension(PlayersQuotas(
            lookup("OTERYN_ADMIN_PLAYERS").as_deref() == Some("true"),
        )));
    let flags = Router::new()
        .route("/admin/operations/flags", get(effective_flags))
        .layer(Extension(ingest));
    let health = Router::new().route("/admin/operations/health", get(system_health));
    let mut routes = Router::new();
    for (router, permission) in [
        (stats, Permission::AdminAnalyticsView),
        (limits, Permission::ViewRateLimits),
        (flags, Permission::ViewEffectiveFlags),
        (health, Permission::ViewPlatformHealth),
    ] {
        routes = routes.merge(web::configured_guard_from(
            router.with_state(pool.clone()),
            pool.clone(),
            permission,
            lookup,
        )?);
    }
    Ok(routes)
}

#[derive(Template)]
#[template(path = "page.html", config = "src/operations/askama.toml")]
struct Page {
    lang: &'static str,
    title: &'static str,
    columns: &'static [&'static str],
    rows: Rows,
    note: &'static str,
    days: Option<u8>,
    export: bool,
    incidents: Rows,
    refreshed_at: Option<String>,
}

impl Page {
    fn new(
        lang: &'static str,
        title: &'static str,
        columns: &'static [&'static str],
        rows: Rows,
    ) -> Self {
        Self {
            lang,
            title,
            columns,
            rows,
            note: "",
            days: None,
            export: false,
            incidents: vec![],
            refreshed_at: None,
        }
    }

    fn text(&self, key: &str) -> String {
        oteryn_ui::text(self.lang, key)
    }

    fn response(&self) -> ReadResult {
        let html = self.render().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        Ok(([(header::CACHE_CONTROL, "no-store")], Html(html)).into_response())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Range {
    days: u8,
}

fn range(raw: Option<&str>) -> Result<u8, StatusCode> {
    let Some(raw) = raw.filter(|query| !query.is_empty()) else {
        return Ok(7);
    };
    serde_urlencoded::from_str::<Range>(raw)
        .ok()
        .map(|range| range.days)
        .filter(|days| (1..=30).contains(days))
        .ok_or(StatusCode::BAD_REQUEST)
}

fn no_query(raw: Option<&str>) -> Result<(), StatusCode> {
    if raw.is_some_and(|query| !query.is_empty()) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(())
}

const READ_BUDGET: Duration = Duration::from_millis(2500);
const HTTP_BUDGET: Duration = Duration::from_secs(3);

async fn bounded<T>(
    pool: &PgPool,
    read: impl for<'a> FnOnce(
        &'a mut PgConnection,
    ) -> Pin<Box<dyn Future<Output = Result<T, sqlx::Error>> + Send + 'a>>,
) -> Result<T, StatusCode> {
    let start = Instant::now();
    tokio::time::timeout_at(start + HTTP_BUDGET, async {
        let mut tx = read_transaction(pool, start + READ_BUDGET).await?;
        let result = read(&mut tx).await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(result)
    })
    .await
    .ok()
    .and_then(Result::ok)
    .ok_or(StatusCode::SERVICE_UNAVAILABLE)
}

async fn read_transaction(
    pool: &PgPool,
    deadline: Instant,
) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    read_statement_timeout(&mut tx, deadline).await?;
    sqlx::query("SET TRANSACTION READ ONLY")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

async fn read_statement_timeout(
    connection: &mut PgConnection,
    deadline: Instant,
) -> Result<(), sqlx::Error> {
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .as_millis();
    if remaining == 0 {
        return Err(sqlx::Error::PoolTimedOut);
    }
    sqlx::query("SELECT set_config('statement_timeout', $1, true)")
        .bind(format!("{remaining}ms"))
        .execute(connection)
        .await?;
    Ok(())
}

#[derive(Clone)]
struct StatisticsSlots(std::sync::Arc<tokio::sync::Semaphore>);

impl StatisticsSlots {
    fn new() -> Self {
        Self(std::sync::Arc::new(tokio::sync::Semaphore::new(2)))
    }
}

const STATISTICS_SQL: &str =
        "WITH bounds AS (
            SELECT (statement_timestamp() AT TIME ZONE 'UTC')::date AS today
         ), dates AS (
            SELECT today - n AS day FROM bounds, generate_series(0, $1::int - 1) AS n
         ), registrations AS (
            SELECT (created_at AT TIME ZONE 'UTC')::date AS day, count(*) AS total
            FROM accounts
            WHERE created_at >= (((statement_timestamp() AT TIME ZONE 'UTC')::date - ($1::int - 1))::timestamp AT TIME ZONE 'UTC')
              AND created_at <= statement_timestamp()
            GROUP BY 1
         ), logins AS (
            SELECT (created_at AT TIME ZONE 'UTC')::date AS day, count(*) AS total
            FROM security_events
            WHERE kind = 'login_succeeded'
              AND created_at >= (((statement_timestamp() AT TIME ZONE 'UTC')::date - ($1::int - 1))::timestamp AT TIME ZONE 'UTC')
              AND created_at <= statement_timestamp()
            GROUP BY 1
         )
         SELECT dates.day, coalesce(registrations.total, 0) AS registrations,
              coalesce(logins.total, 0) AS logins
         FROM dates LEFT JOIN registrations USING(day) LEFT JOIN logins USING(day)
         ORDER BY dates.day DESC";

/// Periodically rebuild the small UTC dashboard snapshot outside request handling.
#[derive(Debug)]
pub struct StatisticsRefresh {
    pub pool: PgPool,
}

impl oteryn_db::outbox::Cleanup for StatisticsRefresh {
    fn clean(&self) -> oteryn_db::outbox::CleanupFuture<'_> {
        Box::pin(async move {
            refresh_statistics(&self.pool)
                .await
                .map_err(|error| error.to_string())
        })
    }
}

async fn refresh_statistics(pool: &PgPool) -> Result<(), sqlx::Error> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut tx = pool.begin().await?;
    read_statement_timeout(&mut tx, deadline).await?;
    // Compare timestamps so an older refresh cannot replace a newer snapshot.
    let statement = format!(
        "WITH totals AS ({STATISTICS_SQL})
         INSERT INTO operations_daily_statistics(day, registrations, logins, refreshed_at)
         SELECT day, registrations, logins, statement_timestamp() FROM totals
         ON CONFLICT (day) DO UPDATE SET
             registrations = excluded.registrations, logins = excluded.logins,
             refreshed_at = excluded.refreshed_at
         WHERE operations_daily_statistics.refreshed_at < excluded.refreshed_at"
    );
    sqlx::query(sqlx::AssertSqlSafe(statement))
        .bind(30_i32)
        .execute(&mut *tx)
        .await?;
    read_statement_timeout(&mut tx, deadline).await?;
    sqlx::query(
        "DELETE FROM operations_daily_statistics
         WHERE day < (transaction_timestamp() AT TIME ZONE 'UTC')::date - 30",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

async fn statistics(
    State(pool): State<PgPool>,
    Extension(slots): Extension<StatisticsSlots>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    chrome: Option<Extension<oteryn_ui::Chrome>>,
) -> ReadResult {
    let days = range(raw.as_deref())?;
    let _permit = slots
        .0
        .try_acquire()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let rows = bounded(&pool, |connection| {
        Box::pin(
            sqlx::query_as::<_, (String, Option<i64>, Option<i64>, Option<String>)>(
                "WITH dates AS (
                     SELECT (statement_timestamp() AT TIME ZONE 'UTC')::date - n AS day
                     FROM generate_series(0, $1::int - 1) AS n
                 )
                 SELECT to_char(dates.day, 'YYYY-MM-DD'), registrations, logins,
                        to_char(refreshed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')
                 FROM dates LEFT JOIN operations_daily_statistics USING (day)
                 ORDER BY dates.day DESC",
            )
            .bind(i32::from(days))
            .fetch_all(connection),
        )
    })
    .await?;
    let refreshed_at = rows.iter().find_map(|(_, _, _, updated)| updated.clone());
    let lang = web::page_language(&headers, chrome.as_deref());
    let unavailable = oteryn_ui::text(lang, "ops-unavailable");
    let mut page = Page::new(
        lang,
        "ops-statistics",
        &["ops-date", "ops-registrations", "ops-logins"],
        rows.into_iter()
            .map(
                |(day, registrations, logins, _)| match (registrations, logins) {
                    (Some(registrations), Some(logins)) => {
                        vec![day, registrations.to_string(), logins.to_string()]
                    }
                    _ => vec![day, unavailable.clone(), unavailable.clone()],
                },
            )
            .collect(),
    );
    page.days = Some(days);
    page.refreshed_at = refreshed_at;
    if page.refreshed_at.is_none() {
        page.note = "ops-statistics-unavailable";
    }
    page.response()
}

async fn rate_rows(pool: &PgPool, players_enabled: bool) -> Result<Rows, StatusCode> {
    const REGISTRATION_ATTEMPT: &str = "identity-registration-attempt";
    const REGISTRATION_CHALLENGE: &str = "identity-registration-challenge";
    // The registration policy has never allowed more than five charges.
    const LEGACY_REGISTRATION_MAX_LIMIT: i64 = 5;
    let registration = bounded(pool, |connection| {
        Box::pin(async {
            Ok(oteryn_identity::abuse::policy::read(connection)
                .await?
                .values)
        })
    })
    .await?;
    let identity = [
        ("identity-consent-mutation", 10, 60),
        (
            REGISTRATION_ATTEMPT,
            i64::from(registration.attempt_limit),
            i64::from(registration.rate_window_seconds),
        ),
        (
            REGISTRATION_CHALLENGE,
            i64::from(registration.challenge_limit),
            i64::from(registration.rate_window_seconds),
        ),
    ];
    let staff = [
        PUBLICATION_MINUTE_QUOTA,
        EXPORT_MINUTE_QUOTA,
        web::EDITORIAL_MEDIA_UPLOAD_QUOTA,
        staff_quotas::INCIDENT_READ,
        staff_quotas::INCIDENT_CHANGE,
        staff_quotas::STATUS_PUBLICATION,
        staff_quotas::CHARACTER_CASE_WRITE,
        staff_quotas::MAIL_OUTBOX_READ,
        staff_quotas::MAIL_OUTBOX_CHANGE,
        staff_quotas::MAIL_OUTBOX_BATCH,
        staff_quotas::OPERATIONAL_MAIL_PREVIEW,
        staff_quotas::OPERATIONAL_MAIL_REVIEW,
        // Enforced by community's worlds::uptime module.
        ("world-incident-change", 30),
    ]
    .map(|(name, limit)| (name, limit, 60));
    // Fixed one-minute policies enforced by collection PvP, weekly notes and hunting places.
    let player = [
        ("collection-pvp-action", 60, 60),
        ("journal-weekly-note-save", 30, 60),
        ("journal-weekly-note-export", 10, 60),
        ("atlas-hunting-places-read", 30, 60),
        ("atlas-hunting-places-participation", 10, 60),
    ];
    let mut policies: Vec<_> = NamedPolicy::ALL
        .iter()
        .map(|policy| (policy.name(), policy.limit(), policy.window_seconds()))
        .chain(identity)
        .chain(staff)
        .chain(player)
        .chain([staff_quotas::STAFF_INVITATION_ISSUANCE])
        .chain([(
            STEP_UP_RATE_POLICY,
            i64::from(STEP_UP_RATE_LIMIT),
            STEP_UP_RATE_WINDOW_SECONDS,
        )])
        .collect();
    if players_enabled {
        policies.extend(
            [staff_quotas::PLAYER_SEARCH, staff_quotas::PLAYER_CONTACT].map(|(name, limit)| {
                (
                    name,
                    i64::from(limit),
                    i64::from(oteryn_db::ingest_budget::WINDOW_SECONDS),
                )
            }),
        );
    }
    policies.sort_unstable_by_key(|policy| policy.0);
    let names: Vec<_> = policies.iter().map(|policy| policy.0).collect();
    // Legacy registration counters have no recorded threshold and the policy can
    // change. A legacy count above the historical maximum still proves a denial.
    let legacy_thresholds: Vec<_> = policies
        .iter()
        .map(|(name, limit, _)| match *name {
            REGISTRATION_ATTEMPT | REGISTRATION_CHALLENGE => LEGACY_REGISTRATION_MAX_LIMIT,
            _ => *limit,
        })
        .collect();
    // Web counters saturate at limit + 1. Each saturated window proves at least
    // one denied key charge, but cannot tell us how many later charges it denied.
    // The shared step-up limiter retains only the latest window per staff account.
    let counts = bounded(pool, |connection| {
        Box::pin(
            sqlx::query_scalar::<_, i64>(
                "SELECT CASE WHEN p.name = $3 THEN (
             SELECT count(*) FROM admin_control_step_up_attempts
             WHERE attempts > p.legacy_threshold
               AND window_start BETWEEN extract(epoch FROM statement_timestamp())::bigint - 3600
                                    AND extract(epoch FROM statement_timestamp())::bigint
           ) ELSE count(r.limiter_name) END
         FROM unnest($1::text[], $2::bigint[]) WITH ORDINALITY AS p(name, legacy_threshold, ord)
         LEFT JOIN web_rate_limits r ON p.name <> $3 AND r.limiter_name = p.name
           AND (r.denied OR (r.limit_threshold IS NULL AND r.count > p.legacy_threshold))
           AND r.window_start >= statement_timestamp() - interval '1 hour'
           AND r.window_start <= statement_timestamp()
         GROUP BY p.ord, p.name, p.legacy_threshold ORDER BY p.ord",
            )
            .bind(names)
            .bind(legacy_thresholds)
            .bind(STEP_UP_RATE_POLICY)
            .fetch_all(connection),
        )
    })
    .await?;
    Ok(policies
        .iter()
        .zip(counts)
        .map(|((name, limit, window_seconds), count)| {
            vec![
                (*name).to_owned(),
                limit.to_string(),
                window_seconds.to_string(),
                count.to_string(),
            ]
        })
        .collect())
}

async fn rate_limits(
    State(pool): State<PgPool>,
    Extension(PlayersQuotas(players_enabled)): Extension<PlayersQuotas>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    chrome: Option<Extension<oteryn_ui::Chrome>>,
) -> ReadResult {
    no_query(raw.as_deref())?;
    let mut page = Page::new(
        web::page_language(&headers, chrome.as_deref()),
        "ops-rate-limits",
        &["ops-policy", "ops-limit", "ops-window", "ops-saturated"],
        rate_rows(&pool, players_enabled).await?,
    );
    page.note = "ops-rate-note";
    page.export = true;
    page.response()
}

async fn rate_export(
    State(pool): State<PgPool>,
    Extension(PlayersQuotas(players_enabled)): Extension<PlayersQuotas>,
    RawQuery(raw): RawQuery,
) -> ReadResult {
    no_query(raw.as_deref())?;
    let mut csv = String::from("policy,limit,window_seconds,saturated_key_windows_last_hour\r\n");
    for row in rate_rows(&pool, players_enabled).await? {
        // Policy names are static identifiers. All other columns are integers.
        csv.push_str(&row.join(","));
        csv.push_str("\r\n");
    }
    Ok((
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"rate-limits.csv\"",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        csv,
    )
        .into_response())
}

const BOOLEAN_FLAGS: &[&str] = &[
    "OTERYN_ACCOUNT_EXPORT_ENABLED",
    "OTERYN_ADMIN_ANALYTICS_INGEST",
    "OTERYN_ADMIN_ANALYTICS_PRESENT",
    "OTERYN_ADMIN_CONSOLE",
    "OTERYN_ADMIN_PANEL",
    "OTERYN_ADMIN_PLAYERS",
    "OTERYN_BAZAAR_MODERATION",
    "OTERYN_DOWNLOADS_ENABLED",
];

fn flag_rows(enabled: impl Fn(&str) -> bool) -> Rows {
    BOOLEAN_FLAGS
        .iter()
        .map(|name| vec![(*name).into(), enabled(name).to_string()])
        .collect()
}

async fn effective_flags(
    Extension(ingest): Extension<IngestAvailability>,
    listener: Option<Extension<InternalListenerRunning>>,
    routing: Option<Extension<InternalRoutingAccepted>>,
    export: Option<Extension<AccountExportReachable>>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    chrome: Option<Extension<oteryn_ui::Chrome>>,
) -> ReadResult {
    no_query(raw.as_deref())?;
    let ingest_available = ingest.0
        && matches!(listener, Some(Extension(InternalListenerRunning(true))))
        && matches!(routing, Some(Extension(InternalRoutingAccepted(true))));
    Page::new(
        web::page_language(&headers, chrome.as_deref()),
        "ops-flags",
        &["ops-name", "ops-value"],
        flag_rows(|name| match name {
            "OTERYN_ADMIN_ANALYTICS_INGEST" => ingest_available,
            "OTERYN_ACCOUNT_EXPORT_ENABLED" => {
                matches!(export, Some(Extension(AccountExportReachable(true))))
            }
            _ => std::env::var(name).as_deref() == Ok("true"),
        }),
    )
    .response()
}

async fn system_health(
    State(pool): State<PgPool>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    chrome: Option<Extension<oteryn_ui::Chrome>>,
) -> ReadResult {
    no_query(raw.as_deref())?;
    let mut page = Page::new(
        web::page_language(&headers, chrome.as_deref()),
        "ops-health",
        &["ops-component", "ops-status"],
        vec![],
    );
    page.rows
        .push(vec![page.text("ops-http"), page.text("ops-available")]);
    let (database, queue, incidents) = tokio::join!(
        bounded(&pool, |connection| Box::pin(
            sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(connection)
        )),
        bounded(&pool, |connection| {
            Box::pin(sqlx::query_as::<_, (i64, i64, bool)>(
            "SELECT count(*) FILTER (WHERE state = 'pending' AND run_after <= statement_timestamp()),
                    count(*) FILTER (WHERE state = 'running' AND leased_until <= statement_timestamp()),
                    EXISTS (SELECT 1 FROM outbox_schedule_success
                        WHERE kind = 'cleanup.rate-limits'
                          AND completed_at > statement_timestamp() - interval '5 minutes')
             FROM outbox WHERE state IN ('pending', 'running')",
        ).fetch_one(connection))
        }),
        bounded(&pool, |connection| {
            Box::pin(sqlx::query_as::<_, (String, bool)>(
            "SELECT to_char(observed AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS'), binding_conflict
             FROM (
               SELECT created_at AS observed, true AS binding_conflict FROM audit_log
               WHERE action = 'ops.playerdata_binding_conflict' AND actor IS NULL
               UNION ALL
               SELECT updated_at AS observed, false FROM outbox WHERE state = 'dead'
             ) AS incidents
             WHERE observed > statement_timestamp() - interval '7 days'
             ORDER BY observed DESC LIMIT 50",
        ).fetch_all(connection))
        }),
    );
    let database_status = page.text(if database.is_ok() {
        "ops-available"
    } else {
        "ops-unavailable"
    });
    page.rows.push(vec![page.text("ops-db"), database_status]);
    match queue {
        Ok((due, expired, worker_observed)) => {
            let worker_status = page.text(if worker_observed {
                "ops-worker-observed"
            } else {
                "ops-worker-unconfirmed"
            });
            page.rows.push(vec![page.text("ops-worker"), worker_status]);
            for (label, value) in [("ops-due", due), ("ops-leases", expired)] {
                page.rows.push(vec![page.text(label), value.to_string()]);
            }
        }
        Err(_) => page
            .rows
            .push(vec![page.text("ops-worker"), page.text("ops-unavailable")]),
    }
    match incidents {
        Ok(incidents) => {
            page.incidents = incidents
                .into_iter()
                .map(|(at, binding_conflict)| {
                    let label = if binding_conflict {
                        "ops-binding-conflict"
                    } else {
                        "ops-dead-job"
                    };
                    vec![at, page.text(label)]
                })
                .collect()
        }
        Err(_) => page.note = "ops-incidents-unavailable",
    }
    page.response()
}

#[cfg(test)]
mod tests;
