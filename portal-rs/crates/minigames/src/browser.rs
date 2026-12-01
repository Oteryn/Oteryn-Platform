//! Bounds apply before account/domain/adapter locks on every browser transaction.
use sqlx::{PgPool, Postgres, Transaction};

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
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let mut segments = req.uri().path().split('/').skip(1);
    let bounded = segments.next().is_some_and(|lang| !lang.is_empty())
        && match segments.next() {
            Some("puzzles" | "collection" | "collection-pvp" | "pass" | "league") => true,
            Some("admin") => {
                segments.next() == Some("pass")
                    && segments.next() == Some("operator")
                    && segments.next().is_none()
            }
            _ => false,
        };
    if bounded {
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
            .route(
                "/{lang}/admin/pass/operator",
                get(|| async { StatusCode::OK }),
            )
            .layer(axum::middleware::from_fn(
                |req: axum::extract::Request, next: axum::middleware::Next| async move {
                    // A stalled shared session/presentation dependency, outside the
                    // module router's own deadline, must still be cancelled.
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    next.run(req).await
                },
            ));
        let app = crate::with_browser_deadlines(app);
        let started = std::time::Instant::now();
        let puzzles = app
            .clone()
            .oneshot(Request::get("/invalid/puzzles").body(Body::empty())?);
        let league = app
            .clone()
            .oneshot(Request::get("/en/league").body(Body::empty())?);
        let pass = app.oneshot(Request::get("/pl/admin/pass/operator").body(Body::empty())?);
        let (puzzles, league, pass) =
            tokio::time::timeout(std::time::Duration::from_secs(4), async {
                tokio::try_join!(puzzles, league, pass)
            })
            .await??;
        for response in [puzzles, league, pass] {
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(response.headers()["cache-control"], "no-store");
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(4));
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
