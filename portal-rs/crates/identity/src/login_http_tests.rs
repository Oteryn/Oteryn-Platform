#[path = "login_test_db.rs"]
mod database;
use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Request, header},
};
use oteryn_playerdata::reports::{
    Error as ReportError, Flags as ReportFlags, JournalSource, Reports, Session as ReportSession,
    Snapshot, SourceFuture, Target, Week, http as reports_http,
};
use std::sync::Arc;
use time::OffsetDateTime;
use tower::ServiceExt;
use uuid::Uuid;
type TestResult = Result<(), Box<dyn std::error::Error>>;
pub(crate) fn request(
    method: &str,
    path: &str,
    cookie: &str,
    body: &str,
) -> Result<Request<Body>, Box<dyn std::error::Error>> {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body.to_owned()))?;
    req.extensions_mut()
        .insert(ConnectInfo("192.0.2.44:1234".parse::<SocketAddr>()?));
    Ok(req)
}
pub(crate) fn cookie(response: &Response) -> Result<String, Box<dyn std::error::Error>> {
    Ok(response
        .headers()
        .get(header::SET_COOKIE)
        .ok_or("missing cookie")?
        .to_str()?
        .split(';')
        .next()
        .ok_or("empty cookie")?
        .to_owned())
}
fn native_proof(response: &Response) -> Result<String, Box<dyn std::error::Error>> {
    let cookies = response.headers().get_all(header::SET_COOKIE);
    assert_eq!(cookies.iter().count(), 2);
    assert!(cookie(response)?.starts_with("__Host-oteryn_session="));
    Ok(cookies
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find(|value| value.starts_with("__Host-oteryn_native_"))
        .and_then(|value| value.split(';').next())
        .ok_or("missing native proof cookie")?
        .to_owned())
}
pub(crate) async fn body(response: Response) -> Result<String, Box<dyn std::error::Error>> {
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 100_000).await?.to_vec(),
    )?)
}
pub(crate) fn csrf(html: &str) -> Result<&str, Box<dyn std::error::Error>> {
    html.split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|v| v.split('"').next())
        .ok_or_else(|| "missing CSRF token".into())
}
#[tokio::test]
async fn disabled_has_no_routes() -> TestResult {
    let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
    assert_eq!(
        router(pool.clone(), false, SessionLayer::new(pool))
            .oneshot(request("GET", "/en/login", "", "")?)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    Ok(())
}
#[tokio::test]
async fn postgres_browser_login_logout_csrf_and_limits() -> TestResult {
    let database = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = database.pool.clone();
    let email = format!("browser-{}@example.test", uuid::Uuid::now_v7());
    let hash = oteryn_identity::password::hash("test password")?;
    let id: uuid::Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'active','en',now()) RETURNING id").bind(&email).bind(hash).fetch_one(&pool).await?;
    let app = router(pool.clone(), true, SessionLayer::new(pool.clone()));
    let response = app
        .clone()
        .oneshot(request("GET", "/en/login", "", "")?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let guest = cookie(&response)?;
    let html = body(response).await?;
    assert!(html.contains("<h1>Sign in</h1>"));
    assert!(html.contains("Log in"));
    assert!(!html.contains("autofocus"));
    let token = csrf(&html)?;
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/en/login",
            &guest,
            &format!("email={email}&password=test+password"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/en/login",
            &guest,
            &format!("_csrf={token}&email=bad&password="),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/en/login",
            &guest,
            &format!("_csrf={token}&email={email}&password=wrong"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let refused = body(
        app.clone()
            .oneshot(request("GET", "/en/login", &guest, "")?)
            .await?,
    )
    .await?;
    assert!(refused.contains("The provided credentials are invalid."));
    assert!(refused.contains("id=\"login-error\" tabindex=\"-1\" autofocus"));
    assert_eq!(
        refused.matches("aria-describedby=\"login-error\"").count(),
        2
    );
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/en/login",
            &guest,
            &format!("_csrf={token}&email={email}&password=test+password"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert!(
        response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .any(|value| value.starts_with("__Host-oteryn-login-alert=")
                && value.ends_with("Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age=2592000"))
    );
    let authenticated = cookie(&response)?;
    assert_ne!(guest, authenticated);
    let stale_get = app
        .clone()
        .oneshot(request("GET", "/en/login", &guest, "")?)
        .await?;
    assert_eq!(stale_get.status(), StatusCode::CONFLICT);
    assert!(!stale_get.headers().contains_key(header::SET_COOKIE));
    assert!(
        stale_get.headers()[header::CACHE_CONTROL]
            .to_str()?
            .contains("no-store")
    );
    let stale_post = app
        .clone()
        .oneshot(request(
            "POST",
            "/en/login",
            &guest,
            &format!("_csrf={token}&email={email}&password=test+password"),
        )?)
        .await?;
    assert_eq!(stale_post.status(), StatusCode::FORBIDDEN);
    assert!(!stale_post.headers().contains_key(header::SET_COOKIE));
    let response = app
        .clone()
        .oneshot(request("GET", "/en/login", &authenticated, "")?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let rotated_csrf: String =
        sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE account_id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_ne!(token, rotated_csrf);
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/en/logout",
            &authenticated,
            &format!("_csrf={token}"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/en/logout",
            &authenticated,
            &format!("_csrf={}", rotated_csrf),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert!(
        response.headers()[header::SET_COOKIE]
            .to_str()?
            .contains("Max-Age=0")
    );
    let response = app
        .clone()
        .oneshot(request("GET", "/en/login", &authenticated, "")?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(remaining, 0);
    // Rotation invalidates the guest token too; acquire a fresh anonymous session.
    let response = app
        .clone()
        .oneshot(request("GET", "/en/login", "", "")?)
        .await?;
    let guest = cookie(&response)?;
    let html = body(response).await?;
    let token = csrf(&html)?;
    for _ in 0..3 {
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                "/en/login",
                &guest,
                &format!("_csrf={token}&email={email}&password=wrong"),
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
    }
    // The schema's statement clock stays frozen throughout seeding and the
    // HTTP probe, including any password hashing work.
    let policy = NamedPolicy::IdentityLogin;
    let email_budgets = [policy.name(), NamedPolicy::IdentityLoginIdentity.name()];
    // Each test has its own schema; reset both email budgets for the probe.
    sqlx::query("DELETE FROM web_rate_limits WHERE limiter_name = ANY($1)")
        .bind(email_budgets.as_slice())
        .execute(&pool)
        .await?;
    let limiter = RateLimiter::new(pool.clone());
    let mut keys = Keys::source("192.0.2.44".parse()?);
    keys.email = Some(email.clone());
    for _ in 0..policy.limit() {
        limiter.check(policy, std::slice::from_ref(&keys)).await?;
    }
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/en/login",
            &guest,
            &format!("_csrf={token}&email={email}&password=wrong"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(response.headers().contains_key(header::RETRY_AFTER));
    sqlx::query("DELETE FROM web_rate_limits WHERE limiter_name = ANY($1)")
        .bind([
            email_budgets[0],
            email_budgets[1],
            NamedPolicy::IdentityLoginSource.name(),
        ])
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
        .bind(id)
        .execute(&pool)
        .await?;
    // Security history is durable; isolated-schema teardown owns cleanup.
    assert!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM security_events WHERE account_id=$1 AND kind='login_succeeded'"
        )
        .bind(id)
        .fetch_one(&pool)
        .await?
            > 0
    );
    assert!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM email_outbox WHERE account_id=$1 AND category='security'"
        )
        .bind(id)
        .fetch_one(&pool)
        .await?
            > 0
    );
    let failures: i64 =
        sqlx::query_scalar("SELECT sum(failures)::bigint FROM dashboard_login_failures")
            .fetch_one(&pool)
            .await?;
    assert_eq!(failures, 4);

    sqlx::query("DROP TABLE dashboard_login_failures")
        .execute(&pool)
        .await?;
    let response = app
        .oneshot(request(
            "POST",
            "/en/login",
            &guest,
            &format!("_csrf={token}&email={email}&password=wrong"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], "/en/login");
    database.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_source_limit_bad_input_and_missing_transport() -> TestResult {
    let Some(database) = database::Database::open().await? else {
        return Ok(());
    };
    let pool = database.pool.clone();
    let app = router(pool.clone(), true, SessionLayer::new(pool));
    let response = app
        .clone()
        .oneshot(request("GET", "/pl/login", "", "")?)
        .await?;
    let guest = cookie(&response)?;
    let html = body(response).await?;
    assert!(html.contains("<h1>Zaloguj się</h1>"));
    assert!(html.contains("autocomplete=\"current-password\""));
    let token = csrf(&html)?;
    let form = format!("_csrf={token}&email=bad&password=");
    let mut no_peer = request("POST", "/pl/login", &guest, &form)?;
    no_peer.extensions_mut().remove::<ConnectInfo<SocketAddr>>();
    assert_eq!(
        app.clone().oneshot(no_peer).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    // The frozen statement clock keeps all 21 requests in one source bucket.
    for _ in 0..20 {
        let response = app
            .clone()
            .oneshot(request("POST", "/pl/login", &guest, &form)?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
    }
    let response = app
        .oneshot(request("POST", "/pl/login", &guest, &form)?)
        .await?;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(response.headers().contains_key(header::RETRY_AFTER));
    database.close().await?;
    Ok(())
}
#[tokio::test]
async fn postgres_login_returns_to_stored_authorize_target_once() -> TestResult {
    let Some(database) = database::Database::open().await? else {
        return Ok(());
    };
    let pool = database.pool.clone();
    let email = format!("return-{}@example.test", uuid::Uuid::now_v7());
    let hash = oteryn_identity::password::hash("test password")?;
    let id: uuid::Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'active','en',now()) RETURNING id").bind(&email).bind(hash).fetch_one(&pool).await?;
    let app = router(pool.clone(), true, SessionLayer::new(pool.clone()));
    let target = "/oauth/authorize?response_type=code&client_id=c&state=s";
    let store = "UPDATE web_sessions SET data=data||jsonb_build_object('oauth_return',$1::text) WHERE account_id IS NULL";
    let stored = "SELECT data->>'oauth_return' FROM web_sessions WHERE account_id=$1";
    // An unacceptable target is consumed and ignored: home, never elsewhere.
    for bad in ["//evil.example/oauth/authorize?a=1", "/oauth/authorize?"] {
        let response = app
            .clone()
            .oneshot(request("GET", "/en/login", "", "")?)
            .await?;
        let guest = cookie(&response)?;
        let token = csrf(&body(response).await?)?.to_owned();
        sqlx::query(store).bind(bad).execute(&pool).await?;
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                "/en/login",
                &guest,
                &format!("_csrf={token}&email={email}&password=test+password"),
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[header::LOCATION], "/en/");
        let left: Option<String> = sqlx::query_scalar(stored).bind(id).fetch_one(&pool).await?;
        assert_eq!(left, None);
        sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
            .bind(id)
            .execute(&pool)
            .await?;
    }
    let response = app
        .clone()
        .oneshot(request("GET", "/en/login", "", "")?)
        .await?;
    let guest = cookie(&response)?;
    let token = csrf(&body(response).await?)?.to_owned();
    sqlx::query(store).bind(target).execute(&pool).await?;
    // A refused login keeps the target for the next attempt.
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/en/login",
            &guest,
            &format!("_csrf={token}&email={email}&password=wrong"),
        )?)
        .await?;
    assert_eq!(response.headers()[header::LOCATION], "/en/login");
    let kept: Option<String> = sqlx::query_scalar(
        "SELECT data->>'oauth_return' FROM web_sessions WHERE account_id IS NULL",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(kept.as_deref(), Some(target));
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/en/login",
            &guest,
            &format!("_csrf={token}&email={email}&password=test+password"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], target);
    let left: Option<String> = sqlx::query_scalar(stored).bind(id).fetch_one(&pool).await?;
    assert_eq!(left, None);
    sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
        .bind(id)
        .execute(&pool)
        .await?;
    // Security history is durable; isolated-schema teardown owns cleanup.
    assert!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM security_events WHERE account_id=$1 AND kind='login_succeeded'"
        )
        .bind(id)
        .fetch_one(&pool)
        .await?
            > 0
    );
    assert!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM email_outbox WHERE account_id=$1 AND category='security'"
        )
        .bind(id)
        .fetch_one(&pool)
        .await?
            > 0
    );
    database.close().await?;
    Ok(())
}

