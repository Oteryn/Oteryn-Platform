//! Bounds apply before account/domain/adapter locks on every browser transaction.
use std::{sync::Arc, time::Duration};

use axum::{
    extract::{Request, State},
    http::{Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use sqlx::{PgPool, Postgres, Transaction};
use tokio::{sync::Semaphore, time::Instant};

// Reserve capacity for each landing page and leave half the portal pool
// available to other modules. Match League's own concurrency limit.
pub(crate) const LEAGUE_READ_SLOTS: usize = 4;

pub(crate) struct LandingSlots {
    collection: Arc<Semaphore>,
    puzzles: Arc<Semaphore>,
    league: Arc<Semaphore>,
}

impl LandingSlots {
    pub(crate) fn new() -> Self {
        Self {
            collection: Arc::new(Semaphore::new(2)),
            puzzles: Arc::new(Semaphore::new(2)),
            league: Arc::new(Semaphore::new(LEAGUE_READ_SLOTS)),
        }
    }

    fn for_module(&self, module: Option<&str>) -> Option<&Arc<Semaphore>> {
        match module {
            Some("collection") => Some(&self.collection),
            Some("puzzles") => Some(&self.puzzles),
            Some("league") => Some(&self.league),
            _ => None,
        }
    }
}

const OPERATION_TIMEOUT: Duration = Duration::from_secs(3);
// PostgreSQL cleanup has a 250 ms budget. Allow its future to finish even
// when the HTTP deadline expired, and cancel any remaining stalled middleware.
const CLEANUP_GRACE: Duration = Duration::from_millis(500);

pub(crate) fn landing_deadline() -> Instant {
    Instant::now() + OPERATION_TIMEOUT
}

fn unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [("cache-control", "no-store")],
    )
        .into_response()
}

pub(crate) async fn begin(pool: &PgPool) -> Result<Transaction<'_, Postgres>, sqlx::Error> {
    begin_with(pool, "BEGIN").await
}

pub(crate) async fn begin_read_snapshot(
    pool: &PgPool,
) -> Result<Transaction<'_, Postgres>, sqlx::Error> {
    // PostgreSQL must set the isolation level before the budget setup's queries.
    begin_with(pool, "BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY").await
}

