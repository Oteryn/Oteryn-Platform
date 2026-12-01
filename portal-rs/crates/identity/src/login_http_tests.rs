#[path = "login_test_db.rs"]
mod database;
use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Request, header},
};
use tower::ServiceExt;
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
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.split(';').next())
        .find(|value| value.starts_with(&format!("{}=", session::COOKIE_NAME)))
        .ok_or("missing cookie")?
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
                    establish(
                        &pool,
                        Language::En,
                        &session,
                        proof,
                        (false, &Attempt::default()),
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

const OAUTH_RETURN_CHILD: &str = "PORTAL_TEST_OAUTH_RETURN_CHILD";
const CALLBACK: &str = "http://127.0.0.1:43210/callback";

pub(crate) fn oauth_subprocess(
    name: &str,
    enabled: bool,
) -> Result<bool, Box<dyn std::error::Error>> {
    if std::env::var(OAUTH_RETURN_CHILD).as_deref() == Ok(name) {
        return Ok(false);
    }
    let config = serde_json::json!({
        "enabled": enabled,
        "clients": [{"client_id": "native-test", "redirect_uris": [CALLBACK]}]
    });
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", name, "--nocapture"])
        .env(OAUTH_RETURN_CHILD, name)
        .env("PORTAL_OAUTH_CONFIG", config.to_string())
        .env_remove("PORTAL_NATIVE_LOGIN_CHALLENGE")
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{stderr}"
    );
    Ok(true)
}

pub(crate) fn oauth_form(state: &str) -> Result<String, serde_urlencoded::ser::Error> {
    let state = format!("oauth-test-state-{state}");
    serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", "native-test"),
        ("redirect_uri", CALLBACK),
        ("scope", "game:ticket"),
        ("state", state.as_str()),
        (
            "code_challenge",
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM",
        ),
        ("code_challenge_method", "S256"),
    ])
}

pub(crate) fn oauth_web(pool: &PgPool) -> Router {
    oteryn_web::router(oteryn_web::AppState { db: pool.clone() }, "static")
}

pub(crate) async fn oauth_tab(
    app: &Router,
    state: &str,
    guest: &str,
    language: &str,
) -> Result<(String, String, Response), Box<dyn std::error::Error>> {
    let target = format!("/oauth/authorize?{}", oauth_form(state)?);
    let mut req = request("GET", &target, guest, "")?;
    req.headers_mut()
        .insert(header::ACCEPT_LANGUAGE, language.parse()?);
    let response = app.clone().oneshot(req).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()[header::LOCATION].to_str()?.to_owned();
    assert!(
        location.starts_with(&format!("/{language}/login?oauth_attempt=")),
        "{location}"
    );
    Ok((target, location, response))
}