/// A saved checkout page is replayed after sign-in only by an instance that
/// serves checkout; elsewhere the return is consumed and the account goes home.
#[tokio::test]
async fn postgres_saved_checkout_return_follows_checkout_availability() -> TestResult {
    let database = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = database.pool.clone();
    let email = format!("checkout-{}@example.test", uuid::Uuid::now_v7());
    let hash = oteryn_identity::password::hash("test password")?;
    let id: uuid::Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'active','en',now()) RETURNING id").bind(&email).bind(hash).fetch_one(&pool).await?;
    let store = "UPDATE web_sessions SET data=data||jsonb_build_object('oauth_return',$1::text)";
    let stored = "SELECT data->>'oauth_return' FROM web_sessions WHERE account_id=$1";
    for (lang, enabled) in [("en", false), ("pl", false), ("en", true), ("pl", true)] {
        let app = router(pool.clone(), true, SessionLayer::new(pool.clone()))
            .layer(Extension(CheckoutAvailability(enabled)));
        let target = format!(
            "{}?lang={lang}&stripe_return=cancel",
            oteryn_payments::coin::checkout_path(uuid::Uuid::now_v7())
        );
        let home = format!("/{lang}/");
        let expected = if enabled { &target } else { &home };
        let path = format!("/{lang}/login");
        let response = app.clone().oneshot(request("GET", &path, "", "")?).await?;
        let guest = cookie(&response)?;
        let token = csrf(&body(response).await?)?.to_owned();
        sqlx::query(store).bind(&target).execute(&pool).await?;
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                &path,
                &guest,
                &format!("_csrf={token}&email={email}&password=test+password"),
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[header::LOCATION], expected.as_str());
        let signed_in = cookie(&response)?;
        let left: Option<String> = sqlx::query_scalar(stored).bind(id).fetch_one(&pool).await?;
        assert_eq!(left, None);
        // A signed-in visit to the login page consumes a later saved checkout the same way.
        sqlx::query(store).bind(&target).execute(&pool).await?;
        let response = app
            .clone()
            .oneshot(request("GET", &path, &signed_in, "")?)
            .await?;
        assert_eq!(response.headers()[header::LOCATION], expected.as_str());
        let left: Option<String> = sqlx::query_scalar(stored).bind(id).fetch_one(&pool).await?;
        assert_eq!(left, None);
        sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
            .bind(id)
            .execute(&pool)
            .await?;
    }
    database.close().await?;
    Ok(())
}

/// A session created before tab-specific OAuth returns still resumes
/// its stored native challenge path and query through a real login rotation.
#[tokio::test]
async fn postgres_login_returns_to_the_stored_challenge_page() -> TestResult {
    let Some(database) = database::Database::open().await? else {
        return Ok(());
    };
    let pool = database.pool.clone();
    let email = format!("challenge-{}@example.test", uuid::Uuid::now_v7());
    let hash = oteryn_identity::password::hash("test password")?;
    let id: uuid::Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'active','en',now()) RETURNING id").bind(&email).bind(hash).fetch_one(&pool).await?;
    let app = router(pool.clone(), true, SessionLayer::new(pool.clone()));
    let target = "/oauth/challenge?client_id=native-test&challenge_id=019ad000-0000-7000-8000-000000000001&redirect_uri=http%3A%2F%2F127.0.0.1%3A50123%2Fcallback&state=Zm9yLXRoZS1uYXRpdmUtbG9naW4tY2hhbGxlbmdlLXRlc3Q";
    let response = app
        .clone()
        .oneshot(request("GET", "/en/login", "", "")?)
        .await?;
    let guest = cookie(&response)?;
    let token = csrf(&body(response).await?)?.to_owned();
    sqlx::query("UPDATE web_sessions SET data=data||jsonb_build_object('oauth_return',$1::text) WHERE account_id IS NULL")
        .bind(target)
        .execute(&pool)
        .await?;
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/en/login",
            &guest,
            &format!("_csrf={token}&email={email}&password=test+password"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], target);
    assert_ne!(cookie(&response)?, guest, "the session rotates");
    let left: Option<String> =
        sqlx::query_scalar("SELECT data->>'oauth_return' FROM web_sessions WHERE account_id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(left, None);
    database.close().await?;
    Ok(())
}

#[tokio::test]
async fn audit02_paused_password_completion_refuses_reset_even_after_anonymous_get() -> TestResult {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let id:uuid::Uuid=sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('paused-login@example.test',$1,'active','en',now()) RETURNING id").bind(oteryn_identity::password::hash("test password")?).fetch_one(&db.pool).await?;
    let proof = login::authenticate_authorized(
        &db.pool,
        Credentials {
            email: "paused-login@example.test".into(),
            password: "test password".into(),
        },
    )
    .await?
    .ok_or("proof")?;
    let app = router(db.pool.clone(), true, SessionLayer::new(db.pool.clone()));
    let response = app
        .clone()
        .oneshot(request("GET", "/en/login", "", "")?)
        .await?;
    let guest = cookie(&response)?;
    let html = body(response).await?;
    let csrf = csrf(&html)?.to_owned();
    let key = oteryn_identity::reset::DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?;
    oteryn_identity::reset::request(&db.pool, "paused-login@example.test", &key).await?;
    let payload: serde_json::Value =
        sqlx::query_scalar("SELECT payload FROM outbox WHERE kind='email.password-reset'")
            .fetch_one(&db.pool)
            .await?;
    let token = key
        .open(&serde_json::from_value::<Vec<u8>>(
            payload["ciphertext"].clone(),
        )?)
        .ok_or("ciphertext")?;
    let digest = oteryn_identity::breach::sha1_hex("replacement password");
    sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact) VALUES($1,ARRAY[]::text[],now()+interval '1 hour',true,pg_current_xact_id())")
        .bind(&digest[..5])
        .execute(&db.pool)
        .await?;
    assert_eq!(
        oteryn_identity::reset::complete(
            &db.pool,
            oteryn_identity::reset::Input {
                email: "paused-login@example.test".into(),
                token,
                password: "replacement password".into(),
                password_confirmation: "replacement password".into()
            }
        )
        .await?,
        oteryn_identity::reset::Completion::Completed
    );
    // A real ordinary GET refreshes the same anonymous session after revocation.
    assert_eq!(
        app.oneshot(request("GET", "/en/login", &guest, "")?)
            .await?
            .status(),
        StatusCode::OK
    );
    let proof = std::sync::Arc::new(tokio::sync::Mutex::new(Some(proof)));
    let pool = db.pool.clone();
    let completion = Router::new()
        .route(
            "/resume",
            post(move |Extension(session): Extension<BrowserSession>| {
                let proof = proof.clone();
                let pool = pool.clone();
                async move {
                    let proof = proof.lock().await.take().ok_or(StatusCode::UNAUTHORIZED)?;
                    establish(
                        &pool,
                        Language::En,
                        &session,
                        proof,
                        None,
                        (None, CheckoutAvailability::default(), None),
                    )
                    .await
                }
            }),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            SessionLayer::new(db.pool.clone()),
            session::middleware,
        ));
    let response = completion
        .oneshot(request(
            "POST",
            "/resume",
            &guest,
            &format!("_csrf={csrf}"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM web_sessions WHERE account_id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?,
        0
    );
    db.close().await
}

#[tokio::test]
async fn stale_logout_response_after_sudo_preserves_browser_session() -> TestResult {
    stale_logout_response_order(false).await
}

#[tokio::test]
async fn stale_logout_response_before_sudo_preserves_browser_session() -> TestResult {
    stale_logout_response_order(true).await
}

async fn stale_logout_response_order(logout_first: bool) -> TestResult {
    use sha2::{Digest, Sha256};
    use std::{sync::Arc, time::Duration};
    use tokio::sync::oneshot;

    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let password = oteryn_identity::password::hash("test password")?;
    let account: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES('logout-race@example.test',$1,'active',now(),'en') RETURNING id",
    )
    .bind(password)
    .fetch_one(pool)
    .await?;
    let raw = "a".repeat(64);
    let csrf = "b".repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation)
         SELECT $1,id,$3,'logout race',now()+interval '1 hour',now()+interval '1 day',native_security_generation
         FROM accounts WHERE id=$2",
    )
    .bind(Sha256::digest(raw.as_bytes()).to_vec())
    .bind(account)
    .bind(&csrf)
    .execute(pool)
    .await?;
    let app = router(pool.clone(), true, SessionLayer::new(pool.clone())).merge(
        crate::credentials_http::router(
            oteryn_identity::credentials::Credentials {
                pool: pool.clone(),
                enabled: true,
                revoker: Arc::new(oteryn_identity::credentials::TransactionalRevoker),
                notifications: Arc::new(
                    oteryn_identity::sessions::security_notifications(pool.clone())
                        .map_err(|error| error.to_string())?,
                ),
            },
            false,
            true,
            false,
        ),
    );
    let old_cookie = format!("{}={raw}", session::COOKIE_NAME);
    let mut logout_request = request("POST", "/en/logout", &old_cookie, "")?;
    let (resolved, resolution) = oneshot::channel();
    let (resume, resumed) = oneshot::channel();
    let form = format!("_csrf={csrf}");
    // CSRF verification reads the form only after the old session is loaded.
    *logout_request.body_mut() = Body::from_stream(futures_util::stream::once(async move {
        resolved
            .send(())
            .map_err(|()| std::io::Error::other("logout test stopped"))?;
        resumed.await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(form)
    }));
    let logout = tokio::spawn(app.clone().oneshot(logout_request));
    tokio::time::timeout(Duration::from_secs(5), resolution).await??;
    let sudo = app
        .clone()
        .oneshot(request(
            "POST",
            "/en/account/sudo",
            &old_cookie,
            &format!("_csrf={csrf}&current_password=test+password"),
        )?)
        .await?;
    assert_eq!(sudo.status(), StatusCode::FOUND);
    assert!(cookie(&sudo)? != old_cookie, "sudo must replace the token");
    resume
        .send(())
        .map_err(|()| "logout stopped before sudo committed")?;
    let logout = tokio::time::timeout(Duration::from_secs(5), logout).await???;
    assert_eq!(logout.status(), StatusCode::CONFLICT);
    assert!(!logout.headers().contains_key(header::LOCATION));
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM web_sessions WHERE account_id=$1 AND sudo_until>now())",
        )
        .bind(account)
        .fetch_one(pool)
        .await?,
        "the rotated session must survive in storage"
    );

    // A committed sudo response may be delivered before or after logout.
    let responses = if logout_first {
        [&logout, &sudo]
    } else {
        [&sudo, &logout]
    };
    let mut browser_cookie = old_cookie;
    for response in responses {
        if let Some(value) = response.headers().get(header::SET_COOKIE) {
            browser_cookie = if value.to_str()?.contains("Max-Age=0") {
                String::new()
            } else {
                cookie(response)?
            };
        }
    }
    let login = app
        .oneshot(request("GET", "/en/login", &browser_cookie, "")?)
        .await?;
    db.close().await?;
    assert_eq!(
        login.status(),
        StatusCode::FOUND,
        "browser lost its session"
    );
    assert_eq!(login.headers()[header::LOCATION], "/en/");
    assert!(
        !logout.headers().contains_key(header::SET_COOKIE),
        "a stale logout must leave the browser cookie alone"
    );
    Ok(())
}

