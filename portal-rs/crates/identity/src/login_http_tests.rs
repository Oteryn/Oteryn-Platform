#[path = "login_test_db.rs"]
mod database;
use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Request, header},
};
use tower::ServiceExt;
type TestResult = Result<(), Box<dyn std::error::Error>>;
fn request(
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
fn cookie(response: &Response) -> Result<String, Box<dyn std::error::Error>> {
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
async fn body(response: Response) -> Result<String, Box<dyn std::error::Error>> {
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 100_000).await?.to_vec(),
    )?)
}
fn csrf(html: &str) -> Result<&str, Box<dyn std::error::Error>> {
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
    let Some(database) = database::Database::open().await? else {
        return Ok(());
    };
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
    // Each test has its own schema; discard only the earlier email quota.
    sqlx::query("DELETE FROM web_rate_limits WHERE limiter_name = $1")
        .bind(policy.name())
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
    sqlx::query("DELETE FROM web_rate_limits WHERE limiter_name IN ('identity-login','identity-login-source')").execute(&pool).await?;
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
pub(crate) const OAUTH_RETURN_TARGET: &str = concat!(
    "/oauth/authorize?response_type=code&client_id=native-test",
    "&redirect_uri=http%3A%2F%2F127.0.0.1%3A50123%2Fcallback&scope=game%3Aticket",
    "&state=random-state-for-test&code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM",
    "&code_challenge_method=S256",
);

pub(crate) const OAUTH_RETURN_TEST_CHILD: &str = "OTERYN_OAUTH_RETURN_TEST_CHILD";

// Supply deployment configuration to a child without touching other tests' environment.
pub(crate) fn run_oauth_return_test(test: &str, mode: &str) -> TestResult {
    let config = serde_json::json!({
        "enabled": mode != "disabled",
        "clients": [{"client_id": "native-test", "redirect_uris": ["http://127.0.0.1/callback"]}],
    });
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", test, "--nocapture"])
        .env(OAUTH_RETURN_TEST_CHILD, mode)
        .env("OTERYN_MFA_KEY", "07".repeat(32))
        .env("PORTAL_OAUTH_CONFIG", config.to_string())
        .env(
            "PORTAL_NATIVE_LOGIN_CHALLENGE",
            serde_json::json!({"enabled": mode == "challenge"}).to_string(),
        )
        .env(
            "PORTAL_NATIVE_LOGIN_CHALLENGE_KEYS",
            "test=BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc",
        )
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
async fn postgres_login_returns_to_stored_authorize_target_once() -> TestResult {
    let Ok(mode) = std::env::var(OAUTH_RETURN_TEST_CHILD) else {
        let test = "login_http::tests::postgres_login_returns_to_stored_authorize_target_once";
        run_oauth_return_test(test, "enabled")?;
        return run_oauth_return_test(test, "disabled");
    };
    let Some(database) = database::Database::open().await? else {
        return Ok(());
    };
    let pool = database.pool.clone();
    let email = format!("return-{}@example.test", uuid::Uuid::now_v7());
    let hash = oteryn_identity::password::hash("test password")?;
    let id: uuid::Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'active','en',now()) RETURNING id").bind(&email).bind(hash).fetch_one(&pool).await?;
    let app = router(pool.clone(), true, SessionLayer::new(pool.clone()));
    let target = OAUTH_RETURN_TARGET;
    let store = "UPDATE web_sessions SET data=data||jsonb_build_object('oauth_return',$1::text) WHERE account_id IS NULL";
    let stored = "SELECT data->>'oauth_return' FROM web_sessions WHERE account_id=$1";
    // An unacceptable target is consumed and ignored: home, never elsewhere.
    for bad in [
        "//evil.example/oauth/authorize?a=1",
        "/oauth/authorize?",
        "/oauth/authorize?state=s",
    ] {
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
    let expected = if mode == "enabled" {
        "/oauth/restart?lang=en"
    } else {
        "/en/"
    };
    assert_eq!(response.headers()[header::LOCATION], expected);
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

/// The native login challenge page (OTERYN_NATIVE_LOGIN_CHALLENGE_V1) is a
/// return target too: a real login, with its session rotation, returns to
/// the exact path and query the signed-out page stored
/// (`oauth_mfa_web_tests` stores it through the full router).
#[tokio::test]
async fn postgres_login_returns_to_the_stored_challenge_page() -> TestResult {
    if std::env::var_os(OAUTH_RETURN_TEST_CHILD).is_none() {
        return run_oauth_return_test(
            "login_http::tests::postgres_login_returns_to_the_stored_challenge_page",
            "challenge",
        );
    }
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
                    establish_with_return(
                        &pool,
                        Language::En,
                        &session,
                        proof,
                        false,
                        LoginReturn::default(),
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
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
         VALUES($1,$2,$3,'logout race',now()+interval '1 hour',now()+interval '1 day')",
    )
    .bind(Sha256::digest(raw.as_bytes()).to_vec())
    .bind(account)
    .bind(&csrf)
    .execute(pool)
    .await?;
    let app = router(pool.clone(), true, SessionLayer::new(pool.clone())).merge(
        crate::credentials_http::router(oteryn_identity::credentials::Credentials {
            pool: pool.clone(),
            enabled: true,
            revoker: Arc::new(oteryn_identity::credentials::TransactionalRevoker),
            notifications: Arc::new(
                oteryn_identity::sessions::security_notifications(pool.clone())
                    .map_err(|error| error.to_string())?,
            ),
        }),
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
    assert_eq!(logout.status(), StatusCode::FOUND);
    assert_eq!(logout.headers()[header::LOCATION], "/en/");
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
                .any(|v| v.to_str().is_ok_and(|s| s.contains("Max-Age=0"))),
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
            .env("OTERYN_ADMIN_HOST", "staff.test")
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

#[tokio::test]
async fn postgres_signup_verification_oauth_return_reaches_consent_or_local_home() -> TestResult {
    let Ok(mode) = std::env::var(OAUTH_RETURN_TEST_CHILD) else {
        let test = "login_http::tests::postgres_signup_verification_oauth_return_reaches_consent_or_local_home";
        for mode in ["enabled", "disabled", "malformed", "expired"] {
            run_oauth_return_test(test, mode)?;
        }
        return Ok(());
    };
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let version = oteryn_identity::consents::DEFAULT_LEGAL_VERSION;
    oteryn_db::test_support::seed_final_signup_editions(&db.pool, version).await?;
    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
        .execute(&db.pool)
        .await?;
    sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact) VALUES('AE9F0',ARRAY[]::text[],now()+interval '1 hour',true,pg_current_xact_id())")
        .execute(&db.pool)
        .await?;
    let (target, status) = match mode.as_str() {
        "enabled" | "expired" => (OAUTH_RETURN_TARGET, StatusCode::SEE_OTHER),
        "disabled" => (OAUTH_RETURN_TARGET, StatusCode::NOT_FOUND),
        "malformed" => ("/oauth/authorize?state=s", StatusCode::BAD_REQUEST),
        _ => return Err("unexpected OAuth test mode".into()),
    };
    for locale in ["pl", "en"] {
        let target = target.replace(
            "random-state-for-test",
            &format!("random-state-for-{locale}"),
        );
        signup_oauth_return(&db.pool, locale, &target, status, mode == "expired").await?;
    }
    db.close().await
}

async fn signup_oauth_return(
    pool: &PgPool,
    locale: &'static str,
    target: &str,
    oauth_status: StatusCode,
    expire: bool,
) -> TestResult {
    use sha2::{Digest, Sha256};

    let version = oteryn_identity::consents::DEFAULT_LEGAL_VERSION;
    let app = || {
        oteryn_web::router(oteryn_web::AppState { db: pool.clone() }, "static").merge(router(
            pool.clone(),
            true,
            SessionLayer::new(pool.clone()),
        ))
    };
    let send = |app: &Router, method: &str, path: &str, cookie: &str, form: &str| {
        let source = if locale == "en" {
            [192, 0, 2, 46]
        } else {
            [192, 0, 2, 47]
        };
        let req = request(method, path, cookie, form).map(|mut req| {
            req.headers_mut().insert(
                header::ACCEPT_LANGUAGE,
                header::HeaderValue::from_static(locale),
            );
            req.extensions_mut()
                .insert(ConnectInfo(SocketAddr::from((source, 1234))));
            req
        });
        let app = app.clone();
        async move { Ok::<_, Box<dyn std::error::Error>>(app.oneshot(req?).await?) }
    };
    let resume = oauth_status == StatusCode::SEE_OTHER;
    let first = app();
    let oauth = send(&first, "GET", target, "", "").await?;
    assert_eq!(oauth.status(), oauth_status);
    let selection = if resume {
        let login = oauth.headers()[header::LOCATION].to_str()?;
        let id = login
            .strip_prefix(&format!("/{locale}/login?oauth_attempt="))
            .ok_or("missing authorization attempt")?;
        let attempt: uuid::Uuid = id.parse()?;
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT target FROM oauth_browser_attempts WHERE id=$1"
            )
            .bind(attempt)
            .fetch_one(pool)
            .await?,
            target,
        );
        Some(attempt)
    } else {
        None
    };
    let suffix = selection
        .map(|id| format!("?oauth_attempt={id}"))
        .unwrap_or_default();
    let register = format!("/{locale}/register{suffix}");
    let initial_cookie = if oauth_status == StatusCode::NOT_FOUND {
        assert!(!oauth.headers().contains_key(header::LOCATION));
        None
    } else {
        Some(cookie(&oauth)?)
    };
    let form = send(
        &first,
        "GET",
        &register,
        initial_cookie.as_deref().unwrap_or_default(),
        "",
    )
    .await?;
    assert_eq!(form.status(), StatusCode::OK);
    let guest = match initial_cookie {
        Some(guest) => guest,
        None => cookie(&form)?,
    };
    let hash = |cookie: &str| {
        Sha256::digest(cookie.split_once('=').map_or("", |(_, raw)| raw).as_bytes()).to_vec()
    };
    let pending = "SELECT data->>'oauth_return' FROM web_sessions WHERE id_hash=$1";
    assert_eq!(
        sqlx::query_scalar::<_, Option<String>>(pending)
            .bind(hash(&guest))
            .fetch_one(pool)
            .await?
            .as_deref(),
        None,
    );
    let html = body(form).await?;
    assert!(html.contains(&format!("action=\"{register}\"")));
    let csrf_before = csrf(&html)?;
    let work_token = oteryn_identity::abuse::issue(pool, csrf_before).await?;
    let nonce = (0..5_000_000)
        .map(|nonce| nonce.to_string())
        .find(|nonce| oteryn_identity::abuse::valid_solution(&work_token, nonce))
        .ok_or("could not solve test work challenge")?;
    let email = format!("signup-oauth-{locale}@example.test");
    let signup = serde_urlencoded::to_string([
        ("_csrf", csrf_before),
        ("work_token", &work_token),
        ("work_nonce", &nonce),
        ("email", &email),
        ("password", "long-test-password99"),
        ("password_confirmation", "long-test-password99"),
        ("terms", version),
        ("privacy", version),
    ])?;
    let response = send(&first, "POST", &register, &guest, &signup).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        format!("/{locale}/register/check-inbox")
    );
    let signed_up = cookie(&response)?;
    assert_ne!(signed_up, guest);
    if oauth_status == StatusCode::NOT_FOUND {
        // Existing row from a worker that served OAuth before it was disabled.
        sqlx::query("UPDATE web_sessions SET data=jsonb_build_object('oauth_return',$2::text) WHERE id_hash=$1")
            .bind(hash(&signed_up)).bind(target).execute(pool).await?;
    }
    let (account, token): (uuid::Uuid, String) = sqlx::query_as(
        "SELECT a.id,o.payload->>'token' FROM accounts a JOIN outbox o ON o.payload->>'account_id'=a.id::text WHERE a.email=$1 AND a.status='pending_verification' AND o.kind='email.verify'"
    ).bind(&email).fetch_one(pool).await?;
    if let Some(attempt) = selection {
        assert_eq!(
            sqlx::query_scalar::<_, uuid::Uuid>(
                "SELECT signup_account FROM oauth_browser_attempts WHERE id=$1"
            )
            .bind(attempt)
            .fetch_one(pool)
            .await?,
            account
        );
        if expire {
            sqlx::query("UPDATE oauth_browser_attempts SET expires_at=clock_timestamp()-interval '1 second' WHERE id=$1")
                .bind(attempt).execute(pool).await?;
        }
    }
    let verify = format!("/{locale}/verify-email?token={token}");
    let second = app();
    let response = send(&second, "POST", &verify, &signed_up, "").await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let confirmation = send(&second, "GET", &verify, &signed_up, "").await?;
    let html = body(confirmation).await?;
    let verify_csrf = csrf(&html)?;
    if expire && locale == "en" {
        sqlx::query("ALTER TABLE oauth_browser_attempts RENAME TO unavailable_browser_attempts")
            .execute(pool)
            .await?;
        let failed = send(
            &second,
            "POST",
            &verify,
            &signed_up,
            &format!("_csrf={verify_csrf}"),
        )
        .await?;
        assert_eq!(failed.status(), StatusCode::INTERNAL_SERVER_ERROR);
        sqlx::query("ALTER TABLE unavailable_browser_attempts RENAME TO oauth_browser_attempts")
            .execute(pool)
            .await?;
        assert!(
            sqlx::query_scalar::<_, bool>(
                "SELECT a.status='pending_verification' AND t.used_at IS NULL
             FROM accounts a JOIN account_email_tokens t ON t.account_id=a.id WHERE a.id=$1",
            )
            .bind(account)
            .fetch_one(pool)
            .await?
        );
    }
    let response = send(
        &second,
        "POST",
        &verify,
        &signed_up,
        &format!("_csrf={verify_csrf}"),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let verified = cookie(&response)?;
    assert_ne!(verified, signed_up);
    assert_eq!(
        sqlx::query_scalar::<_, Option<String>>(pending)
            .bind(hash(&verified))
            .fetch_one(pool)
            .await?
            .as_deref(),
        None,
    );
    assert!(sqlx::query_scalar::<_, bool>(
        "SELECT a.status='active' AND a.email_verified_at IS NOT NULL AND t.used_at IS NOT NULL FROM accounts a JOIN account_email_tokens t ON t.account_id=a.id WHERE a.id=$1 AND t.purpose='verify_email'"
    ).bind(account).fetch_one(pool).await?);
    let verified_page = body(response).await?;
    let login = format!("/{locale}/login{suffix}");
    assert_eq!(
        verified_page.contains(&format!("href=\"{login}\"")),
        resume && !expire,
    );
    let restart = if locale == "en" {
        "Start sign-in again in the game client."
    } else {
        "Rozpocznij logowanie ponownie w kliencie gry."
    };
    assert_eq!(verified_page.contains(restart), expire);
    let response = send(&second, "GET", &login, &verified, "").await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = body(response).await?;
    assert!(!html.contains("href=\"/oauth/authorize"));
    let csrf = csrf(&html)?;
    let response = send(
        &second,
        "POST",
        &login,
        &verified,
        &format!("email={email}&password=long-test-password99"),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = send(
        &second,
        "POST",
        &verify,
        &verified,
        &format!("_csrf={csrf}"),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let response = send(
        &second,
        "POST",
        &login,
        &verified,
        &format!("_csrf={csrf}&email={email}&password=wrong"),
    )
    .await?;
    assert_eq!(response.headers()[header::LOCATION], login);
    let response = send(
        &second,
        "POST",
        &login,
        &verified,
        &format!("_csrf={csrf}&email={email}&password=long-test-password99"),
    )
    .await?;
    let home = format!("/{locale}/");
    let redirect = selection.map_or(home, |id| {
        format!("/oauth/continue?oauth_attempt={id}&lang={locale}")
    });
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], redirect);
    let authenticated = cookie(&response)?;
    assert_ne!(authenticated, verified);
    let (owner, remaining): (uuid::Uuid, Option<String>) = sqlx::query_as(
        "SELECT account_id,data->>'oauth_return' FROM web_sessions WHERE id_hash=$1",
    )
    .bind(hash(&authenticated))
    .fetch_one(pool)
    .await?;
    assert_eq!((owner, remaining), (account, None));
    let destination = send(&second, "GET", &redirect, &authenticated, "").await?;
    if expire {
        assert_eq!(destination.status(), StatusCode::GONE);
        assert!(!destination.headers().contains_key(header::LOCATION));
        let html = body(destination).await?;
        assert!(html.contains(restart));
        assert!(!html.contains("name=\"decision\""));
        let raw_replay = send(&second, "GET", target, &authenticated, "").await?;
        assert_eq!(raw_replay.status(), StatusCode::GONE);
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM oauth_authorization_codes WHERE account_id=$1"
            )
            .bind(account)
            .fetch_one(pool)
            .await?,
            0
        );
    } else if resume {
        assert_eq!(destination.status(), StatusCode::SEE_OTHER);
        assert_eq!(destination.headers()[header::LOCATION], target);
        let consent = send(&second, "GET", target, &authenticated, "").await?;
        assert_eq!(consent.status(), StatusCode::OK);
        assert!(
            body(consent)
                .await?
                .contains("name=\"decision\" value=\"approve\"")
        );
    } else {
        assert_eq!(destination.status(), StatusCode::OK);
        assert!(!body(destination).await?.contains("href=\"/oauth/authorize"));
    }
    Ok(())
}