#[tokio::test]
async fn postgres_password_oauth_tabs_resume_exact_callbacks() -> TestResult {
    if oauth_subprocess(
        "login_http::tests::postgres_password_oauth_tabs_resume_exact_callbacks",
        true,
    )? {
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let hash = oteryn_identity::password::hash("test password")?;
    let account: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('tabs@example.test',$1,'active','en',now()) RETURNING id",
    )
    .bind(hash)
    .fetch_one(&db.pool)
    .await?;
    let web = oauth_web(&db.pool);
    let login = router(db.pool.clone(), true, SessionLayer::new(db.pool.clone()));
    let response = login
        .clone()
        .oneshot(request("GET", "/en/login", "", "")?)
        .await?;
    let guest = cookie(&response)?;
    let (a, b) = tokio::try_join!(
        oauth_tab(&web, "first-client", &guest, "en"),
        oauth_tab(&web, "second-client", &guest, "pl"),
    )?;
    let (first, login_a, _) = a;
    let (second, login_b, _) = b;
    let (_, expired, _) = oauth_tab(&web, "expired-client", &guest, "en").await?;
    let invalid = web
        .clone()
        .oneshot(request(
            "GET",
            "/oauth/authorize?client_id=bad",
            &guest,
            "",
        )?)
        .await?;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    let live_attempts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM web_sessions, LATERAL jsonb_object_keys(data->'oauth_sign_in')",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(live_attempts, 3);
    let expired_id = expired.split_once("oauth_attempt=").ok_or("attempt")?.1;
    sqlx::query(
        "UPDATE web_sessions SET data=jsonb_set(data,ARRAY['oauth_sign_in',$1,'expires'],'0')",
    )
    .bind(expired_id)
    .execute(&db.pool)
    .await?;
    let verified_account: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale) VALUES('verify-tab@example.test','unused','en') RETURNING id",
    ).fetch_one(&db.pool).await?;
    let verify_token = "c".repeat(64);
    sqlx::query(
        "INSERT INTO account_email_tokens(account_id,token_hash,purpose,expires_at)
                 VALUES($1,$2,'verify_email',now()+interval '1 hour')",
    )
    .bind(verified_account)
    .bind(oteryn_identity::verify::token_hash(&verify_token))
    .execute(&db.pool)
    .await?;
    let page = body(
        login
            .clone()
            .oneshot(request("GET", &login_a, &guest, "")?)
            .await?,
    )
    .await?;
    let verification = web
        .clone()
        .oneshot(request(
            "POST",
            &format!("/en/verify-email?token={verify_token}"),
            &guest,
            &format!("_csrf={}", csrf(&page)?),
        )?)
        .await?;
    assert_eq!(verification.status(), StatusCode::OK);
    let fresh = cookie(&verification)?;
    assert_ne!(guest, fresh);
    // Resolve the replacement cookie and attempts from a separate pool/router.
    let worker = db
        .pool
        .options()
        .clone()
        .connect_with((*db.pool.connect_options()).clone())
        .await?;
    let sign_in = router(worker.clone(), true, SessionLayer::new(worker.clone()));
    let page = body(
        sign_in
            .clone()
            .oneshot(request("GET", &login_a, &fresh, "")?)
            .await?,
    )
    .await?;
    assert!(page.contains(&format!("action=\"{login_a}\"")));
    let token = csrf(&page)?;
    let form = format!("_csrf={token}&email=tabs%40example.test&password=");
    let refused = sign_in
        .clone()
        .oneshot(request("POST", &login_a, &fresh, &format!("{form}wrong"))?)
        .await?;
    assert_eq!(refused.headers()[header::LOCATION], login_a);
    let no_csrf = sign_in
        .clone()
        .oneshot(request(
            "POST",
            &login_a,
            &fresh,
            "email=tabs%40example.test&password=test+password",
        )?)
        .await?;
    assert_eq!(no_csrf.status(), StatusCode::FORBIDDEN);
    let success = sign_in
        .clone()
        .oneshot(request(
            "POST",
            &login_a,
            &fresh,
            &format!("{form}test+password"),
        )?)
        .await?;
    assert_eq!(success.headers()[header::LOCATION], first);
    let signed_in = cookie(&success)?;
    assert_ne!(fresh, signed_in);

    // A different live session for the same account cannot resume this tab.
    let foreign = "f".repeat(64);
    sqlx::query("INSERT INTO web_sessions (id_hash,account_id,authorization_generation,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
                 SELECT sha256($1::bytea),id,native_security_generation,$2,'test',now()+interval '1 hour',now()+interval '1 hour' FROM accounts WHERE id=$3")
        .bind(foreign.as_bytes()).bind("e".repeat(64)).bind(account).execute(&db.pool).await?;
    let other = sign_in
        .clone()
        .oneshot(request(
            "GET",
            &login_b,
            &format!("{}={foreign}", session::COOKIE_NAME),
            "",
        )?)
        .await?;
    assert_eq!(other.headers()[header::LOCATION], "/pl/");
    let next = sign_in
        .clone()
        .oneshot(request("GET", &login_b, &signed_in, "")?)
        .await?;
    assert_eq!(next.headers()[header::LOCATION], second);
    for (location, home) in [(&login_a, "/en/"), (&login_b, "/pl/"), (&expired, "/en/")] {
        let response = sign_in
            .clone()
            .oneshot(request("GET", location, &signed_in, "")?)
            .await?;
        assert_eq!(response.headers()[header::LOCATION], home);
    }

    for (target, state) in [(first, "first-client"), (second, "second-client")] {
        let consent = web
            .clone()
            .oneshot(request("GET", &target, &signed_in, "")?)
            .await?;
        assert_eq!(consent.status(), StatusCode::OK);
        let html = body(consent).await?;
        let form = format!(
            "{}&_csrf={}&decision=approve",
            oauth_form(state)?,
            csrf(&html)?
        );
        let callback = web
            .clone()
            .oneshot(request("POST", "/oauth/authorize", &signed_in, &form)?)
            .await?;
        assert_eq!(callback.status(), StatusCode::FOUND);
        let location = callback.headers()[header::LOCATION].to_str()?;
        assert!(
            location.starts_with(&format!("{CALLBACK}?code="))
                && location.ends_with(&format!("&state=oauth-test-state-{state}"))
        );
    }
    let codes: i64 =
        sqlx::query_scalar("SELECT count(*) FROM oauth_authorization_codes WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(codes, 2);
    worker.close().await;
    db.close().await
}

#[tokio::test]
async fn postgres_oauth_off_has_no_sign_in_continuation() -> TestResult {
    if oauth_subprocess(
        "login_http::tests::postgres_oauth_off_has_no_sign_in_continuation",
        false,
    )? {
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let web = oauth_web(&db.pool);
    for path in [
        format!("/oauth/authorize?{}", oauth_form("disabled")?),
        "/oauth/challenge?state=disabled".to_owned(),
    ] {
        let response = web.clone().oneshot(request("GET", &path, "", "")?).await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(!response.headers().contains_key(header::LOCATION));
        assert!(!response.headers().contains_key(header::SET_COOKIE));
    }
    let login = router(db.pool.clone(), true, SessionLayer::new(db.pool.clone()));
    for language in ["en", "pl"] {
        let response = login
            .clone()
            .oneshot(request("GET", &format!("/{language}/login"), "", "")?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!body(response).await?.contains("oauth_attempt"));
    }
    db.close().await
}