#[tokio::test]
async fn r2_logout_storage_failure_allows_retry() -> TestResult {
    use sha2::{Digest, Sha256};
    let started = std::time::Instant::now();
    let database = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = database.pool.clone();
    let account: uuid::Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,email_verified_at,locale) VALUES('logout-failure@example.test','unused','active',now(),'en') RETURNING id").fetch_one(&pool).await?;
    let raw = "e".repeat(64);
    let csrf = "f".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at,account_id) VALUES($1,'logout regression',$2,now()+interval '1 hour',now()+interval '1 day',$3)").bind(Sha256::digest(raw.as_bytes()).to_vec()).bind(&csrf).bind(account).execute(&pool).await?;
    sqlx::raw_sql("CREATE FUNCTION refuse_logout_delete() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'test storage deletion failure'; END $$; CREATE TRIGGER refuse_logout_delete BEFORE DELETE ON web_sessions FOR EACH ROW EXECUTE FUNCTION refuse_logout_delete()").execute(&pool).await?;
    let app = router(pool.clone(), true, SessionLayer::new(pool.clone()));
    for path in ["/logout", "/pl/logout", "/en/logout"] {
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                path,
                &format!("{}={raw}", session::COOKIE_NAME),
                &format!("_csrf={csrf}"),
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            !response.headers().contains_key(header::SET_COOKIE),
            "{path}"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM web_sessions")
                .fetch_one(&pool)
                .await?,
            1
        );
    }
    sqlx::query("DROP TRIGGER refuse_logout_delete ON web_sessions")
        .execute(&pool)
        .await?;
    let app = router(pool.clone(), false, SessionLayer::new(pool.clone()));
    let cookie = format!("{}={raw}", session::COOKIE_NAME);
    let refused = app
        .clone()
        .oneshot(request("POST", "/en/logout", &cookie, "_csrf=invalid")?)
        .await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert!(!refused.headers().contains_key(header::SET_COOKIE));
    let response = app
        .oneshot(request(
            "POST",
            "/en/logout",
            &cookie,
            &format!("_csrf={csrf}"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], "/en/");
    assert!(
        response.headers()[header::SET_COOKIE]
            .to_str()?
            .contains("Max-Age=0")
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM web_sessions")
            .fetch_one(&pool)
            .await?,
        0
    );
    database.close().await?;
    eprintln!(
        "r2_logout_storage_failure_allows_retry duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn production_proxy_policy_isolates_registration_verification_login_and_search() -> TestResult
{
    use oteryn_web::{
        AppState,
        ratelimit::{NamedPolicy, TrustedProxies},
    };
    let started = std::time::Instant::now();
    let database = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = database.pool.clone();
    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
        .execute(&pool)
        .await?;
    let app = oteryn_web::router(AppState { db: pool.clone() }, "static")
        .merge(router(pool.clone(), true, SessionLayer::new(pool.clone())))
        .merge(oteryn_web::search::routes(
            oteryn_web::search::SearchState {
                pool: pool.clone(),
                world: None,
                characters: None,
            },
        ));
    assert!(
        include_str!("../../../../deploy/oracle/Caddyfile")
            .contains("header_up X-Forwarded-For {client_ip}")
    );
    assert!(
        include_str!("../../../../deploy/oracle/public-platform.compose.yml")
            .contains("TRUSTED_PROXIES: 172.18.0.10\n")
    );
    let app = crate::with_proxy_policy(app, pool.clone(), TrustedProxies::parse("172.18.0.10")?);
    oteryn_db::test_support::seed_final_signup_editions(
        &pool,
        oteryn_identity::consents::DEFAULT_LEGAL_VERSION,
    )
    .await?;
    let response = app
        .clone()
        .oneshot(request("GET", "/en/register", "", "")?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = cookie(&response)?;
    let html = body(response).await?;
    let csrf = csrf(&html)?;
    for (policy, path, method, expected) in [
        (
            NamedPolicy::IdentityRegistration,
            "/en/register",
            "POST",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            NamedPolicy::IdentityVerificationSource,
            "/en/verify-email?token=invalid",
            "GET",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            NamedPolicy::IdentityLoginSource,
            "/en/login",
            "POST",
            StatusCode::FOUND,
        ),
        (
            NamedPolicy::WikiSearch,
            "/en/search?q=budget",
            "GET",
            StatusCode::OK,
        ),
    ] {
        for n in 0..=policy.limit() + 1 {
            let client = if n <= policy.limit() {
                "192.0.2.10"
            } else {
                "192.0.2.11"
            };
            let mut req = request(method, path, &cookie, &format!("_csrf={csrf}"))?;
            req.headers_mut().insert("x-forwarded-for", client.parse()?);
            req.extensions_mut()
                .insert(ConnectInfo("172.18.0.10:8080".parse::<SocketAddr>()?));
            let response = app.clone().oneshot(req).await?;
            assert_eq!(
                response.status(),
                if n == policy.limit() {
                    StatusCode::TOO_MANY_REQUESTS
                } else {
                    expected
                },
                "{} request {n}",
                policy.name()
            );
        }
    }
    database.close().await?;
    eprintln!(
        "production_proxy_policy_isolates_registration_verification_login_and_search duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn separate_admin_origin_can_submit_login() -> TestResult {
    const CHILD: &str = "OTERYN_TEST_SEPARATE_LOGIN_ORIGIN";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "login_http::tests::separate_admin_origin_can_submit_login",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("OTERYN_ACCOUNT_LOGIN", "true")
            .env("OTERYN_ACCOUNT_PASSKEYS", "true")
            .env("OTERYN_PUBLIC_ORIGIN", "https://pub.test")
            .env("OTERYN_ADMIN_PANEL", "true")
            .env("OTERYN_ADMIN_HOST", "staff.test:443")
            .status()?;
        assert!(status.success());
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let app = configured_router(db.pool.clone());
    let mut public = request("GET", "/en/login", "", "")?;
    public
        .headers_mut()
        .insert(header::HOST, "pub.test".parse()?);
    let public = app.clone().oneshot(public).await?;
    assert_eq!(public.status(), StatusCode::OK);
    assert!(
        body(public)
            .await?
            .contains("href=\"/en/account/passkeys\"")
    );

    let mut staff = request("GET", "/login", "", "")?;
    staff
        .headers_mut()
        .insert(header::HOST, "staff.test".parse()?);
    let response = app.clone().oneshot(staff).await?;
    let guest = cookie(&response)?;
    let html = body(response).await?;
    assert!(!html.contains("/account/passkeys"));
    let mut post = request(
        "POST",
        "/login",
        &guest,
        &format!("_csrf={}&email=bad&password=", csrf(&html)?),
    )?;
    post.headers_mut()
        .insert(header::ORIGIN, "https://staff.test".parse()?);
    post.headers_mut()
        .insert(header::HOST, "staff.test".parse()?);
    let status = app.oneshot(post).await?.status();
    db.close().await?;
    assert_eq!(status, StatusCode::FOUND, "admin-origin login form");
    Ok(())
}

#[tokio::test]
async fn login_displays_recovery_confirmation_once() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let app = router(pool.clone(), true, SessionLayer::new(pool.clone()));
    let guest = cookie(
        &app.clone()
            .oneshot(request("GET", "/en/login", "", "")?)
            .await?,
    )?;
    sqlx::query(r#"UPDATE web_sessions SET data='{"identity.recovery_key_flash":"recovered"}'"#)
        .execute(pool)
        .await?;
    for expected in [true, false] {
        let page = app
            .clone()
            .oneshot(request("GET", "/en/login", &guest, "")?)
            .await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = body(page).await?;
        assert_eq!(html.contains("Your account has been recovered."), expected);
        assert!(html.contains("name=\"password\""));
    }
    db.close().await
}

#[test]
fn r2_concurrent_native_login_forms_bind_their_own_attempts() -> TestResult {
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", "login_http::tests::native_login_attempts_child", "--nocapture"])
        .env("OTERYN_R2_NATIVE_LOGIN_CHILD", "true")
        .env("OTERYN_ENV", "testing")
        .env("PORTAL_GAME_TICKETS_ENABLED", "true")
        .env("OTERYN_ACCOUNT_LOGIN", "true")
        .env("PORTAL_OAUTH_CONFIG", serde_json::json!({
            "enabled": true,
            "clients": [{"client_id":"native-test","redirect_uris":["http://127.0.0.1:1234/callback"]}]
        }).to_string())
        .output()?;
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    Ok(())
}

#[tokio::test]
async fn native_login_attempts_child() -> TestResult {
    if std::env::var_os("OTERYN_R2_NATIVE_LOGIN_CHILD").is_none() {
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let account: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts (email,password_hash,status,locale,email_verified_at)
         VALUES('native-tabs@example.test',$1,'active','en',now()) RETURNING id",
    )
    .bind(oteryn_identity::password::hash("test password")?)
    .fetch_one(&db.pool)
    .await?;
    let app = oteryn_web::router(
        oteryn_web::AppState {
            db: db.pool.clone(),
        },
        "static",
    )
    .merge(router(
        db.pool.clone(),
        true,
        SessionLayer::new(db.pool.clone()),
    ))
    .layer(Extension(oteryn_web::register::SignupAvailable(true)))
    .layer(Extension(CheckoutAvailability(true)));
    // A refused first visit starts no session.
    let refused = app
        .clone()
        .oneshot(request(
            "GET",
            "/oauth/authorize?response_type=code&client_id=unknown",
            "",
            "",
        )?)
        .await?;
    assert!(refused.status().is_client_error());
    assert!(!refused.headers().contains_key(header::SET_COOKIE));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM web_sessions")
            .fetch_one(&db.pool)
            .await?,
        0
    );
    let first_page = app
        .clone()
        .oneshot(request("GET", "/en/login", "", "")?)
        .await?;
    let guest = cookie(&first_page)?;
    let html = body(first_page).await?;
    let csrf = csrf(&html)?;
    let authorize = |port, state| -> Result<String, Box<dyn std::error::Error>> {
        let callback = format!("http://127.0.0.1:{port}/callback");
        Ok(format!(
            "/oauth/authorize?{}",
            serde_urlencoded::to_string([
                ("response_type", "code"),
                ("client_id", "native-test"),
                ("redirect_uri", callback.as_str()),
                ("scope", "game:ticket"),
                ("state", state),
                (
                    "code_challenge",
                    "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
                ),
                ("code_challenge_method", "S256"),
            ])?
        ))
    };
    let first_target = authorize(40123, "first-native-state")?;
    let second_target = authorize(40124, "second-native-state")?;
    let checkout = format!(
        "{}?lang=en&stripe_return=success",
        oteryn_payments::coin::checkout_path(uuid::Uuid::now_v7())
    );
    sqlx::query("UPDATE web_sessions SET data=data||jsonb_build_object('oauth_return',$1::text)")
        .bind(&checkout)
        .execute(&db.pool)
        .await?;
    let mut actions = Vec::new();
    for target in [&first_target, &second_target] {
        let mut req = request("GET", target, &guest, "")?;
        req.headers_mut()
            .insert(header::ACCEPT_LANGUAGE, "en".parse()?);
        let response = app.clone().oneshot(req).await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let action = response.headers()[header::LOCATION].to_str()?.to_owned();
        assert!(action.starts_with("/en/login?native_login="));
        let form = app
            .clone()
            .oneshot(request("GET", &action, &guest, "")?)
            .await?;
        assert_eq!(form.status(), StatusCode::OK);
        let html = body(form).await?;
        assert!(html.contains(&format!("action=\"{action}\"")));
        assert!(html.contains(&format!(
            "href=\"{}\"",
            action.replace("/login?", "/register?")
        )));
        actions.push(action);
    }
    assert_ne!(actions[0], actions[1]);
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT data->>'oauth_return' FROM web_sessions")
            .fetch_one(&db.pool)
            .await?,
        checkout
    );
    let cross_browser = app
        .clone()
        .oneshot(request("GET", &actions[0], "", "")?)
        .await?;
    assert_eq!(cross_browser.status(), StatusCode::BAD_REQUEST);
    let password = "email=native-tabs%40example.test&password=test+password";
    let invalid = app
        .clone()
        .oneshot(request(
            "POST",
            &actions[0],
            &guest,
            &format!("_csrf=wrong&{password}"),
        )?)
        .await?;
    assert_eq!(invalid.status(), StatusCode::FORBIDDEN);
    let invalid_password = app
        .clone()
        .oneshot(request(
            "POST",
            &actions[0],
            &guest,
            &format!("_csrf={csrf}&email=native-tabs%40example.test&password=wrong"),
        )?)
        .await?;
    assert_eq!(invalid_password.status(), StatusCode::FOUND);
    assert_eq!(invalid_password.headers()[header::LOCATION], actions[0]);
    let signed_in = app
        .clone()
        .oneshot(request(
            "POST",
            &actions[0],
            &guest,
            &format!("_csrf={csrf}&{password}"),
        )?)
        .await?;
    assert_eq!(signed_in.status(), StatusCode::FOUND);
    assert_eq!(signed_in.headers()[header::LOCATION], first_target);
    let authenticated = cookie(&signed_in)?;
    let resumed_second = app
        .clone()
        .oneshot(request("GET", &actions[1], &authenticated, "")?)
        .await?;
    assert_eq!(resumed_second.status(), StatusCode::FOUND);
    assert_eq!(resumed_second.headers()[header::LOCATION], second_target);
    let resumed_checkout = app
        .clone()
        .oneshot(request("GET", "/en/login", &authenticated, "")?)
        .await?;
    assert_eq!(resumed_checkout.status(), StatusCode::FOUND);
    assert_eq!(resumed_checkout.headers()[header::LOCATION], checkout);
    // The stored checkout return is single-use across language routes.
    for (path, home) in [("/en/login", "/en/"), ("/pl/login", "/pl/")] {
        let replay = app
            .clone()
            .oneshot(request("GET", path, &authenticated, "")?)
            .await?;
        assert_eq!(replay.status(), StatusCode::FOUND);
        assert_eq!(replay.headers()[header::LOCATION], home);
    }
    let late_form = app
        .clone()
        .oneshot(request("GET", "/en/login", &guest, "")?)
        .await?;
    assert_eq!(late_form.status(), StatusCode::CONFLICT);
    assert!(!late_form.headers().contains_key(header::SET_COOKIE));

    let (session_account, has_checkout_return): (uuid::Uuid, bool) =
        sqlx::query_as("SELECT account_id, data ? 'oauth_return' FROM web_sessions")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(session_account, account);
    assert!(!has_checkout_return);
    sqlx::query("UPDATE web_sessions SET data=data||jsonb_build_object('oauth_return',$1::text) WHERE account_id=$2")
        .bind(&checkout)
        .bind(account)
        .execute(&db.pool)
        .await?;
    let wallet = app
        .clone()
        .oneshot(request("GET", "/en/login", &authenticated, "")?)
        .await?;
    assert_eq!(wallet.status(), StatusCode::FOUND);
    assert_eq!(wallet.headers()[header::LOCATION], checkout);
    let consumed = app
        .clone()
        .oneshot(request("GET", "/en/login", &authenticated, "")?)
        .await?;
    assert_eq!(consumed.headers()[header::LOCATION], "/en/");

    // Both initial requests were sent before either response supplied a session.
    let mut first = request("GET", &first_target, "", "")?;
    let mut second = request("GET", &second_target, "", "")?;
    for req in [&mut first, &mut second] {
        req.headers_mut()
            .insert(header::ACCEPT_LANGUAGE, "en".parse()?);
    }
    let (first, second) = tokio::join!(app.clone().oneshot(first), app.clone().oneshot(second));
    let (first, second) = (first?, second?);
    assert_eq!(first.status(), StatusCode::SEE_OTHER);
    assert_eq!(second.status(), StatusCode::SEE_OTHER);
    let first_login = first.headers()[header::LOCATION].to_str()?;
    let second_login = second.headers()[header::LOCATION].to_str()?;
    let first_proof = native_proof(&first)?;
    let second_proof = native_proof(&second)?;
    let second_form = app
        .clone()
        .oneshot(request("GET", second_login, &second_proof, "")?)
        .await?;
    assert_eq!(second_form.status(), StatusCode::OK);
    let latest = cookie(&second_form)?;
    let proof = &first_proof;
    let tampered = format!(
        "{latest}; {}",
        proof.replace(
            proof.rsplit_once('.').ok_or("proof secret")?.1,
            &"a".repeat(64),
        )
    );
    let refused = app
        .clone()
        .oneshot(request("GET", first_login, &tampered, "")?)
        .await?;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let jar = format!("{latest}; {proof}");
    let form = app
        .clone()
        .oneshot(request("GET", first_login, &jar, "")?)
        .await?;
    assert_eq!(form.status(), StatusCode::OK);
    let html = body(form).await?;
    let csrf = self::csrf(&html)?;
    let signed = app
        .clone()
        .oneshot(request(
            "POST",
            first_login,
            &jar,
            &format!("_csrf={csrf}&{password}"),
        )?)
        .await?;
    assert_eq!(signed.headers()[header::LOCATION], first_target);
    let signed_cookie = format!("{}; {second_proof}", cookie(&signed)?);
    let second_form = app
        .clone()
        .oneshot(request("GET", second_login, &signed_cookie, "")?)
        .await?;
    assert_eq!(second_form.headers()[header::LOCATION], second_target);
    let (proof_session, _) = proof
        .split_once('=')
        .and_then(|(_, value)| value.split_once('.'))
        .ok_or("first proof session")?;
    let legacy: Option<String> =
        sqlx::query_scalar("SELECT data->>'oauth_return' FROM web_sessions WHERE session_id=$1")
            .bind(uuid::Uuid::parse_str(proof_session)?)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(
        legacy.as_deref(),
        Some(first_target.as_str()),
        "the rollback binary reads oauth_return"
    );
    let begin = |target: &str| {
        let mut req = request("GET", target, "", "")?;
        req.headers_mut()
            .insert(header::ACCEPT_LANGUAGE, "en".parse()?);
        Ok::<_, Box<dyn std::error::Error>>(req)
    };
    let (first, second) = tokio::try_join!(
        app.clone().oneshot(begin(&first_target)?),
        app.clone().oneshot(begin(&second_target)?),
    )?;
    let first_cookie = native_proof(&first)?;
    let second_cookie = native_proof(&second)?;
    assert_ne!(
        first_cookie.split_once('=').map(|pair| pair.0),
        second_cookie.split_once('=').map(|pair| pair.0)
    );
    let jar = format!("{first_cookie}; {second_cookie}");
    let second_path = second.headers()[header::LOCATION].to_str()?.to_owned();
    for (response, target, foreign_cookie) in [
        (first, &first_target, &second_cookie),
        (second, &second_target, &first_cookie),
    ] {
        let path = response.headers()[header::LOCATION].to_str()?;
        let refused = app
            .clone()
            .oneshot(request("GET", path, foreign_cookie, "")?)
            .await?;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        let form = app.clone().oneshot(request("GET", path, &jar, "")?).await?;
        assert_eq!(form.status(), StatusCode::OK);
        let form_jar = format!("{jar}; {}", cookie(&form)?);
        let html = body(form).await?;
        assert!(html.contains(&format!(
            "href=\"{}\"",
            path.replacen("/login", "/register", 1)
        )));
        let token = self::csrf(&html)?;
        let logged_in = app
            .clone()
            .oneshot(request(
                "POST",
                path,
                &form_jar,
                &format!("_csrf={token}&{password}"),
            )?)
            .await?;
        assert_eq!(logged_in.status(), StatusCode::FOUND);
        assert_eq!(logged_in.headers()[header::LOCATION], target);
        if target == &first_target {
            let jar_after_login = format!("{jar}; {}", cookie(&logged_in)?);
            let resume = app
                .clone()
                .oneshot(request("GET", &second_path, &jar_after_login, "")?)
                .await?;
            assert_eq!(resume.headers()[header::LOCATION], second_target);
        }
    }
    db.close().await
}

#[tokio::test]
async fn existing_browser_session_can_sign_out_with_password_login_disabled() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES ('logout@example.test',$1,'active','en',now()) RETURNING id",
    )
    .bind(oteryn_identity::password::hash("test password")?)
    .fetch_one(&db.pool)
    .await?;
    let app = router(db.pool.clone(), false, SessionLayer::new(db.pool.clone()));
    let raw = "a".repeat(64);
    let csrf = "b".repeat(64);
    let cookie = format!("{}={raw}", session::COOKIE_NAME);
    sqlx::query(
        "INSERT INTO web_sessions
            (id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
         VALUES (sha256($1::bytea),$2,$3,'test',now()+interval '1 hour',now()+interval '1 day')",
    )
    .bind(raw.as_bytes())
    .bind(id)
    .bind(&csrf)
    .execute(&db.pool)
    .await?;
    let remaining = || {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM web_sessions WHERE account_id=$1")
            .bind(id)
            .fetch_one(&db.pool)
    };
    assert_eq!(
        app.clone()
            .oneshot(request("POST", "/en/logout", &cookie, "_csrf=wrong")?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(remaining().await?, 1);
    let response = app
        .oneshot(request(
            "POST",
            "/en/logout",
            &cookie,
            &format!("_csrf={csrf}"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert!(
        response.headers()[header::SET_COOKIE]
            .to_str()?
            .contains("Max-Age=0")
    );
    assert_eq!(remaining().await?, 0);
    db.close().await
}

#[tokio::test]
async fn postgres_login_returns_only_to_the_localized_create_form() -> TestResult {
    const TEST: &str =
        "login_http::tests::postgres_login_returns_only_to_the_localized_create_form";
    const CHILD: &str = "OTERYN_TEST_CREATE_LOGIN_CHILD";
    const SOURCE: &str = "oteryn:character-authority:primary";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env("OTERYN_ACCOUNT_LOGIN", "true")
            .env("OTERYN_CHARACTER_CREATE_WEB_ENABLED", "true")
            .env("OTERYN_CHARACTER_COMMANDS_ENABLED", "true")
            .env("OTERYN_CHARACTER_COMMAND_CREATE_ENABLED", "true")
            .env("OTERYN_CHARACTER_COMMAND_SOURCE_AUTHORITY", SOURCE)
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    let Some(database) = database::Database::open().await? else {
        return Ok(());
    };
    let pool = database.pool.clone();
    let mut settings = oteryn_characters::create_web::Settings::configured();
    settings.commands.source_authority = SOURCE.into();
    oteryn_characters::create_web::Settings::configure_exchange(settings.commands);
    let app = oteryn_web::router_with_portal_entry_points(
        oteryn_web::AppState { db: pool.clone() },
        "static",
    )
    .merge(router(pool.clone(), true, SessionLayer::new(pool.clone())));
    let create = "/pl/account/characters/new";
    let response = app.clone().oneshot(request("GET", create, "", "")?).await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let location = response.headers()[header::LOCATION].to_str()?;
    assert_eq!(location, "/pl/login?continue=character-create");

    let mfa_app = crate::mfa_http::compose(
        app.clone(),
        pool.clone(),
        oteryn_identity::mfa::Mfa::new(pool.clone(), [7; 32]),
        SessionLayer::new(pool.clone()),
        true,
    );
    for (app, entry, lang, target) in [
        (&app, "/en/login?continue=//example.invalid", "en", "/en/"),
        (&app, location, "pl", create),
        (
            &mfa_app,
            "/en/login?continue=//example.invalid",
            "en",
            "/en/",
        ),
        (&mfa_app, location, "pl", create),
    ] {
        let email = format!("create-{}@example.test", uuid::Uuid::now_v7());
        let hash = oteryn_identity::password::hash("test password")?;
        sqlx::query(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
                     VALUES($1,$2,'active',$3,now())",
        )
        .bind(&email)
        .bind(hash)
        .bind(lang)
        .execute(&pool)
        .await?;
        let response = app.clone().oneshot(request("GET", entry, "", "")?).await?;
        let guest = cookie(&response)?;
        let html = body(response).await?;
        let token = csrf(&html)?;
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                &format!("/{lang}/login"),
                &guest,
                &format!("_csrf={token}&email={email}&password=test+password"),
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[header::LOCATION], target);
    }
    database.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_weekly_email_link_returns_to_the_selected_week_after_login() -> TestResult {
    let Some(database) = database::Database::open().await? else {
        return Ok(());
    };
    let pool = database.pool.clone();
    let email = format!("report-{}@example.test", uuid::Uuid::now_v7());
    let hash = oteryn_identity::password::hash("test password")?;
    sqlx::query(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
                 VALUES($1,$2,'active','pl',now())",
    )
    .bind(&email)
    .bind(hash)
    .execute(&pool)
    .await?;
    use oteryn_playerdata::reports::{DenySource, Flags, Reports, http};
    let app =
        router(pool.clone(), true, SessionLayer::new(pool.clone())).merge(http::router(Reports {
            pool,
            source: std::sync::Arc::new(DenySource),
            flags: Flags {
                enabled: true,
                weekly_email: true,
            },
        }));
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let week = now - (now - 345600).rem_euclid(604800) - 2 * 604800;
    let report = format!("/pl/account/journal/reports?week={week}");
    let malformed = app
        .clone()
        .oneshot(request(
            "GET",
            "/pl/account/journal/reports?week=bad",
            "",
            "",
        )?)
        .await?;
    assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
    assert!(!malformed.headers().contains_key(header::LOCATION));
    let download = app
        .clone()
        .oneshot(request("GET", &format!("{report}&format=json"), "", "")?)
        .await?;
    assert_eq!(download.status(), StatusCode::FORBIDDEN);
    let response = app
        .clone()
        .oneshot(request("GET", &report, "", "")?)
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/pl/login");
    let guest = cookie(&response)?;
    let login_page = app
        .clone()
        .oneshot(request("GET", "/pl/login", &guest, "")?)
        .await?;
    let login_html = body(login_page).await?;
    let token = csrf(&login_html)?;
    let signed_in = app
        .clone()
        .oneshot(request(
            "POST",
            "/pl/login",
            &guest,
            &format!("_csrf={token}&email={email}&password=test+password"),
        )?)
        .await?;
    assert_eq!(signed_in.status(), StatusCode::FOUND);
    assert_eq!(signed_in.headers()[header::LOCATION], report);
    let response = app
        .oneshot(request("GET", &report, &cookie(&signed_in)?, "")?)
        .await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        body(response)
            .await?
            .contains(&format!("reports/weekly-note?week={week}"))
    );
    database.close().await?;
    Ok(())
}

#[tokio::test]
async fn logout_delete_failure_keeps_deletion_cookie_through_error_renderer() -> TestResult {
    use sha2::{Digest, Sha256};
    let started = std::time::Instant::now();
    let database = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = database.pool.clone();
    let account: uuid::Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,email_verified_at,locale) VALUES('logout-failure@example.test','unused','active',now(),'en') RETURNING id").fetch_one(&pool).await?;
    let raw = "e".repeat(64);
    let csrf = "f".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at,account_id) VALUES($1,'logout regression',$2,now()+interval '1 hour',now()+interval '1 day',$3)").bind(Sha256::digest(raw.as_bytes()).to_vec()).bind(&csrf).bind(account).execute(&pool).await?;
    sqlx::raw_sql("CREATE FUNCTION refuse_logout_delete() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'test storage deletion failure'; END $$; CREATE TRIGGER refuse_logout_delete BEFORE DELETE ON web_sessions FOR EACH ROW EXECUTE FUNCTION refuse_logout_delete()").execute(&pool).await?;
    let app = router(pool.clone(), true, SessionLayer::new(pool.clone()));
    for path in ["/logout", "/pl/logout", "/en/logout"] {
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                path,
                &format!("{}={raw}", session::COOKIE_NAME),
                &format!("_csrf={csrf}"),
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            response
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .all(|v| v.to_str().is_ok_and(|s| !s.contains("Max-Age=0"))),
            "{path}"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM web_sessions")
                .fetch_one(&pool)
                .await?,
            1
        );
    }
    database.close().await?;
    eprintln!(
        "logout_delete_failure_keeps_deletion_cookie_through_error_renderer duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_weekly_email_link_retains_locale_and_week_through_login() -> TestResult {
    let Some(database) = database::Database::open().await? else {
        return Err("PORTAL_TEST_DATABASE_URL is required for this regression".into());
    };
    let pool = database.pool.clone();
    let email = "weekly-report@example.test";
    let hash = oteryn_identity::password::hash("test password")?;
    sqlx::query("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'active','en',now())")
        .bind(email)
        .bind(hash)
        .execute(&pool)
        .await?;
    let sessions = SessionLayer::new(pool.clone());
    let reports = oteryn_playerdata::reports::Reports::with_session_source(
        pool.clone(),
        oteryn_playerdata::reports::Flags {
            enabled: true,
            weekly_email: false,
        },
        |_| None,
    );
    // Sign-in is mounted, as the shell registry records in production.
    let mut registry = oteryn_ui::Registry::default();
    registry.login = true;
    registry.section(
        true,
        "reports",
        "shell-reports",
        "account/journal/reports",
        oteryn_ui::Group::Account,
        false,
    );
    let app = router(pool, true, sessions.clone())
        .merge(oteryn_playerdata::reports::http::router(reports))
        .layer(axum::middleware::from_fn_with_state(
            oteryn_web::chrome::Shell { registry, sessions },
            oteryn_web::chrome::middleware,
        ));

    let now = sqlx::types::time::OffsetDateTime::now_utc();
    let week = now.unix_timestamp().div_euclid(86400) * 86400
        - (i64::from(now.weekday().number_days_from_monday()) + 14) * 86400;
    let polish = format!("/pl/account/journal/reports?week={week}");
    let english = format!("/en/account/journal/reports?week={}", week - 604800);
    for (lang, supplied, expected) in [
        ("pl", polish.as_str(), polish.as_str()),
        ("en", english.as_str(), english.as_str()),
        (
            "en",
            "//example.org/en/account/journal/reports?week=0",
            "/en/",
        ),
        ("pl", "/pl/account/journal/reports?week=bad", "/pl/"),
    ] {
        let login = if supplied == expected {
            let response = app
                .clone()
                .oneshot(request("GET", supplied, "", "")?)
                .await?;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            response.headers()[header::LOCATION].to_str()?.to_owned()
        } else {
            let query = serde_urlencoded::to_string([("report", supplied)])?;
            format!("/{lang}/login?{query}")
        };
        let response = app.clone().oneshot(request("GET", &login, "", "")?).await?;
        let guest = cookie(&response)?;
        let html = body(response).await?;
        let token = csrf(&html)?;
        let action = attribute(&html, "action=\"")?;
        assert_eq!(
            action,
            if supplied == expected {
                login
            } else {
                format!("/{lang}/login")
            }
        );
        let form = format!("_csrf={token}&email={email}&password=test+password");
        let response = app
            .clone()
            .oneshot(request("POST", action, &guest, &form)?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[header::LOCATION], expected);
        let owner = cookie(&response)?;
        assert_ne!(owner, guest);
        if let Some((_, week)) = expected.split_once("?week=") {
            let report = app
                .clone()
                .oneshot(request("GET", expected, &owner, "")?)
                .await?;
            // With no journal source configured, the owner sees the requested
            // week's unavailable document from the real report handler.
            assert_eq!(report.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert!(
                body(report)
                    .await?
                    .contains(&format!("reports/weekly-note?week={week}"))
            );
        }
    }
    database.close().await?;
    Ok(())
}

#[tokio::test]
async fn delayed_password_change_preserves_new_login_after_revocation() -> TestResult {
    use std::sync::Arc;
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let email = "new-login@example.test";
    let account: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES($1,$2,'active','pl',now()) RETURNING id",
    )
    .bind(email)
    .bind(oteryn_identity::password::hash("test password")?)
    .fetch_one(pool)
    .await?;
    let digest = oteryn_identity::breach::sha1_hex("new test password");
    sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact)
                 VALUES($1,'{}',now()+interval '1 hour',true,pg_current_xact_id())")
        .bind(&digest[..5]).execute(pool).await?;
    let login = || router(pool.clone(), true, SessionLayer::new(pool.clone()));
    let credentials = crate::credentials_http::router(
        oteryn_identity::credentials::Credentials {
            pool: pool.clone(),
            enabled: true,
            revoker: Arc::new(oteryn_identity::credentials::TransactionalRevoker),
            notifications: Arc::new(
                oteryn_identity::sessions::security_notifications(pool.clone())
                    .map_err(|error| error.to_string())?,
            ),
        },
        false,
        true,
        false,
    );
    let signin = |browser: String, csrf: String, password: &str| {
        request(
            "POST",
            "/pl/login",
            &browser,
            &format!("_csrf={csrf}&email={email}&password={password}"),
        )
    };
    let form = login()
        .oneshot(request("GET", "/pl/login", "", "")?)
        .await?;
    let guest = cookie(&form)?;
    let first = login()
        .oneshot(signin(
            guest,
            csrf(&body(form).await?)?.into(),
            "test+password",
        )?)
        .await?;
    assert_eq!(first.status(), StatusCode::FOUND);
    let first = cookie(&first)?;
    let current_csrf = |cookie: &str| {
        let raw = cookie
            .split_once('=')
            .map_or("", |(_, raw)| raw)
            .as_bytes()
            .to_vec();
        sqlx::query_scalar::<_, String>(
            "SELECT csrf_token FROM web_sessions WHERE id_hash=sha256($1::bytea)",
        )
        .bind(raw)
        .fetch_one(pool)
    };
    let sudo = credentials
        .clone()
        .oneshot(request(
            "POST",
            "/pl/account/sudo",
            &first,
            &format!(
                "_csrf={}&current_password=test+password",
                current_csrf(&first).await?
            ),
        )?)
        .await?;
    assert_eq!(sudo.status(), StatusCode::FOUND);
    let old = cookie(&sudo)?;
    let changed = request(
        "POST",
        "/pl/password/change",
        &old,
        &format!(
            "_csrf={}&current_password=test+password&password=new+test+password&password_confirmation=new+test+password",
            current_csrf(&old).await?
        ),
    )?;
    let late = credentials.oneshot(changed).await?;
    assert_eq!(late.headers()[header::LOCATION], "/login");
    assert!(matches!(
        current_csrf(&old).await,
        Err(sqlx::Error::RowNotFound)
    ));

    // The browser has not received the password-change redirect yet. Its
    // next tab still sends the revoked cookie and signs in with the new password.
    let form = login()
        .oneshot(request("GET", "/pl/login", &old, "")?)
        .await?;
    // One cookie name: the guest cookie replaces the revoked one in the browser.
    let guest = cookie(&form)?;
    let next = login()
        .oneshot(signin(
            guest,
            csrf(&body(form).await?)?.into(),
            "new+test+password",
        )?)
        .await?;
    assert_eq!(next.status(), StatusCode::FOUND);
    let mut browser = cookie(&next)?;
    for value in late.headers().get_all(header::SET_COOKIE) {
        let pair = value.to_str()?.split(';').next().ok_or("delayed cookie")?;
        if pair
            .split_once('=')
            .is_some_and(|(name, _)| name == session::COOKIE_NAME)
        {
            browser = pair.to_owned();
        }
    }
    assert!(!late.headers().contains_key(header::SET_COOKIE));
    let still_signed_in = login()
        .oneshot(request("GET", "/pl/login", &browser, "")?)
        .await?;
    assert_eq!(still_signed_in.status(), StatusCode::FOUND);
    assert_eq!(still_signed_in.headers()[header::LOCATION], "/pl/");
    let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
        .bind(account)
        .fetch_one(pool)
        .await?;
    assert_eq!(sessions, 1);
    db.close().await
}

#[tokio::test]
async fn postgres_lost_rotation_response_restarts_polish_sign_in() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let account: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES('rotation@example.test',$1,'active',now(),'pl') RETURNING id",
    )
    .bind(oteryn_identity::password::hash("test password")?)
    .fetch_one(&db.pool)
    .await?;
    let app = test_login_router(db.pool.clone());
    let page = app
        .clone()
        .oneshot(request("GET", "/pl/login", "", "")?)
        .await?;
    let old_cookie = cookie(&page)?;
    let html = body(page).await?;
    let old_csrf = csrf(&html)?;
    let form =
        |token: &str| format!("_csrf={token}&email=rotation%40example.test&password=test+password");
    let signed_in = app
        .clone()
        .oneshot(request("POST", "/pl/login", &old_cookie, &form(old_csrf))?)
        .await?;
    assert_eq!(signed_in.status(), StatusCode::FOUND);
    // Keep the new cookie for the other-tab case, but retry first with the old one.
    let new_cookie = cookie(&signed_in)?;
    let stale = app
        .clone()
        .oneshot(request("GET", "/pl/login", &old_cookie, "")?)
        .await?;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    assert!(!stale.headers().contains_key(header::SET_COOKIE));
    let html = body(stale).await?;
    assert!(html.contains("Rozpocznij logowanie od nowa"), "{html}");
    let restart = html
        .split("href=\"?")
        .nth(1)
        .and_then(|query| query.split('"').next())
        .ok_or("missing restart link")?;
    let path = format!("/pl/login?{restart}");
    let restart_request = |cookie: &str, site: &str| {
        let mut req = request("GET", &path, cookie, "")?;
        req.headers_mut().insert("sec-fetch-site", site.parse()?);
        Ok::<_, Box<dyn std::error::Error>>(req)
    };
    let ambiguous_cookie = format!("{old_cookie}; {new_cookie}");
    for (cookie, site, expected) in [
        (&old_cookie, "cross-site", StatusCode::CONFLICT),
        (&ambiguous_cookie, "same-origin", StatusCode::BAD_REQUEST),
    ] {
        let response = app.clone().oneshot(restart_request(cookie, site)?).await?;
        assert_eq!(response.status(), expected);
        assert!(!response.headers().contains_key(header::SET_COOKIE));
    }
    let replay = app
        .clone()
        .oneshot(request("POST", &path, &old_cookie, &form(old_csrf))?)
        .await?;
    assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    assert!(!replay.headers().contains_key(header::SET_COOKIE));
    let page = app
        .clone()
        .oneshot(restart_request(&old_cookie, "same-origin")?)
        .await?;
    assert_eq!(page.status(), StatusCode::OK);
    assert_eq!(page.headers()[header::CONTENT_LANGUAGE], "pl");
    let fresh_cookie = cookie(&page)?;
    assert_ne!(fresh_cookie, old_cookie);
    assert_ne!(fresh_cookie, new_cookie);
    let html = body(page).await?;
    let fresh_csrf = csrf(&html)?;
    assert_ne!(fresh_csrf, old_csrf);
    let refused = app
        .clone()
        .oneshot(request(
            "POST",
            "/pl/login",
            &fresh_cookie,
            &form(old_csrf),
        )?)
        .await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let accepted = app
        .clone()
        .oneshot(request(
            "POST",
            "/pl/login",
            &fresh_cookie,
            &form(fresh_csrf),
        )?)
        .await?;
    assert_eq!(accepted.status(), StatusCode::FOUND);
    let recovered_cookie = cookie(&accepted)?;
    for current in [&new_cookie, &recovered_cookie] {
        let replay = app
            .clone()
            .oneshot(restart_request(current, "same-origin")?)
            .await?;
        assert_eq!(replay.status(), StatusCode::FOUND);
        assert!(!replay.headers().contains_key(header::SET_COOKIE));
    }
    assert_eq!(
        sqlx::query_scalar::<_, uuid::Uuid>("SELECT account_id FROM web_sessions")
            .fetch_all(&db.pool)
            .await?,
        vec![account, account]
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM security_events WHERE account_id=$1 AND kind='login_succeeded'"
        )
        .bind(account)
        .fetch_one(&db.pool)
        .await?,
        2
    );
    db.close().await
}

