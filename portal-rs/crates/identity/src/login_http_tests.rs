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
    let app = router(pool.clone(), false, SessionLayer::new(pool));
    for path in [
        "/en/login",
        "/en/login?restart_session=1",
        "/pl/login?restart_session=1",
    ] {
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
                    establish(&pool, Language::En, &session, proof, None, None).await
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
fn r2_concurrent_native_login_forms_bind_their_own_attempts() -> TestResult {
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", "login_http::tests::native_login_attempts_child", "--nocapture"])
        .env("OTERYN_R2_NATIVE_LOGIN_CHILD", "true")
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
    ));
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
        assert!(body(form).await?.contains(&format!("action=\"{action}\"")));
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
    assert_eq!(resumed_checkout.headers()[header::LOCATION], checkout);
    assert_eq!(
        app.clone()
            .oneshot(request("GET", "/en/login", &authenticated, "")?)
            .await?
            .headers()[header::LOCATION],
        "/en/"
    );
    let late_form = app
        .clone()
        .oneshot(request("GET", "/en/login", &guest, "")?)
        .await?;
    assert_eq!(late_form.status(), StatusCode::CONFLICT);
    assert!(!late_form.headers().contains_key(header::SET_COOKIE));

    assert_eq!(
        sqlx::query_scalar::<_, uuid::Uuid>("SELECT account_id FROM web_sessions")
            .fetch_one(&db.pool)
            .await?,
        account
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
    let first_cookie = cookie(&first)?;
    let second_cookie = cookie(&second)?;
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
                &jar,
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
        for proof in [
            main.clone(),
            format!(
                "__Host-oteryn_native_{selector}={}",
                main.split_once('=').ok_or("cookie")?.1
            ),
        ] {
            for lang in ["en", "pl"] {
                let path = format!("/{lang}/login?native_login={selector}");
                let response = app
                    .clone()
                    .oneshot(request("GET", &path, &proof, "")?)
                    .await?;
                assert!(!response.headers().contains_key(header::SET_COOKIE));
                assert!(!body(response).await?.contains("/oauth/authorize"));
            }
        }
        let restart = format!("/oauth/authorize?restart_session=1&{fields}");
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
        if uses_main_cookie {
            assert!(!begin.headers().contains_key(header::SET_COOKIE));
        } else {
            proof = cookie(&begin)?;
            assert!(proof.starts_with("__Host-oteryn_native_"));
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
        let restart = format!("/oauth/authorize?restart_session=1&{fields}");
        assert_native_restart(conflict, lang, &restart).await?;
        if uses_main_cookie {
            let direct = send(&recovered, request("GET", &target, &proof, "")?).await?;
            assert_native_restart(direct, lang, &restart).await?;
        }
        let unbound = send(&recovered, request("GET", &login_path, "", "")?).await?;
        assert_eq!(unbound.status(), StatusCode::BAD_REQUEST);
        if !uses_main_cookie {
            let wrong_selector = uuid::Uuid::now_v7();
            let wrong_path = format!("/{lang}/login?native_login={wrong_selector}");
            let (_, raw) = proof.split_once('=').ok_or("attempt cookie")?;
            let wrong_proof = format!("__Host-oteryn_native_{wrong_selector}={raw}");
            let unbound = send(&recovered, request("GET", &wrong_path, &wrong_proof, "")?).await?;
            assert_eq!(unbound.status(), StatusCode::BAD_REQUEST);
            assert!(!unbound.headers().contains_key(header::SET_COOKIE));
        }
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
        let bad_client = restart.replace("native-test", "unknown-client");
        for req in [
            follow(&restart, "cross-site")?,
            follow(&bad_client, "same-origin")?,
        ] {
            let refused = send(&recovered, req).await?;
            assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
            assert!(!refused.headers().contains_key(header::LOCATION));
            assert!(!refused.headers().contains_key(header::SET_COOKIE));
        }

        let fresh = send(&recovered, follow(&restart, "same-origin")?).await?;
        assert_eq!(fresh.status(), StatusCode::SEE_OTHER);
        let fresh_path = fresh.headers()[header::LOCATION].to_str()?.to_owned();
        assert!(fresh_path.starts_with(&format!("/{lang}/login?native_login=")));
        assert_ne!(fresh_path, login_path);
        let jar = format!("{proof}; {}", cookie(&fresh)?);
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
