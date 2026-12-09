use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Request, header},
};
use sha2::{Digest, Sha256};
use sqlx::{ConnectOptions, Postgres, migrate::MigrateDatabase, postgres::PgConnectOptions};
use tower::ServiceExt;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn with_ledger(test: impl AsyncFnOnce(&PgPool) -> TestResult) -> TestResult {
    let options: PgConnectOptions = std::env::var("PORTAL_TEST_DATABASE_URL")?.parse()?;
    let options = options.database(&format!("st1_{}", Uuid::now_v7().simple()));
    let url = options.to_url_lossy();
    Postgres::create_database(url.as_str()).await?;
    let pool = PgPool::connect_with(options).await?;
    let result = async {
        oteryn_db::migrate(&pool).await?;
        let mut tx = pool.begin().await?;
        sqlx::raw_sql(SEED).execute(&mut *tx).await?;
        tx.commit().await?;
        test(&pool).await
    }
    .await;
    pool.close().await;
    Postgres::drop_database(url.as_str()).await?;
    result
}

fn public_app(pool: &PgPool, app: Router) -> Router {
    let base = oteryn_web::router_with_portal_entry_points(
        oteryn_web::AppState { db: pool.clone() },
        "../../static",
    );
    oteryn_web::secure_public(base.merge(app).layer(middleware::from_fn_with_state(
        oteryn_web::chrome::Shell {
            registry: Default::default(),
            sessions: SessionLayer::new(pool.clone()),
        },
        oteryn_web::chrome::middleware,
    )))
}

fn enabled(pool: &PgPool) -> Router {
    routes(
        pool.clone(),
        EntitlementLedgerFlags::from_lookup(|_| Some("true".into())),
    )
}

async fn cookie(pool: &PgPool, email: &str) -> Result<String, sqlx::Error> {
    let token = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
    sqlx::query(
        "INSERT INTO web_sessions
         (id_hash, csrf_token, account_id, user_agent_summary, idle_expires_at, absolute_expires_at,
          authorization_generation)
         SELECT $1, $2, id, 'ST-1 test', now() + interval '30 min', now() + interval '1 day',
                native_security_generation
         FROM accounts WHERE email = $3",
    )
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .bind(format!(
        "{}{}",
        Uuid::now_v7().simple(),
        Uuid::now_v7().simple()
    ))
    .bind(email)
    .execute(pool)
    .await?;
    Ok(format!("{}={token}", oteryn_web::session::COOKIE_NAME))
}

async fn get_page(
    app: Router,
    path: &str,
    cookie: Option<&str>,
) -> Result<Response, Box<dyn std::error::Error>> {
    let mut request = Request::get(path).header(header::ACCEPT, "text/html");
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    Ok(app.oneshot(request.body(Body::empty())?).await?)
}

async fn html(response: Response) -> Result<String, Box<dyn std::error::Error>> {
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 1_000_000).await?.to_vec(),
    )?)
}