#[tokio::test]
async fn disabled_login_has_no_restart_route() -> TestResult {
    let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
    let app = router(pool.clone(), false, SessionLayer::new(pool));
    for path in ["/en/login?restart_session=1", "/pl/login?restart_session=1"] {
        let mut restart = request("GET", path, "", "")?;
        restart
            .headers_mut()
            .insert("sec-fetch-site", "same-origin".parse()?);
        let response = app.clone().oneshot(restart).await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(!response.headers().contains_key(header::SET_COOKIE));
    }
    Ok(())
}

#[test]
fn postgres_native_oauth_recovers_lost_rotation() -> TestResult {
    for enabled in [true, false] {
        let config = serde_json::json!({
            "enabled": enabled,
            "clients": [{"client_id": "native-test", "redirect_uris": ["http://127.0.0.1:43210/callback"]}]
        });
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "login_http::tests::native_oauth_recovery_child",
                "--nocapture",
            ])
            .env("OTERYN_NATIVE_OAUTH_RECOVERY_CHILD", "true")
            .env("OTERYN_ENV", "testing")
            .env("PORTAL_GAME_TICKETS_ENABLED", "true")
            .env("OTERYN_ACCOUNT_LOGIN", "true")
            .env("PORTAL_OAUTH_CONFIG", config.to_string())
            .env_remove("PORTAL_NATIVE_LOGIN_CHALLENGE")
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "OAuth enabled={enabled}: {stdout}\n{stderr}"
        );
        assert!(stdout.contains("1 passed"), "{stdout}\n{stderr}");
    }
    Ok(())
}