async fn begin_with(
    pool: &PgPool,
    statement: &'static str,
) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
    let mut tx = tokio::time::timeout(
        std::time::Duration::from_millis(250),
        pool.begin_with(statement),
    )
    .await
    .map_err(|_| sqlx::Error::PoolTimedOut)??;
    // Shared wallet and projection adapters re-arm the mutation budget. Keep
    // their timeouts within the browser caps for the rest of this transaction.
    sqlx::raw_sql(
        "SET LOCAL oteryn.mutation_lock_cap_ms = '500';
         SET LOCAL oteryn.mutation_statement_cap_ms = '2000';",
    )
    .execute(&mut *tx)
    .await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    sqlx::query(
        "SELECT CASE WHEN current_setting('server_version_num')::integer >= 170000
                THEN set_config('transaction_timeout', '3s', true) END",
    )
    .execute(&mut *tx)
    .await?;
    Ok(tx)
}
pub(crate) fn require_login(
    lang: &str,
    chrome: Option<&oteryn_ui::Chrome>,
) -> axum::response::Response {
    use axum::{
        http::StatusCode,
        response::{IntoResponse, Redirect},
    };

    if chrome.map_or_else(oteryn_identity::login::enabled, |chrome| {
        chrome.login_mounted
    }) {
        Redirect::to(&format!("/{lang}/login")).into_response()
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}

pub(crate) async fn deadline(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    // The shared landing layer owns the deadline and waits for SQL cleanup.
    if req
        .extensions()
        .get::<oteryn_web::BoundedBrowserRead>()
        .is_some()
    {
        return next.run(req).await;
    }
    use axum::response::IntoResponse;
    let purchase = crate::pass::web::purchase_language(&req);
    match tokio::time::timeout(std::time::Duration::from_secs(3), next.run(req)).await {
        Ok(response) => response,
        Err(_) => match purchase {
            Some(lang) => crate::pass::web::uncertain_purchase(
                lang,
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
            ),
            None => (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                [("cache-control", "no-store")],
            )
                .into_response(),
        },
    }
}

pub(crate) async fn operation_deadline(
    State(read_slots): State<Arc<LandingSlots>>,
    mut req: Request,
    next: Next,
) -> Response {
    let mut segments = req.uri().path().split('/').skip(1);
    let localized = segments.next().is_some_and(|lang| !lang.is_empty());
    let module = segments.next();
    if localized
        && matches!(*req.method(), Method::GET | Method::HEAD)
        && segments.clone().next().is_none()
        && let Some(slots) = read_slots.for_module(module)
    {
        let deadline = landing_deadline();
        let Ok(Ok(slot)) = tokio::time::timeout_at(deadline, slots.clone().acquire_owned()).await
        else {
            return unavailable();
        };
        req.extensions_mut()
            .insert(oteryn_web::BoundedBrowserRead(deadline));
        // The task owns admission until its bounded SQL has returned or closed
        // its connection, even if the request times out or the client leaves.
        let work = tokio::spawn(async move {
            let _slot = slot;
            if oteryn_db::check_deadline(deadline).is_err() {
                return unavailable();
            }
            tokio::time::timeout_at(deadline + CLEANUP_GRACE, next.run(req))
                .await
                .unwrap_or_else(|_| unavailable())
        });
        return match tokio::time::timeout_at(deadline, work).await {
            Ok(Ok(response)) => response,
            _ => unavailable(),
        };
    }
    let pass_publication = module == Some("admin")
        && segments.next() == Some("pass")
        && segments.next() == Some("operator")
        && segments.next().is_none();
    if localized
        && (pass_publication
            || matches!(
                module,
                Some("puzzles" | "collection" | "collection-pvp" | "pass" | "league")
            ))
    {
        deadline(req, next).await
    } else {
        next.run(req).await
    }
}

#[cfg(test)]
pub(crate) async fn assert_login_availability(
    app: axum::Router,
    path: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        Extension,
        body::Body,
        http::{Request, StatusCode, header},
    };
    use tower::ServiceExt;
    for mounted in [false, true] {
        let mut registry = oteryn_ui::Registry::default();
        registry.login = mounted;
        let lang = path.split('/').nth(1).ok_or("localized route required")?;
        let chrome = registry.chrome(lang, path, oteryn_ui::Account::Anonymous);
        let response = app
            .clone()
            .layer(Extension(chrome))
            .oneshot(Request::get(path).body(Body::empty())?)
            .await?;
        if mounted {
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            assert_eq!(
                response.headers()[header::LOCATION],
                format!("/{lang}/login")
            );
        } else {
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert!(!response.headers().contains_key(header::LOCATION));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
        routing::get,
    };
    use tower::ServiceExt;
    #[tokio::test]
    async fn outer_deadline_includes_shared_browser_middleware()
    -> Result<(), Box<dyn std::error::Error>> {
        let app = Router::new()
            .route("/{lang}/puzzles", get(|| async { StatusCode::OK }))
            .route("/{lang}/league", get(|| async { StatusCode::OK }))
            .route("/{lang}/league/standings", get(|| async { StatusCode::OK }))
            .route(
                "/{lang}/admin/pass/operator",
                get(|| async { StatusCode::OK }),
            )
            .layer(axum::middleware::from_fn(
                |request: axum::extract::Request, next: axum::middleware::Next| async {
                    // A stalled shared session/presentation dependency, outside the
                    // module router's own deadline, must still return a refusal.
                    if matches!(
                        request.uri().path(),
                        "/invalid/puzzles"
                            | "/en/league"
                            | "/en/league/standings"
                            | "/pl/admin/pass/operator"
                    ) {
                        std::future::pending::<axum::response::Response>().await
                    } else {
                        next.run(request).await
                    }
                },
            ));
        let app = crate::with_browser_deadlines(app);
        let started = std::time::Instant::now();
        let blocked = |path| -> Result<_, axum::http::Error> {
            Ok(app.clone().oneshot(Request::get(path).body(Body::empty())?))
        };
        let first = blocked("/invalid/puzzles")?;
        let second = blocked("/invalid/puzzles")?;
        let league = blocked("/en/league")?;
        let standings = blocked("/en/league/standings")?;
        let pass = blocked("/pl/admin/pass/operator")?;
        let (first, second, league, standings, pass) =
            tokio::time::timeout(std::time::Duration::from_secs(4), async {
                tokio::try_join!(first, second, league, standings, pass)
            })
            .await??;
        for response in [first, second, league, standings, pass] {
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(response.headers()["cache-control"], "no-store");
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(4));
        let healthy = app
            .oneshot(Request::get("/en/puzzles").body(Body::empty())?)
            .await?;
        assert_eq!(healthy.status(), StatusCode::OK);
        Ok(())
    }

    #[tokio::test]
    async fn pass_purchase_deadline_preserves_uncertain_response()
    -> Result<(), Box<dyn std::error::Error>> {
        use axum::body::to_bytes;
        use axum::routing::post;

        let app = crate::with_browser_deadlines(Router::new().route(
            "/{lang}/pass/{id}/buy",
            post(std::future::pending::<axum::response::Response>),
        ));
        let (pl, en) = tokio::try_join!(
            app.clone()
                .oneshot(Request::post("/pl/pass/campaign/buy").body(Body::empty())?),
            app.oneshot(Request::post("/en/pass/campaign/buy").body(Body::empty())?)
        )?;
        for (response, message) in [
            (pl, "Nie udało się potwierdzić wyniku zakupu."),
            (en, "We could not confirm the purchase outcome."),
        ] {
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(response.headers()["cache-control"], "private, no-store");
            let body = to_bytes(response.into_body(), 64 * 1024).await?;
            assert!(std::str::from_utf8(&body)?.contains(message));
        }
        Ok(())
    }

    #[tokio::test]
    async fn postgres_shared_budget_preserves_browser_timeout_caps()
    -> Result<(), Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED browser budget test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(());
        };
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await?;
        let mut tx = super::begin(&pool).await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let timeouts: (String, String, Option<String>) = sqlx::query_as(
            "SELECT current_setting('lock_timeout'), current_setting('statement_timeout'),
                    current_setting('transaction_timeout', true)",
        )
        .fetch_one(&mut *tx)
        .await?;
        assert_eq!(timeouts.0, "500ms");
        assert_eq!(timeouts.1, "2s");
        if let Some(timeout) = timeouts.2 {
            assert_eq!(timeout, "3s");
        }
        tx.rollback().await?;

        let mut tx = pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let lock_ms: i32 =
            sqlx::query_scalar("SELECT setting::int FROM pg_settings WHERE name='lock_timeout'")
                .fetch_one(&mut *tx)
                .await?;
        assert!((2_000..=3_000).contains(&lock_ms), "{lock_ms}");
        tx.rollback().await?;
        Ok(())
    }
}