#[tokio::test]
async fn owner_sees_ordered_history_and_current_rights_without_csrf() -> TestResult {
    with_ledger(async |pool| {
        let owner = cookie(pool, "owner@example.test").await?;
        let app = public_app(pool, enabled(pool));
        let first = get_page(app.clone(), "/en/shop/entitlements", Some(&owner)).await?;
        assert_eq!(first.status(), StatusCode::OK);
        assert!(
            first.headers()[header::CACHE_CONTROL]
                .to_str()?
                .split(',')
                .any(|directive| directive.trim() == "no-store")
        );
        assert!(!first.headers().contains_key(header::SET_COOKIE));
        let first = html(first).await?;
        let (rights, history) = first
            .split_once("<h2>Entitlement history</h2>")
            .ok_or("history heading missing")?;
        assert!(rights.contains("Current rights"));
        assert!(rights.contains("Recorded status: Cancelled"));
        assert!(!rights.contains("Granted and activated"));
        let grant = history
            .find("Revision: 1 · Granted and activated")
            .ok_or("grant missing")?;
        let cancel = history
            .find("Revision: 2 · Cancelled")
            .ok_or("cancel missing")?;
        let following_right = history
            .find("00000000-0000-7000-8000-000000000002")
            .ok_or("next entitlement missing")?;
        assert!(grant < cancel && cancel < following_right);
        assert!(first.contains("?rights=2&amp;history=1"));
        assert!(first.contains("?rights=1&amp;history=2"));

        let second = get_page(
            app,
            "/pl/shop/entitlements?rights=2&history=2",
            Some(&owner),
        )
        .await?;
        assert_eq!(second.status(), StatusCode::OK);
        let second = html(second).await?;
        assert!(second.contains("Twoje uprawnienia"));
        assert!(second.contains("Historia uprawnień"));
        assert!(second.contains("00000000-0000-7000-8000-000000000026"));
        assert!(!second.contains("00000000-0000-7000-8000-000000000001"));
        assert!(second.contains("Poprzednia strona"));
        assert!(!second.contains("Następna strona"));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn other_account_rows_are_excluded_from_both_sections() -> TestResult {
    with_ledger(async |pool| {
        let owner = cookie(pool, "owner@example.test").await?;
        let other = cookie(pool, "other@example.test").await?;
        let app = enabled(pool);
        for (cookie, present, absent) in [
            (&owner, "oteryn.st1_owner", "oteryn.st1_other"),
            (&other, "oteryn.st1_other", "oteryn.st1_owner"),
        ] {
            let response = get_page(app.clone(), "/en/shop/entitlements", Some(cookie)).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let body = html(response).await?;
            let (rights, history) = body
                .split_once("<h2>Entitlement history</h2>")
                .ok_or("history heading missing")?;
            for section in [rights, history] {
                assert!(section.contains(present));
                assert!(!section.contains(absent));
            }
        }
        let response = get_page(app, "/en/shop/entitlements?account=other", Some(&owner)).await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn anonymous_redirects_to_localized_login() -> TestResult {
    with_ledger(async |pool| {
        let app = public_app(pool, enabled(pool));
        for lang in ["en", "pl"] {
            let response =
                get_page(app.clone(), &format!("/{lang}/shop/entitlements"), None).await?;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            assert_eq!(
                response.headers()[header::LOCATION],
                format!("/{lang}/login")
            );
            assert!(!response.headers().contains_key(header::SET_COOKIE));
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn stale_session_cannot_read_the_ledger() -> TestResult {
    with_ledger(async |pool| {
        let owner = cookie(pool, "owner@example.test").await?;
        sqlx::query(
            "UPDATE accounts SET native_security_generation = native_security_generation + 1
             WHERE email = 'owner@example.test'",
        )
        .execute(pool)
        .await?;
        let response = get_page(enabled(pool), "/en/shop/entitlements", Some(&owner)).await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/en/login");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn feature_flag_requires_exact_opt_in() -> TestResult {
    with_ledger(async |pool| {
        let owner = cookie(pool, "owner@example.test").await?;
        for value in [
            None,
            Some("false"),
            Some("TRUE"),
            Some(" true"),
            Some("true "),
        ] {
            let flags = EntitlementLedgerFlags::from_lookup(|_| value.map(str::to_owned));
            let app = public_app(pool, routes(pool.clone(), flags));
            for cookie in [None, Some(owner.as_str())] {
                let response = get_page(app.clone(), "/en/shop/entitlements", cookie).await?;
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
            }
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn ledger_read_failure_discards_other_section_and_shows_unavailable() -> TestResult {
    with_ledger(async |pool| {
        let owner = cookie(pool, "owner@example.test").await?;
        // Force the second read to fail while the current-rights view still has rows.
        sqlx::query("DROP VIEW entitlement.account_history")
            .execute(pool)
            .await?;
        let app = public_app(pool, enabled(pool));
        for (lang, message) in [
            ("en", "Entitlement information is currently unavailable."),
            ("pl", "Informacje o uprawnieniach są obecnie niedostępne."),
        ] {
            let response = get_page(
                app.clone(),
                &format!("/{lang}/shop/entitlements"),
                Some(&owner),
            )
            .await?;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let body = html(response).await?;
            assert!(body.contains(message));
            assert!(!body.contains("oteryn.st1_owner"));
            assert!(!body.contains("<article"));
            assert!(!body.contains("account_history"));
        }
        Ok(())
    })
    .await
}

const SEED: &str = "
INSERT INTO accounts (email, password_hash, status, locale)
VALUES ('owner@example.test', 'fixture', 'active', 'en'),
       ('other@example.test', 'fixture', 'active', 'en');

INSERT INTO entitlement.policy_artifacts
VALUES (uuidv7(), 1, sha256('ST-1'::bytea), 'ST-1'::bytea);
INSERT INTO entitlement.product_versions
    (product_id, product_version, entitlement_type, profile, scope, allow_open_end,
     allow_hold, release_rejected, post_delivery, artifact_id, artifact_revision, artifact_digest)
SELECT product_id, 1, 'service', 'D', 'account', true,
       false, false, 'deny_future_use', artifact_id, artifact_revision, digest
FROM entitlement.policy_artifacts
CROSS JOIN (VALUES ('oteryn.st1_owner'), ('oteryn.st1_other')) AS products(product_id);
INSERT INTO entitlement.activation SELECT product_id, product_version FROM entitlement.product_versions;

CREATE TEMP TABLE st1_rights ON COMMIT DROP AS
SELECT n, a.id AS account_id, p.product_id, p.product_version, p.profile, p.scope, p.allow_open_end,
       ('00000000-0000-7000-8000-' || lpad(n::text, 12, '0'))::uuid AS entitlement_id,
       uuidv7() AS source_id
FROM generate_series(0, 26) n
JOIN accounts a ON a.email = CASE WHEN n = 0 THEN 'other@example.test' ELSE 'owner@example.test' END
JOIN entitlement.product_versions p ON p.product_id = CASE WHEN n = 0 THEN 'oteryn.st1_other' ELSE 'oteryn.st1_owner' END;

INSERT INTO entitlement.rights
    (entitlement_id, product_id, product_version, profile, scope, allow_open_end, account_id)
SELECT entitlement_id, product_id, product_version, profile, scope, allow_open_end, account_id
FROM st1_rights ORDER BY n DESC;

INSERT INTO entitlement.events
    (entitlement_id, revision, operation_id, request_bytes, request_digest,
     event_kind, state, effective_from, cause_kind, cause_id, decision_at)
SELECT entitlement_id, 1, uuidv7(), 'grant', sha256('grant'), 'grant_active', 'active',
       date_trunc('second', now()), 'admin_grant', source_id, now()
FROM st1_rights ORDER BY n DESC;

INSERT INTO entitlement.source_events
    (source_kind, source_record_id, source_unit, entitlement_id, revision, product_id, product_version)
SELECT 'admin_grant', source_id, 0, entitlement_id, 1, product_id, product_version
FROM st1_rights;

INSERT INTO entitlement.events
    (entitlement_id, revision, operation_id, request_bytes, request_digest,
     event_kind, state, effective_from, cause_kind, cause_id, decision_at)
SELECT entitlement_id, 2, uuidv7(), 'cancel', sha256('cancel'), 'cancel', 'cancelled',
       date_trunc('second', now()), 'admin_grant', source_id, now()
FROM st1_rights WHERE n = 1;
UPDATE entitlement.rights SET head = 2
WHERE entitlement_id = (SELECT entitlement_id FROM st1_rights WHERE n = 1);
";