fn cookie_jar(response: &Response) -> String {
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok()?.split(';').next())
        .collect::<Vec<_>>()
        .join("; ")
}

#[tokio::test]
async fn native_oauth_recovery_child() -> TestResult {
    if std::env::var_os("OTERYN_NATIVE_OAUTH_RECOVERY_CHILD").is_none() {
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let account: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts (email,password_hash,status,locale,email_verified_at)
         VALUES('native-restart@example.test',$1,'active','en',now()) RETURNING id",
    )
    .bind(oteryn_identity::password::hash("test password")?)
    .fetch_one(&db.pool)
    .await?;
    let compose = || {
        oteryn_web::router(
            oteryn_web::AppState {
                db: db.pool.clone(),
            },
            "static",
        )
        .merge(configured_router(db.pool.clone()))
    };
    let app = compose();
    let callback = "http://127.0.0.1:43210/callback";
    let fields = serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", "native-test"),
        ("redirect_uri", callback),
        ("scope", "game:ticket"),
        ("state", "native-restart-client-state"),
        // RFC 7636 Appendix B.
        (
            "code_challenge",
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM",
        ),
        ("code_challenge_method", "S256"),
    ])?;
    let target = format!("/oauth/authorize?{fields}");
    let restart = format!("/oauth/authorize?restart_session=1&{fields}");
    let credentials = "email=native-restart%40example.test&password=test+password";
    let login_form = |html: &str| {
        Ok::<_, Box<dyn std::error::Error>>(format!("_csrf={}&{credentials}", csrf(html)?))
    };

    if !oteryn_gameauth::oauth::Config::from_env().enabled {
        let page = app
            .clone()
            .oneshot(request("GET", "/en/login", "", "")?)
            .await?;
        let main = cookie(&page)?;
        let form = login_form(&body(page).await?)?;
        let selector = uuid::Uuid::now_v7();
        // Model a pending request left in the database when OAuth is switched off.
        sqlx::query("UPDATE web_sessions SET data=$1")
            .bind(
                serde_json::json!({"native_login_attempts": [{"id": selector, "target": target}]}),
            )
            .execute(&db.pool)
            .await?;
        assert_eq!(
            app.clone()
                .oneshot(request("POST", "/en/login", &main, &form)?)
                .await?
                .status(),
            StatusCode::FOUND
        );
        for lang in ["en", "pl"] {
            let path = format!("/{lang}/login?native_login={selector}");
            let response = app
                .clone()
                .oneshot(request("GET", &path, &main, "")?)
                .await?;
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert!(!response.headers().contains_key(header::SET_COOKIE));
            assert!(!body(response).await?.contains("/oauth/authorize"));
        }
        for path in [&target, &restart] {
            let mut navigation = request("GET", path, &main, "")?;
            navigation
                .headers_mut()
                .insert("sec-fetch-site", "same-origin".parse()?);
            let response = app.clone().oneshot(navigation).await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert!(!response.headers().contains_key(header::SET_COOKIE));
            assert!(!response.headers().contains_key(header::LOCATION));
        }
        return db.close().await;
    }

    for (lang, uses_main_cookie) in [("en", false), ("pl", true)] {
        let send = |app: &Router, req| native_oauth_recovery_request(app.clone(), req, lang);
        let mut proof = if uses_main_cookie {
            let page = send(&app, request("GET", "/pl/login", "", "")?).await?;
            let main = cookie(&page)?;
            assert!(main.starts_with("__Host-oteryn_session="));
            main
        } else {
            String::new()
        };
        let begin = send(&app, request("GET", &target, &proof, "")?).await?;
        assert_eq!(begin.status(), StatusCode::SEE_OTHER);
        let login_path = begin.headers()[header::LOCATION].to_str()?.to_owned();
        assert!(login_path.starts_with(&format!("/{lang}/login?native_login=")));
        if !uses_main_cookie {
            proof = cookie_jar(&begin);
            assert!(proof.contains("__Host-oteryn_native_"), "{proof}");
        }
        let page = send(&app, request("GET", &login_path, &proof, "")?).await?;
        assert_eq!(page.status(), StatusCode::OK);
        let stale_form = login_form(&body(page).await?)?;
        let discarded = send(&app, request("POST", &login_path, &proof, &stale_form)?).await?;
        assert_eq!(discarded.status(), StatusCode::FOUND);
        assert_eq!(discarded.headers()[header::LOCATION], target);
        let live_cookie = cookie(&discarded)?;

        // Rebuild the router with the same PostgreSQL data, as after a process restart.
        let recovered = compose();
        let conflict = send(&recovered, request("GET", &login_path, &proof, "")?).await?;
        assert_native_restart(conflict, lang, &restart).await?;
        // Another selector on the same stale browser has no request to resume.
        let other = format!("/{lang}/login?native_login={}", uuid::Uuid::now_v7());
        let unbound = send(&recovered, request("GET", &other, &proof, "")?).await?;
        assert_eq!(unbound.status(), StatusCode::CONFLICT);
        assert!(!unbound.headers().contains_key(header::SET_COOKIE));
        assert!(!body(unbound).await?.contains("/oauth/authorize"));
        let stale_post = send(
            &recovered,
            request("POST", &login_path, &proof, &stale_form)?,
        )
        .await?;
        assert_eq!(stale_post.status(), StatusCode::FORBIDDEN);
        assert!(!stale_post.headers().contains_key(header::SET_COOKIE));

        let follow = |path: &str, site: &str| {
            let mut req = request("GET", path, &proof, "")?;
            req.headers_mut().insert("sec-fetch-site", site.parse()?);
            Ok::<_, Box<dyn std::error::Error>>(req)
        };
        let cross_site = send(&recovered, follow(&restart, "cross-site")?).await?;
        assert_eq!(cross_site.status(), StatusCode::CONFLICT);
        assert!(!cross_site.headers().contains_key(header::LOCATION));
        assert!(!cross_site.headers().contains_key(header::SET_COOKIE));
        let bad_client = restart.replace("native-test", "unknown-client");
        let refused = send(&recovered, follow(&bad_client, "same-origin")?).await?;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        assert!(!refused.headers().contains_key(header::LOCATION));

        let fresh = send(&recovered, follow(&restart, "same-origin")?).await?;
        assert_eq!(fresh.status(), StatusCode::SEE_OTHER);
        let fresh_path = fresh.headers()[header::LOCATION].to_str()?.to_owned();
        assert!(fresh_path.starts_with(&format!("/{lang}/login?native_login=")));
        assert_ne!(fresh_path, login_path);
        let jar = cookie_jar(&fresh);
        assert!(jar.starts_with("__Host-oteryn_session="), "{jar}");
        let page = send(&recovered, request("GET", &fresh_path, &jar, "")?).await?;
        assert_eq!(page.status(), StatusCode::OK);
        let fresh_form = login_form(&body(page).await?)?;
        assert_ne!(stale_form, fresh_form);
        let signed_in = send(&recovered, request("POST", &fresh_path, &jar, &fresh_form)?).await?;
        assert_eq!(signed_in.status(), StatusCode::FOUND);
        assert_eq!(signed_in.headers()[header::LOCATION], target);
        let auth_cookie = cookie(&signed_in)?;
        // The restart has left a browser that received the first rotation intact.
        let original = send(&recovered, request("GET", &target, &live_cookie, "")?).await?;
        assert_eq!(original.status(), StatusCode::OK);
        let consent = send(&recovered, request("GET", &target, &auth_cookie, "")?).await?;
        assert_eq!(consent.status(), StatusCode::OK);
        let html = body(consent).await?;
        let approval = format!("{fields}&_csrf={}&decision=approve", csrf(&html)?);
        let approved = send(
            &recovered,
            request("POST", "/oauth/authorize", &auth_cookie, &approval)?,
        )
        .await?;
        assert_eq!(approved.status(), StatusCode::FOUND);
        let location = approved.headers()[header::LOCATION].to_str()?;
        let code = location
            .strip_prefix(&format!("{callback}?code="))
            .and_then(|query| query.strip_suffix("&state=native-restart-client-state"))
            .ok_or("callback with authorization code and original state")?;
        let exchange = serde_urlencoded::to_string([
            ("grant_type", "authorization_code"),
            ("client_id", "native-test"),
            ("redirect_uri", callback),
            (
                "code_verifier",
                "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
            ),
            ("code", code),
        ])?;
        for expected in [StatusCode::OK, StatusCode::BAD_REQUEST] {
            let redeemed =
                send(&recovered, request("POST", "/oauth/token", "", &exchange)?).await?;
            assert_eq!(redeemed.status(), expected);
        }
    }
    let families: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM oauth_token_families WHERE account_id=$1 AND client_id='native-test' AND scope='game:ticket'",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(families, 2);
    db.close().await
}

