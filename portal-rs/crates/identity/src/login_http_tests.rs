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

/// The native login challenge page (OTERYN_NATIVE_LOGIN_CHALLENGE_V1) is a
/// return target too: a real login, with its session rotation, returns to
/// the exact path and query the signed-out page stored
/// (`oauth_mfa_web_tests` stores it through the full router).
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
                    establish(&pool, Language::En, &session, proof, false).await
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

#[test]
fn postgres_password_login_links_to_available_recovery_routes() -> TestResult {
    recovery_links_in_child(false)
}

#[test]
fn postgres_mfa_login_links_to_available_recovery_routes() -> TestResult {
    recovery_links_in_child(true)
}

const RECOVERY_LINKS_CHILD: &str = "PORTAL_TEST_LOGIN_RECOVERY_LINKS";

fn recovery_links_in_child(mfa: bool) -> TestResult {
    for config in ["off", "unavailable", "reset-only", "keys-only", "on"] {
        let mut child = std::process::Command::new(std::env::current_exe()?);
        child
            .args([
                "--exact",
                "login_http::tests::login_recovery_links_child",
                "--nocapture",
            ])
            .env(RECOVERY_LINKS_CHILD, config)
            .env("OTERYN_ACCOUNT_LOGIN", "true")
            .env("OTERYN_ACCOUNT_MFA", mfa.to_string())
            .env("OTERYN_MFA_KEY", "12".repeat(32))
            .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.test")
            .env("OTERYN_ADMIN_PANEL", "true")
            .env("OTERYN_ADMIN_HOST", "staff.example.test")
            .env(
                "OTERYN_ACCOUNT_PASSWORD_RESET",
                (config != "off" && config != "keys-only").to_string(),
            )
            .env(
                "OTERYN_RESET_DELIVERY_KEY",
                if config == "unavailable" {
                    "invalid".into()
                } else {
                    "34".repeat(32)
                },
            )
            .env(
                "OTERYN_ACCOUNT_RECOVERY_KEYS",
                (config == "on" || config == "keys-only").to_string(),
            )
            .env(
                "OTERYN_ACCOUNT_EMAIL_CHANGE",
                (config == "on" || config == "unavailable").to_string(),
            )
            .env("OTERYN_SMTP_TLS_MODE", "starttls")
            .env("OTERYN_SMTP_PORT", "587")
            .env("OTERYN_SMTP_USERNAME", "test")
            .env("OTERYN_SMTP_PASSWORD", "test")
            .env("OTERYN_SMTP_FROM", "test@example.test")
            .env_remove("OTERYN_SMTP_HOST");
        if config == "on" {
            child.env("OTERYN_SMTP_HOST", "mail.example.test");
        }
        let output = child.output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{config}: {stdout}\n{stderr}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn login_recovery_links_child() -> TestResult {
    let Ok(config) = std::env::var(RECOVERY_LINKS_CHILD) else {
        return Ok(());
    };
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = db.pool.clone();
    let (reset_routes, password_reset) = crate::reset_http::configured_router(pool.clone());
    let (email_routes, email_recovery) = crate::email_change_http::configured_router(pool.clone());
    let app = oteryn_web::router(oteryn_web::AppState { db: pool.clone() }, "static")
        .merge(configured_router(pool.clone()))
        .merge(reset_routes)
        .merge(email_routes);
    let app = crate::mfa_http::configured(app, pool.clone())?
        .layer(Extension(RecoveryRouteAvailability {
            password_reset,
            email_recovery,
        }))
        .layer(axum::middleware::from_fn_with_state(
            oteryn_web::chrome::Shell {
                registry: Default::default(),
                sessions: SessionLayer::new(pool.clone()),
            },
            staff_host::shell,
        ));
    let app = staff_host::configured(crate::with_proxy_policy(
        app,
        pool.clone(),
        Default::default(),
    ))?;
    let mfa = std::env::var("OTERYN_ACCOUNT_MFA").as_deref() == Ok("true");
    let reset = matches!(config.as_str(), "on" | "reset-only");
    let keys = matches!(config.as_str(), "on" | "keys-only");
    for (lang, reset_label, key_label, email_label, mfa_label) in [
        (
            "en",
            "Reset password",
            "Recover account",
            "Recover your email address",
            "Disable two-factor authentication",
        ),
        (
            "pl",
            "Zresetuj hasło",
            "Odzyskaj konto",
            "Odzyskaj adres e-mail",
            "Wyłącz uwierzytelnianie dwuskładnikowe",
        ),
    ] {
        for host in ["portal.example.test", "staff.example.test"] {
            let staff = host == "staff.example.test";
            // Give each host/locale combination its own browser source.
            let octet = match (lang, staff) {
                ("en", false) => 51,
                ("en", true) => 52,
                (_, false) => 53,
                (_, true) => 54,
            };
            let browser_request = |method, path: &str, cookie: &str, form: &str| {
                let mut req = request(method, path, cookie, form)?;
                req.headers_mut().insert(header::HOST, host.parse()?);
                req.headers_mut()
                    .insert(header::ORIGIN, format!("https://{host}").parse()?);
                req.extensions_mut().insert(ConnectInfo(
                    format!("192.0.2.{octet}:1234").parse::<SocketAddr>()?,
                ));
                Ok::<_, Box<dyn std::error::Error>>(req)
            };
            let send = |method, path: &str, cookie: &str, form: &str| {
                Ok::<_, Box<dyn std::error::Error>>(
                    app.clone()
                        .oneshot(browser_request(method, path, cookie, form)?),
                )
            };
            let login_path = format!("/{lang}/login");
            let login = send("GET", &login_path, "", "")?.await?;
            assert_eq!(login.status(), StatusCode::OK);
            let guest = cookie(&login)?;
            let html = body(login).await?;
            let csrf_fields = format!("_csrf={}", csrf(&html)?);
            let verifier = Verifier::from_lookup(|key| {
                Some(
                    match key {
                        "OTERYN_TURNSTILE_ENABLED" | "OTERYN_ADMIN_PANEL" => "true",
                        "OTERYN_TURNSTILE_SITE_KEY" | "OTERYN_TURNSTILE_SECRET_KEY" => "test",
                        "OTERYN_PUBLIC_ORIGIN" => "https://portal.example.test",
                        "OTERYN_ADMIN_HOST" => "staff.example.test",
                        _ => return None,
                    }
                    .into(),
                )
            })?
            .ok_or("Turnstile fixture")?;
            // An absent Turnstile token is denied before contacting the provider.
            let mut denied_req = browser_request("POST", &login_path, &guest, &csrf_fields)?;
            denied_req.extensions_mut().insert(verifier);
            let denied = app.clone().oneshot(denied_req).await?;
            assert_eq!(denied.status(), StatusCode::UNPROCESSABLE_ENTITY);
            let denied_html = body(denied).await?;
            let mfa_alias = if mfa {
                let alias = send("GET", &format!("/{lang}/mfa/login"), &guest, "")?.await?;
                assert_eq!(alias.status(), StatusCode::OK);
                Some(body(alias).await?)
            } else {
                None
            };
            assert_eq!(html.contains(&format!("href=\"/{lang}/register\"")), !staff);
            assert!(html.contains(&format!("action=\"/{lang}/login\"")));
            for (route, label, linked, reachable) in [
                ("forgot-password", reset_label, reset, reset),
                ("recovery-key", key_label, keys, keys),
                ("mfa/disable", mfa_label, mfa && keys, mfa && keys),
                (
                    "email-change/recover",
                    email_label,
                    config == "on" && !staff,
                    matches!(config.as_str(), "on" | "unavailable") && !staff,
                ),
            ] {
                let path = format!("/{lang}/{route}");
                let href = format!("href=\"{path}\"");
                assert_eq!(html.contains(&href), linked, "{host} {path}");
                assert_eq!(
                    denied_html.contains(&href),
                    linked,
                    "{host} {path} after Turnstile refusal"
                );
                if linked {
                    assert!(
                        html.contains(&format!("{href}>{label}</a>")),
                        "{host} {path}"
                    );
                }
                if let Some(alias) = &mfa_alias {
                    assert_eq!(alias.contains(&href), linked, "{host} {path} via MFA alias");
                }
                let form = send("GET", &path, &guest, "")?.await?;
                assert_eq!(
                    form.status(),
                    if reachable {
                        StatusCode::OK
                    } else {
                        StatusCode::NOT_FOUND
                    },
                    "{host} {path}"
                );
                if !reachable {
                    assert_eq!(
                        send("POST", &path, &guest, &csrf_fields)?.await?.status(),
                        StatusCode::NOT_FOUND,
                        "{host} {path}"
                    );
                }
                if !linked {
                    continue;
                }
                let form_html = body(form).await?;
                let token = csrf(&form_html)?;
                assert_eq!(
                    send("POST", &path, &guest, "")?.await?.status(),
                    StatusCode::FORBIDDEN
                );
                if route == "forgot-password" {
                    let email = format!(
                        "{lang}-{}@example.test",
                        if staff { "staff" } else { "player" }
                    );
                    let account: uuid::Uuid = sqlx::query_scalar(
                        "INSERT INTO accounts (email,password_hash,locale,status,email_verified_at)
                         VALUES ($1,'unused',$2,'active',now()) RETURNING id",
                    )
                    .bind(&email)
                    .bind(lang)
                    .fetch_one(&pool)
                    .await?;
                    if staff {
                        sqlx::query(
                            "INSERT INTO account_roles (account_id,role_id)
                                     SELECT $1,id FROM roles WHERE key='platform_admin'",
                        )
                        .bind(account)
                        .execute(&pool)
                        .await?;
                    }
                    let fields =
                        serde_urlencoded::to_string([("_csrf", token), ("email", &email)])?;
                    let response = send("POST", &path, &guest, &fields)?.await?;
                    assert_eq!(response.status(), StatusCode::FOUND);
                    assert_eq!(response.headers()[header::LOCATION], path);
                    let queued: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM outbox
                         WHERE kind='email.password-reset' AND payload->>'account_id'=$1)",
                    )
                    .bind(account.to_string())
                    .fetch_one(&pool)
                    .await?;
                    assert!(queued, "{host} {path}");
                }
            }
        }
    }
    db.close().await
}
