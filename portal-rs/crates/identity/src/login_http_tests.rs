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