async fn native_oauth_recovery_request(
    app: Router,
    mut request: Request<Body>,
    lang: &str,
) -> Result<Response, Box<dyn std::error::Error>> {
    request
        .headers_mut()
        .insert(header::ACCEPT_LANGUAGE, lang.parse()?);
    // Keep the two browser cases from sharing a login-source budget.
    let peer = if lang == "pl" {
        "192.0.2.45:1234"
    } else {
        "192.0.2.46:1234"
    };
    request
        .extensions_mut()
        .insert(ConnectInfo(peer.parse::<SocketAddr>()?));
    Ok(app.oneshot(request).await?)
}

async fn assert_native_restart(response: Response, lang: &str, restart: &str) -> TestResult {
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(response.headers()[header::CONTENT_LANGUAGE], lang);
    assert!(
        response.headers()[header::CACHE_CONTROL]
            .to_str()?
            .contains("no-store")
    );
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    let html = body(response).await?;
    let href = html
        .split("href=\"")
        .nth(1)
        .and_then(|value| value.split('"').next())
        .ok_or("restart link")?;
    assert_eq!(href.replace("&#38;", "&").replace("&amp;", "&"), restart);
    assert!(html.contains(if lang == "en" {
        "Start a new sign-in"
    } else {
        "Rozpocznij logowanie od nowa"
    }));
    Ok(())
}

#[derive(Debug)]
struct OwnerReport(Uuid);

impl JournalSource for OwnerReport {
    fn snapshot(&self, account: Uuid, week: Week) -> SourceFuture<'_, Snapshot> {
        Box::pin(async move {
            if account != self.0 {
                return Err(ReportError::Denied);
            }
            Ok(Snapshot {
                account_id: account,
                covered_start: week.start,
                covered_end: week.end,
                complete: true,
                sessions: vec![ReportSession {
                    id: account,
                    character_id: account,
                    character_revision: 1,
                    started_at: week.start,
                    ended_at: week.start + 60,
                    duration_seconds: 60,
                    experience_gained: "12345".into(),
                    experience_lost: "0".into(),
                }],
                drops: Vec::new(),
            })
        })
    }

    fn authorize<'a>(
        &'a self,
        _: &'a mut sqlx::Transaction<'_, sqlx::Postgres>,
        account: Uuid,
        target: Target,
    ) -> SourceFuture<'a, OffsetDateTime> {
        Box::pin(async move {
            if account == self.0 && target.id == self.0 {
                Ok(OffsetDateTime::UNIX_EPOCH)
            } else {
                Err(ReportError::Denied)
            }
        })
    }
}

pub(crate) fn earlier_report_week() -> i64 {
    let monday = 4 * 86400;
    let week = 7 * 86400;
    let now = OffsetDateTime::now_utc().unix_timestamp();
    now - (now - monday).rem_euclid(week) - 2 * week
}

fn reports(pool: &PgPool, owner: Uuid, enabled: bool) -> Reports {
    Reports {
        pool: pool.clone(),
        flags: ReportFlags {
            enabled,
            weekly_email: enabled,
        },
        source: Arc::new(OwnerReport(owner)),
    }
}

pub(crate) fn with_report_routes(app: Router, pool: &PgPool, owner: Uuid, enabled: bool) -> Router {
    use oteryn_ui::{Group, Registry};
    let mut navigation = Registry::default();
    navigation.login = true;
    navigation.section(
        enabled,
        "reports",
        "shell-reports",
        "account/journal/reports",
        Group::Account,
        false,
    );
    navigation.section(
        true,
        "weekly-notes",
        "shell-weekly-notes",
        "account/journal/reports/weekly-note",
        Group::Account,
        false,
    );
    app.merge(reports_http::router(reports(pool, owner, enabled)))
        .layer(axum::middleware::from_fn_with_state(
            oteryn_web::chrome::Shell {
                registry: navigation,
                sessions: SessionLayer::new(pool.clone()),
            },
            crate::staff_host::shell,
        ))
}

pub(crate) fn location(response: &Response) -> Result<String, Box<dyn std::error::Error>> {
    Ok(response
        .headers()
        .get(header::LOCATION)
        .ok_or("missing Location")?
        .to_str()?
        .to_owned())
}

pub(crate) fn attribute<'a>(
    html: &'a str,
    marker: &str,
) -> Result<&'a str, Box<dyn std::error::Error>> {
    html.split_once(marker)
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(value, _)| value)
        .ok_or_else(|| format!("missing {marker}").into())
}

pub(crate) async fn assert_report(
    app: &Router,
    path: &str,
    authenticated: &str,
    week: i64,
) -> TestResult {
    let report = app
        .clone()
        .oneshot(request("GET", path, authenticated, "")?)
        .await?;
    assert_eq!(report.status(), StatusCode::OK);
    let html = body(report).await?;
    assert!(html.contains(&format!("reports/weekly-note?week={week}")));
    assert!(html.contains("12345"));
    Ok(())
}