#[tokio::test]
async fn postgres_rejected_oauth_preserves_checkout_and_tabs_keep_their_callbacks() -> TestResult {
    let Ok(mode) = std::env::var(OAUTH_RETURN_TEST_CHILD) else {
        let test = "login_http::tests::postgres_rejected_oauth_preserves_checkout_and_tabs_keep_their_callbacks";
        for mode in ["enabled", "disabled"] {
            run_oauth_return_test(test, mode)?;
        }
        return Ok(());
    };
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let app = || {
        oteryn_web::router(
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
    };
    let first = app();
    let address = "tabs@example.test";
    let account: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES($1,$2,'active','en',now()) RETURNING id",
    )
    .bind(address)
    .bind(oteryn_identity::password::hash("test password")?)
    .fetch_one(&db.pool)
    .await?;
    let open = first
        .clone()
        .oneshot(request("GET", "/en/login", "", "")?)
        .await?;
    let guest = cookie(&open)?;
    let checkout = oteryn_payments::coin::checkout_path(uuid::Uuid::now_v7());
    sqlx::query("UPDATE web_sessions SET data=data||jsonb_build_object('oauth_return',$1::text) WHERE account_id IS NULL")
        .bind(&checkout).execute(&db.pool).await?;

    let get = |path: &str, cookie: &str| -> Result<Request<Body>, Box<dyn std::error::Error>> {
        let mut request = request("GET", path, cookie, "")?;
        request
            .headers_mut()
            .insert(header::ACCEPT_LANGUAGE, "en".parse()?);
        Ok(request)
    };
    let rejected = if mode == "enabled" {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::NOT_FOUND
    };
    let too_long = format!("{OAUTH_RETURN_TARGET}&state={}", "x".repeat(8192));
    for path in ["/oauth/authorize?state=invalid", &too_long] {
        let response = first.clone().oneshot(get(path, &guest)?).await?;
        assert_eq!(response.status(), rejected);
        assert!(!response.headers().contains_key(header::LOCATION));
    }
    let stored: Option<String> =
        sqlx::query_scalar("SELECT data->>'oauth_return' FROM web_sessions")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(stored.as_deref(), Some(checkout.as_str()));

    if mode == "disabled" {
        let unavailable = first
            .clone()
            .oneshot(get(
                &format!("/oauth/continue?oauth_attempt={}", uuid::Uuid::now_v7()),
                &guest,
            )?)
            .await?;
        assert_eq!(unavailable.status(), StatusCode::NOT_FOUND);
        assert!(!unavailable.headers().contains_key(header::LOCATION));
        let probe = format!("/en/login?oauth_attempt={}", uuid::Uuid::now_v7());
        let response = first.clone().oneshot(get(&probe, &guest)?).await?;
        let html = body(response).await?;
        assert!(!html.contains("oauth_attempt"));
        let token = csrf(&html)?;
        let signed_in = first
            .oneshot(request(
                "POST",
                "/en/login",
                &guest,
                &format!("_csrf={token}&email={address}&password=test+password"),
            )?)
            .await?;
        assert_eq!(signed_in.headers()[header::LOCATION], checkout);
        return db.close().await;
    }

    let second_target = OAUTH_RETURN_TARGET
        .replace("50123", "50124")
        .replace("random-state-for-test", "random-state-for-second-tab");
    let (a, b) = tokio::join!(
        first.clone().oneshot(get(OAUTH_RETURN_TARGET, &guest)?),
        first.clone().oneshot(get(&second_target, &guest)?),
    );
    let (a, b) = (a?, b?);
    assert_eq!(a.status(), StatusCode::SEE_OTHER);
    assert_eq!(b.status(), StatusCode::SEE_OTHER);
    let login_a = a.headers()[header::LOCATION].to_str()?;
    let login_b = b.headers()[header::LOCATION].to_str()?;
    assert!(login_a.starts_with("/en/login?oauth_attempt="));
    assert!(login_b.starts_with("/en/login?oauth_attempt="));
    assert_ne!(login_a, login_b);
    let html = body(first.clone().oneshot(get(login_a, &guest)?).await?).await?;
    assert!(html.contains(&format!("action=\"{login_a}\"")));
    let token = csrf(&html)?;
    let password = format!("_csrf={token}&email={address}&password=test+password");
    let second = app();
    let refused = second
        .clone()
        .oneshot(request("POST", login_a, &guest, "")?)
        .await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let signed_in = second
        .clone()
        .oneshot(request("POST", login_a, &guest, &password)?)
        .await?;
    assert_eq!(signed_in.status(), StatusCode::FOUND);
    let authenticated = cookie(&signed_in)?;
    let resumed = second
        .clone()
        .oneshot(get(login_b, &authenticated)?)
        .await?;
    assert_eq!(resumed.status(), StatusCode::FOUND);
    for (continuation, target) in [
        (&signed_in, OAUTH_RETURN_TARGET),
        (&resumed, second_target.as_str()),
    ] {
        let destination = continuation.headers()[header::LOCATION].to_str()?;
        let oauth = second
            .clone()
            .oneshot(get(destination, &authenticated)?)
            .await?;
        assert_eq!(oauth.status(), StatusCode::SEE_OTHER);
        assert_eq!(oauth.headers()[header::LOCATION], target);
        let page = second.clone().oneshot(get(target, &authenticated)?).await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = body(page).await?;
        let token = csrf(&html)?;
        let fields = target.split_once('?').ok_or("OAuth query")?.1;
        let approved = second
            .clone()
            .oneshot(request(
                "POST",
                "/oauth/authorize",
                &authenticated,
                &format!("{fields}&_csrf={token}&decision=approve"),
            )?)
            .await?;
        assert_eq!(approved.status(), StatusCode::FOUND);
        let redirect = approved.headers()[header::LOCATION].to_str()?;
        let expected_port = if target == OAUTH_RETURN_TARGET {
            50123
        } else {
            50124
        };
        let code = redirect
            .strip_prefix(&format!("http://127.0.0.1:{expected_port}/callback?code="))
            .ok_or("wrong native callback")?;
        let (code, state) = code.split_once("&state=").ok_or("missing callback state")?;
        assert!(!code.is_empty());
        assert!(target.contains(&format!("&state={state}&")));
    }
    let durable: Vec<String> = sqlx::query_scalar(
        "SELECT redirect_uri FROM oauth_authorization_codes WHERE account_id=$1 ORDER BY redirect_uri",
    )
    .bind(account).fetch_all(&db.pool).await?;
    assert_eq!(
        durable,
        [
            "http://127.0.0.1:50123/callback",
            "http://127.0.0.1:50124/callback",
        ]
    );
    let stored: Option<String> =
        sqlx::query_scalar("SELECT data->>'oauth_return' FROM web_sessions WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(stored.as_deref(), Some(checkout.as_str()));
    db.close().await
}