async fn verified_account(
    pool: &PgPool,
    email: &str,
    locale: &str,
) -> Result<Uuid, Box<dyn std::error::Error>> {
    let id = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES($1,$2,'active',$3,now()) RETURNING id",
    )
    .bind(email)
    .bind(oteryn_identity::password::hash("test password")?)
    .bind(locale)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

#[tokio::test]
async fn postgres_report_continuation_preserves_exports_and_enforces_actor_and_flags() -> TestResult
{
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let owner = verified_account(pool, "report-owner@example.test", "en").await?;
    let other = verified_account(pool, "report-other@example.test", "en").await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(other).execute(pool).await?;
    let login = || router(pool.clone(), true, SessionLayer::new(pool.clone()));
    let app = with_report_routes(login(), pool, owner, true);
    let week = earlier_report_week();
    let report = format!("/en/account/journal/reports?week={week}");
    let disabled = with_report_routes(login(), pool, owner, false);
    assert_eq!(
        disabled
            .clone()
            .oneshot(request("GET", &report, "", "")?)
            .await?
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let sign_in = location(
        &app.clone()
            .oneshot(request("GET", &report, "", "")?)
            .await?,
    )?;
    let html = body(
        disabled
            .clone()
            .oneshot(request("GET", &sign_in, "", "")?)
            .await?,
    )
    .await?;
    assert!(!html.contains("report="));
    assert!(!html.contains("href=\"/en/account/journal/reports\""));

    // An arbitrary auth query cannot introduce a cross-origin redirect.
    let malicious = "/en/login?report=%2F%2Fevil.example%2Fen%2Faccount%2Fjournal%2Freports";
    let response = app
        .clone()
        .oneshot(request("GET", malicious, "", "")?)
        .await?;
    let guest = cookie(&response)?;
    let html = body(response).await?;
    assert_eq!(attribute(&html, "action=\"")?, "/en/login");
    let token = csrf(&html)?;
    let signed_in = app
        .clone()
        .oneshot(request(
            "POST",
            malicious,
            &guest,
            &format!("_csrf={token}&email=report-owner@example.test&password=test+password"),
        )?)
        .await?;
    assert_eq!(location(&signed_in)?, "/en/");
    let authenticated = cookie(&signed_in)?;
    assert_eq!(
        disabled
            .oneshot(request("GET", &report, &authenticated, "")?)
            .await?
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let bad_week = app
        .clone()
        .oneshot(request(
            "GET",
            "/en/account/journal/reports?week=bad",
            &authenticated,
            "",
        )?)
        .await?;
    assert_eq!(bad_week.status(), StatusCode::BAD_REQUEST);

    for (suffix, reader) in [
        (
            format!("?week={week}&format=json&dataset=drops"),
            "journal.json",
        ),
        (
            format!("?week={week}&format=csv&dataset=drops"),
            "drops.csv",
        ),
        (format!("/notes?kind=character&id={owner}"), ""),
        ("/notes/export".into(), "journal-notes.json"),
        (format!("/weekly-note?week={week}"), ""),
        (
            "/weekly-note/export?format=json".into(),
            "weekly-journal-notes.json",
        ),
    ] {
        let target = format!("/en/account/journal/reports{suffix}");
        let guest_redirect = app
            .clone()
            .oneshot(request("GET", &target, "", "")?)
            .await?;
        let sign_in = location(&guest_redirect)?;
        let logged_in_redirect = app
            .clone()
            .oneshot(request("GET", &sign_in, &authenticated, "")?)
            .await?;
        assert_eq!(location(&logged_in_redirect)?, target);
        let reader = if reader.is_empty() {
            None
        } else {
            Some(reader)
        };
        let content = app
            .clone()
            .oneshot(request("GET", &target, &authenticated, "")?)
            .await?;
        assert_eq!(content.status(), StatusCode::OK, "{target}");
        if let Some(filename) = reader {
            assert!(
                content.headers()[header::CONTENT_DISPOSITION]
                    .to_str()?
                    .contains(filename)
            );
        }
    }

    let export = format!("{report}&format=csv&dataset=drops");
    let sign_in = location(
        &app.clone()
            .oneshot(request("GET", &export, "", "")?)
            .await?,
    )?;
    let response = app
        .clone()
        .oneshot(request("GET", &sign_in, "", "")?)
        .await?;
    let guest = cookie(&response)?;
    let html = body(response).await?;
    let token = csrf(&html)?;
    assert_eq!(attribute(&html, "action=\"")?, sign_in);
    let signed_in = app
        .clone()
        .oneshot(request(
            "POST",
            &sign_in,
            &guest,
            &format!("_csrf={token}&email=report-other@example.test&password=test+password"),
        )?)
        .await?;
    assert_eq!(location(&signed_in)?, export);
    assert_eq!(
        app.oneshot(request("GET", &export, &cookie(&signed_in)?, "")?)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    db.close().await
}

async fn login_attempts(pool: &PgPool) -> Result<(i64, i64, i64), sqlx::Error> {
    sqlx::query_as(
        "SELECT (SELECT coalesce(sum(count),0)::bigint FROM web_rate_limits WHERE limiter_name='identity-login'),
                (SELECT coalesce(sum(failures),0)::bigint FROM dashboard_login_failures),
                (SELECT count(*) FROM web_sessions WHERE account_id IS NOT NULL)",
    )
    .fetch_one(pool)
    .await
}

async fn active_account(pool: &PgPool, email: &str) -> TestResult {
    sqlx::query("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'active','en',now())")
        .bind(email)
        .bind(oteryn_identity::password::hash("test password")?)
        .execute(pool)
        .await?;
    Ok(())
}

/// The server closes the connection while it confirms a correct password, once
/// more than the attempt limit allows. The next sign-in must still succeed.
pub(crate) async fn closed_connection_is_no_attempt(pool: &PgPool, app: Router) -> TestResult {
    let email = "closed-connection@example.test";
    active_account(pool, email).await?;
    // A due hash upgrade makes the confirmation write the account row.
    let outdated = oteryn_identity::password::PasswordConfig {
        memory_kib: 8192,
        iterations: 1,
        parallelism: 1,
    }
    .hash("test password")?;
    sqlx::query("UPDATE accounts SET password_hash=$2 WHERE email=$1")
        .bind(email)
        .bind(outdated)
        .execute(pool)
        .await?;
    let response = app
        .clone()
        .oneshot(request("GET", "/en/login", "", "")?)
        .await?;
    let guest = cookie(&response)?;
    let form = format!(
        "_csrf={}&email={email}&password=test+password",
        csrf(&body(response).await?)?
    );
    sqlx::raw_sql("CREATE FUNCTION close_connection() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_terminate_backend(pg_backend_pid()); RETURN NEW; END $$; CREATE TRIGGER close_connection BEFORE UPDATE ON accounts FOR EACH ROW EXECUTE FUNCTION close_connection()")
        .execute(pool)
        .await?;
    for _ in 0..5 {
        let response = app
            .clone()
            .oneshot(request("POST", "/en/login", &guest, &form)?)
            .await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!response.headers().contains_key(header::SET_COOKIE));
    }
    sqlx::query("DROP TRIGGER close_connection ON accounts")
        .execute(pool)
        .await?;
    assert_eq!(login_attempts(pool).await?, (0, 0, 0));
    let response = app
        .oneshot(request("POST", "/en/login", &guest, &form)?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(login_attempts(pool).await?, (0, 0, 1));
    Ok(())
}

#[tokio::test]
async fn postgres_closed_connection_is_not_a_login_attempt() -> TestResult {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let app = router(db.pool.clone(), true, SessionLayer::new(db.pool.clone()));
    closed_connection_is_no_attempt(&db.pool, app).await?;
    db.close().await
}

/// A database restart closes every pooled connection of the deployed pool.
#[tokio::test]
async fn postgres_login_after_database_restart_is_retryable() -> TestResult {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        return Ok(());
    };
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let schema: String = sqlx::query_scalar("SELECT current_schema()::text")
        .fetch_one(&db.pool)
        .await?;
    let separator = if url.contains('?') { '&' } else { '?' };
    let pool = oteryn_db::lazy_pool_sized(
        &format!(
            "{url}{separator}application_name={schema}&options[search_path]={schema},pg_catalog"
        ),
        4,
    )?;
    let email = "database-restart@example.test";
    active_account(&db.pool, email).await?;
    let app = router(pool.clone(), true, SessionLayer::new(pool.clone()));
    let response = app
        .clone()
        .oneshot(request("GET", "/en/login", "", "")?)
        .await?;
    let guest = cookie(&response)?;
    let form = format!(
        "_csrf={}&email={email}&password=test+password",
        csrf(&body(response).await?)?
    );
    let warm = futures_util::future::try_join_all((0..4).map(|_| pool.acquire())).await?;
    drop(warm);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while pool.num_idle() != 4 {
            tokio::task::yield_now().await;
        }
        sqlx::query(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name=$1",
        )
        .bind(&schema)
        .execute(&db.pool)
        .await?;
        while sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE application_name=$1)",
        )
        .bind(&schema)
        .fetch_one(&db.pool)
        .await?
        {
            tokio::task::yield_now().await;
        }
        Ok::<_, sqlx::Error>(())
    })
    .await??;
    let mut refused = 0;
    loop {
        let response = app
            .clone()
            .oneshot(request("POST", "/en/login", &guest, &form)?)
            .await?;
        if response.status() == StatusCode::FOUND {
            break;
        }
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(login_attempts(&db.pool).await?, (0, 0, 0));
        refused += 1;
        assert!(refused <= 4, "every closed connection fails at most once");
    }
    assert!(refused > 0, "the closed connections must have been used");
    assert_eq!(login_attempts(&db.pool).await?, (0, 0, 1));
    pool.close().await;
    db.close().await
}

/// Signed-in sessions of `email` that the response's cookie opens, with their
/// sign-in record.
async fn recorded_sessions(
    pool: &PgPool,
    response: &Response,
    email: &str,
) -> Result<i64, Box<dyn std::error::Error>> {
    let rotated = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok()?.split(';').next()?.split_once('='))
        .find(|(name, _)| *name == session::COOKIE_NAME)
        .map(|(_, token)| token.as_bytes().to_vec())
        .ok_or("missing session cookie")?;
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM web_sessions s
         JOIN accounts a ON a.id=s.account_id
         JOIN security_events e ON e.session_id=s.session_id AND e.kind='login_succeeded'
         WHERE s.id_hash=sha256($1::bytea) AND a.email=$2",
    )
    .bind(rotated)
    .bind(email)
    .fetch_one(pool)
    .await?)
}

/// The server closes connections while a sign-in writes its session, its record
/// or its consumed destination, or commits them. The browser must still receive one session, and
/// only with its durable sign-in record.
pub(crate) async fn rotated_session_reaches_the_browser(pool: &PgPool, app: Router) -> TestResult {
    use oteryn_db::test_support::{ConnectionLoss, connections_lost, lose_connections};
    let target = "/en/account/journal/reports";
    let losses = [
        // Every waiting connection, while the new session is written.
        (
            ConnectionLoss::Waiting,
            "AFTER UPDATE ON web_sessions FOR EACH ROW
             WHEN (NEW.id_hash<>OLD.id_hash AND NEW.account_id IS NOT NULL)",
        ),
        // The connection that writes the sign-in record.
        (
            ConnectionLoss::Own,
            "BEFORE INSERT ON security_events FOR EACH ROW",
        ),
        // The connection that clears the stored destination.
        (
            ConnectionLoss::Own,
            "BEFORE UPDATE ON web_sessions FOR EACH ROW
             WHEN (OLD.account_id IS NOT NULL AND jsonb_exists(OLD.data,'oauth_return')
                   AND NOT jsonb_exists(NEW.data,'oauth_return'))",
        ),
        // The connection that commits all three, before the commit takes effect.
        (
            ConnectionLoss::Commit,
            "AFTER INSERT ON security_events DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
             WHEN (NEW.kind='login_succeeded')",
        ),
    ];
    for (signed_in, (loss, trigger)) in (1_i64..).zip(losses) {
        let email = format!("rotated-{signed_in}@example.test");
        active_account(pool, &email).await?;
        let response = app
            .clone()
            .oneshot(request("GET", "/en/login", "", "")?)
            .await?;
        let guest = cookie(&response)?;
        let form = format!(
            "_csrf={}&email={email}&password=test+password",
            csrf(&body(response).await?)?
        );
        sqlx::query(
            "UPDATE web_sessions SET data=data||jsonb_build_object('oauth_return',$1::text)
             WHERE account_id IS NULL",
        )
        .bind(target)
        .execute(pool)
        .await?;
        lose_connections(pool, loss, 1, trigger).await?;
        let response = app
            .clone()
            .oneshot(request("POST", "/en/login", &guest, &form)?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND, "{trigger}");
        assert!(connections_lost(pool, 1).await?, "{trigger}");
        assert_eq!(location(&response)?, target);
        assert_eq!(
            recorded_sessions(pool, &response, &email).await?,
            1,
            "{trigger}"
        );
        assert_eq!(login_attempts(pool).await?, (0, 0, signed_in));
    }
    Ok(())
}

#[tokio::test]
async fn postgres_closed_connection_keeps_the_rotated_session() -> TestResult {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let pool = oteryn_db::test_support::untested_pool(&db.pool).await?;
    let app = router(pool.clone(), true, SessionLayer::new(pool.clone()));
    rotated_session_reaches_the_browser(&pool, app).await?;
    pool.close().await;
    db.close().await
}

/// A sign-in whose record cannot be written signs nobody in, and the same
/// browser can sign in once the record can be written again.
pub(crate) async fn refused_record_leaves_no_session(pool: &PgPool, app: Router) -> TestResult {
    let email = "refused-record@example.test";
    active_account(pool, email).await?;
    let response = app
        .clone()
        .oneshot(request("GET", "/en/login", "", "")?)
        .await?;
    let guest = cookie(&response)?;
    let form = format!(
        "_csrf={}&email={email}&password=test+password",
        csrf(&body(response).await?)?
    );
    let target = "/en/account/journal/reports";
    sqlx::query("UPDATE web_sessions SET data=data||jsonb_build_object('oauth_return',$1::text)")
        .bind(target)
        .execute(pool)
        .await?;
    let sessions = "SELECT session_id,encode(id_hash,'hex'),account_id,data FROM web_sessions";
    type Row = (Uuid, String, Option<Uuid>, serde_json::Value);
    let before: Vec<Row> = sqlx::query_as(sessions).fetch_all(pool).await?;
    sqlx::query(
        "ALTER TABLE security_events ADD CONSTRAINT refuse_sign_in_record
         CHECK (kind <> 'login_succeeded') NOT VALID",
    )
    .execute(pool)
    .await?;
    let response = app
        .clone()
        .oneshot(request("POST", "/en/login", &guest, &form)?)
        .await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    let after: Vec<Row> = sqlx::query_as(sessions).fetch_all(pool).await?;
    assert_eq!(after, before, "the guest session must be unchanged");
    sqlx::query("ALTER TABLE security_events DROP CONSTRAINT refuse_sign_in_record")
        .execute(pool)
        .await?;
    let response = app
        .oneshot(request("POST", "/en/login", &guest, &form)?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(location(&response)?, target);
    assert_eq!(login_attempts(pool).await?, (0, 0, 1));
    Ok(())
}

#[tokio::test]
async fn postgres_refused_sign_in_record_leaves_no_session() -> TestResult {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let app = router(db.pool.clone(), true, SessionLayer::new(db.pool.clone()));
    refused_record_leaves_no_session(&db.pool, app).await?;
    db.close().await
}

#[tokio::test]
async fn postgres_closed_connection_keeps_a_committed_sign_in_destination() -> TestResult {
    use oteryn_db::test_support::{ConnectionLoss, connections_lost, lose_connections};
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let pool = oteryn_db::test_support::untested_pool(&db.pool).await?;
    let app = router(pool.clone(), true, SessionLayer::new(pool.clone()));
    let email = "destination@example.test";
    active_account(&db.pool, email).await?;
    let response = app
        .clone()
        .oneshot(request("GET", "/en/login", "", "")?)
        .await?;
    assert!(response.headers().contains_key(header::SET_COOKIE));
    let guest = cookie(&response)?;
    let form = format!(
        "_csrf={}&email={email}&password=test+password",
        csrf(&body(response).await?)?
    );
    let target = "/en/account/journal/reports";
    sqlx::query("UPDATE web_sessions SET data=data||jsonb_build_object('oauth_return',$1::text)")
        .bind(target)
        .execute(&pool)
        .await?;
    lose_connections(
        &pool,
        ConnectionLoss::Own,
        1,
        "BEFORE UPDATE ON web_sessions FOR EACH ROW
         WHEN (jsonb_exists(OLD.data,'oauth_return') AND NOT jsonb_exists(NEW.data,'oauth_return'))",
    )
    .await?;
    let response = app
        .oneshot(request("POST", "/en/login", &guest, &form)?)
        .await?;
    assert!(connections_lost(&pool, 1).await?);
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], target);
    let mut connection = pool.acquire().await?;
    let session: Vec<u8> =
        sqlx::query_scalar("SELECT id_hash FROM web_sessions WHERE account_id IS NOT NULL")
            .fetch_one(&mut *connection)
            .await?;
    assert_eq!(
        selected_return(&mut connection, &session, None, CheckoutAvailability(true)).await?,
        None
    );
    drop(connection);
    pool.close().await;
    db.close().await
}

/// An answer of the database that contains this text marks a commit to lose.
const LOST_COMMIT: &[u8] = b"lose the answer of this commit";

/// Forward one database connection. Once the server sends [`LOST_COMMIT`],
/// forward nothing more: wait until the commit has succeeded, then hang up.
async fn relay_until_lost_commit(
    mut client: tokio::net::TcpStream,
    mut server: tokio::net::TcpStream,
    lost: Arc<std::sync::atomic::AtomicUsize>,
) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut requests, mut to_client) = client.split();
    let (mut answers, mut to_server) = server.split();
    let forward_answers = async {
        let mut recent: Vec<u8> = Vec::new();
        let mut marked = false;
        loop {
            let mut chunk = Vec::with_capacity(4096);
            if answers.read_buf(&mut chunk).await? == 0 {
                return std::io::Result::Ok(());
            }
            recent.extend_from_slice(&chunk);
            if !marked
                && let Some(at) = recent
                    .windows(LOST_COMMIT.len())
                    .position(|bytes| bytes == LOST_COMMIT)
            {
                marked = true;
                recent.drain(..at);
            }
            if !marked {
                to_client.write_all(&chunk).await?;
                // The mark may be split between two reads.
                recent.drain(..recent.len().saturating_sub(LOST_COMMIT.len()));
            } else if recent.windows(7).any(|bytes| bytes == b"COMMIT\0") {
                lost.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Ok(());
            }
        }
    };
    tokio::select! {
        sent = tokio::io::copy(&mut requests, &mut to_server) => sent.map(drop),
        answered = forward_answers => answered,
    }
}

/// The sign-in commits, but its connection closes before the answer arrives. The
/// browser must receive that session; a repeated sign-in could not find its guest.
#[tokio::test]
async fn postgres_lost_commit_answer_delivers_the_committed_session() -> TestResult {
    use std::sync::atomic::Ordering;
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let email = "lost-commit-answer@example.test";
    active_account(&db.pool, email).await?;
    let direct = oteryn_db::test_support::untested_pool(&db.pool).await?;
    let (pool, lost, accepting) = commit_relay(&direct).await?;
    // Deferred, so the server sends the mark while it answers the COMMIT.
    sqlx::raw_sql(
        "CREATE FUNCTION mark_commit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE NOTICE 'lose the answer of this commit'; RETURN NULL; END $$;
         CREATE CONSTRAINT TRIGGER mark_commit AFTER INSERT ON security_events
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN (NEW.kind='login_succeeded')
         EXECUTE FUNCTION mark_commit()",
    )
    .execute(&db.pool)
    .await?;
    let app = router(pool.clone(), true, SessionLayer::new(pool.clone()));
    let response = app
        .clone()
        .oneshot(request("GET", "/en/login", "", "")?)
        .await?;
    let guest = cookie(&response)?;
    let form = format!(
        "_csrf={}&email={email}&password=test+password",
        csrf(&body(response).await?)?
    );
    let response = app
        .oneshot(request("POST", "/en/login", &guest, &form)?)
        .await?;
    assert_eq!(lost.load(Ordering::SeqCst), 1);
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(recorded_sessions(&db.pool, &response, email).await?, 1);
    assert_eq!(login_attempts(&db.pool).await?, (0, 0, 1));
    pool.close().await;
    direct.close().await;
    accepting.abort();
    db.close().await
}

/// The account's password changes after it was verified and before the sign-in
/// transaction starts. Nobody is signed in and nothing is recorded, first with
/// the database guard, then by the sign-in's own check, which answers `stale`.
pub(crate) async fn changed_credentials_leave_no_session(
    pool: &PgPool,
    app: Router,
    stale: StatusCode,
) -> TestResult {
    // The attempt slot of a verified password is returned between the two steps.
    sqlx::raw_sql(
        "CREATE FUNCTION change_password() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             UPDATE accounts SET password_hash='changed' WHERE password_hash<>'changed';
             RETURN NULL;
         END $$;
         CREATE TRIGGER change_password AFTER DELETE ON web_rate_limits FOR EACH ROW
         WHEN (OLD.limiter_name='identity-login') EXECUTE FUNCTION change_password()",
    )
    .execute(pool)
    .await?;
    for (email, status) in [
        (
            "changed-guarded@example.test",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        ("changed-checked@example.test", stale),
    ] {
        active_account(pool, email).await?;
        let response = app
            .clone()
            .oneshot(request("GET", "/en/login", "", "")?)
            .await?;
        let guest = cookie(&response)?;
        let form = format!(
            "_csrf={}&email={email}&password=test+password",
            csrf(&body(response).await?)?
        );
        let response = app
            .clone()
            .oneshot(request("POST", "/en/login", &guest, &form)?)
            .await?;
        assert_eq!(response.status(), status, "{email}");
        let changed: bool =
            sqlx::query_scalar("SELECT password_hash='changed' FROM accounts WHERE email=$1")
                .bind(email)
                .fetch_one(pool)
                .await?;
        assert!(changed, "the password must change during the sign-in");
        // No counted attempt or failure: the old password had been accepted.
        assert_eq!(login_attempts(pool).await?, (0, 0, 0), "{email}");
        let recorded: i64 =
            sqlx::query_scalar("SELECT count(*) FROM security_events WHERE kind='login_succeeded'")
                .fetch_one(pool)
                .await?;
        assert_eq!(recorded, 0, "{email}");
        sqlx::query("ALTER TABLE web_sessions DISABLE TRIGGER reset_session_authentication_guard")
            .execute(pool)
            .await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_changed_credentials_leave_no_session() -> TestResult {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let app = router(db.pool.clone(), true, SessionLayer::new(db.pool.clone()));
    changed_credentials_leave_no_session(&db.pool, app, StatusCode::FOUND).await?;
    db.close().await
}

async fn commit_relay(
    direct: &PgPool,
) -> std::io::Result<(
    PgPool,
    Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
)> {
    use std::sync::atomic::AtomicUsize;
    let options = (*direct.connect_options()).clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let relay = listener.local_addr()?;
    let database = (options.get_host().to_owned(), options.get_port());
    let lost = Arc::new(AtomicUsize::new(0));
    let counter = lost.clone();
    let accepting = tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let Ok(server) = tokio::net::TcpStream::connect(&database).await else {
                continue;
            };
            tokio::spawn(relay_until_lost_commit(client, server, counter.clone()));
        }
    });
    let pool = direct.options().clone().connect_lazy_with(
        options
            .host("127.0.0.1")
            .port(relay.port())
            .ssl_mode(sqlx::postgres::PgSslMode::Disable),
    );

    Ok((pool, lost, accepting))
}

pub(crate) async fn exercise_rotation_commits(
    pool: &mut PgPool,
) -> Result<
    (
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ),
    Box<dyn std::error::Error>,
> {
    sqlx::raw_sql(
        "CREATE FUNCTION mark_rotation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN RAISE NOTICE 'lose the answer of this commit'; RETURN NULL; END $$;
CREATE CONSTRAINT TRIGGER mark_rotation AFTER UPDATE ON web_sessions
DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN (OLD.account_id IS NULL AND NEW.id_hash<>OLD.id_hash)
EXECUTE FUNCTION mark_rotation()",
    )
    .execute(&*pool)
    .await?;
    let (relay, count, task) = commit_relay(pool).await?;
    pool.close().await;
    *pool = relay;
    Ok((count, task))
}

pub(crate) fn assert_recovery_links(html: &str, lang: &str, enabled: bool, failed: bool) {
    for path in [
        "forgot-password",
        "recovery-key",
        "email-change/recover",
        "verify-email/resend",
        "verify-email/correct",
    ] {
        assert_eq!(
            html.contains(&format!("href=\"/{lang}/{path}\"")),
            enabled && (failed || !path.starts_with("verify-email")),
            "{lang} {path}"
        );
    }
}

#[test]
fn sign_in_recovery_navigation() -> Result<(), askama::Error> {
    for language in [Language::En, Language::Pl] {
        for enabled in [false, true] {
            for failed in [false, true] {
                let page = LoginPage {
                    lang: language.code(),
                    language,
                    staff: false,
                    registration_available: enabled,
                    csrf: String::new(),
                    failed,
                    passkeys_enabled: false,
                    native_query: String::new(),
                    report_query: String::new(),
                    recovery_notice: String::new(),
                    turnstile: Widget::default(),
                    recovery_links: RecoveryLinks {
                        password: enabled,
                        email: enabled,
                        key: enabled,
                        correction: enabled,
                    },
                };
                assert_recovery_links(&page.render()?, language.code(), enabled, failed);
            }
        }
    }
    Ok(())
}
