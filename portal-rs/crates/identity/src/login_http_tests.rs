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
        .env("PORTAL_OAUTH_CONFIG", config.to_string())
        .env(
            "PORTAL_NATIVE_LOGIN_CHALLENGE",
            serde_json::json!({"enabled": matches!(mode, "challenge" | "challenge-restart"),
                "source_attempts": if mode == "challenge-restart" { 1 } else { 20 },
                "policy_version": if mode == "challenge-restart" { 2 } else { 1 }})
            .to_string(),
        )
        .env("OTERYN_ACCOUNT_LOGIN", "true")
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
    let expected = if mode == "enabled" { target } else { "/en/" };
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
async fn postgres_native_challenge_restart_after_real_login() -> TestResult {
    if std::env::var_os(OAUTH_RETURN_TEST_CHILD).is_none() {
        return run_oauth_return_test(
            "login_http::tests::postgres_native_challenge_restart_after_real_login",
            "challenge-restart",
        );
    }
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let password = oteryn_identity::password::hash("test password")?;
    let account: uuid::Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('owner@example.test',$1,'active','en',now()) RETURNING id").bind(&password).fetch_one(&db.pool).await?;
    sqlx::query("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('other@example.test',$1,'active','pl',now())").bind(&password).execute(&db.pool).await?;
    let build = || {
        oteryn_web::router(
            oteryn_web::AppState {
                db: db.pool.clone(),
            },
            "static",
        )
        .merge(configured_router(db.pool.clone()))
    };
    let app = build();
    let owner = native_challenge_login(&app, "en", "", "owner@example.test").await?;
    let owner_cookie = cookie(&owner)?;
    let owner_csrf: String =
        sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    let authorize_query = OAUTH_RETURN_TARGET
        .split_once('?')
        .ok_or("authorize query")?
        .1;
    for (condition, lang) in [
        ("live", "en"),
        ("expired", "pl"),
        ("completed", "en"),
        ("policy", "pl"),
        ("foreign", "pl"),
    ] {
        let approved = app
            .clone()
            .oneshot(request(
                "POST",
                "/oauth/authorize",
                &owner_cookie,
                &format!("{authorize_query}&_csrf={owner_csrf}&decision=approve"),
            )?)
            .await?;
        assert_eq!(approved.status(), StatusCode::FOUND);
        let redirect: Vec<(String, String)> = serde_urlencoded::from_str(
            approved.headers()[header::LOCATION]
                .to_str()?
                .split_once('?')
                .ok_or("redirect query")?
                .1,
        )?;
        let code = redirect
            .iter()
            .find(|(key, _)| key == "code")
            .ok_or("OAuth code")?
            .1
            .as_str();
        let exchanged = app
            .clone()
            .oneshot(request(
                "POST",
                "/oauth/token",
                "",
                &serde_urlencoded::to_string([
                    ("grant_type", "authorization_code"),
                    ("client_id", "native-test"),
                    ("redirect_uri", "http://127.0.0.1:50123/callback"),
                    ("code", code),
                    (
                        "code_verifier",
                        "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
                    ),
                ])?,
            )?)
            .await?;
        assert_eq!(exchanged.status(), StatusCode::FORBIDDEN);
        let challenge: serde_json::Value = serde_json::from_str(&body(exchanged).await?)?;
        let id: uuid::Uuid = challenge["challenge_id"]
            .as_str()
            .ok_or("challenge id")?
            .parse()?;
        let query = format!(
            "client_id=native-test&challenge_id={id}&redirect_uri=http%3A%2F%2F127.0.0.1%3A50124%2Fcallback&state=random-state-for-test"
        );
        let target = format!("/oauth/challenge?{query}");
        let guest = app
            .clone()
            .oneshot(native_challenge_request("GET", &target, "", "", lang)?)
            .await?;
        assert_eq!(guest.status(), StatusCode::SEE_OTHER);
        assert_eq!(guest.headers()[header::LOCATION], format!("/{lang}/login"));
        let guest = cookie(&guest)?;

        let prompt = app
            .clone()
            .oneshot(native_challenge_request(
                "GET",
                &target,
                &owner_cookie,
                "",
                lang,
            )?)
            .await?;
        assert_eq!(prompt.status(), StatusCode::OK);
        let prompt = body(prompt).await?;
        let answer: String = prompt
            .split_once("aria-describedby=\"challenge-alternative\">")
            .and_then(|(_, rest)| rest.split_once("</strong>"))
            .ok_or("challenge answer")?
            .0
            .chars()
            .filter(char::is_ascii_digit)
            .collect();
        if condition == "completed" {
            let result = app
                .clone()
                .oneshot(native_challenge_request(
                    "POST",
                    "/oauth/challenge",
                    &owner_cookie,
                    &format!("{query}&_csrf={owner_csrf}&answer={answer}"),
                    lang,
                )?)
                .await?;
            assert_eq!(result.status(), StatusCode::FOUND);
        } else if condition == "expired" {
            sqlx::query(
                "UPDATE native_login_challenges SET expires_at=clock_timestamp() WHERE id=$1",
            )
            .bind(id)
            .execute(&db.pool)
            .await?;
        } else if condition == "policy" {
            sqlx::query("UPDATE native_login_challenges SET policy_version=1 WHERE id=$1")
                .bind(id)
                .execute(&db.pool)
                .await?;
        }
        let email = if condition == "foreign" {
            "other@example.test"
        } else {
            "owner@example.test"
        };
        let worker = build();
        let signed_in = native_challenge_login(&worker, lang, &guest, email).await?;
        assert_eq!(signed_in.headers()[header::LOCATION], target);
        let signed_in = cookie(&signed_in)?;
        let resumed = worker
            .clone()
            .oneshot(native_challenge_request(
                "GET", &target, &signed_in, "", lang,
            )?)
            .await?;
        let resumed_status = resumed.status();
        assert_eq!(
            resumed_status,
            if condition == "live" {
                StatusCode::OK
            } else {
                StatusCode::BAD_REQUEST
            },
            "{condition}"
        );
        let resumed_html = body(resumed).await?;
        let restart = if lang == "en" {
            "start sign-in again from the game client"
        } else {
            "rozpocznij logowanie ponownie w kliencie gry"
        };
        if condition != "live" {
            assert!(resumed_html.contains(restart), "{condition}");
            assert!(!resumed_html.contains("name=\"answer\""));
        }
        let (csrf_token, pending): (String, Option<String>) = sqlx::query_as(
            "SELECT csrf_token,data->>'oauth_return' FROM web_sessions WHERE id_hash=$1",
        )
        .bind(oteryn_identity::verify::token_hash(
            signed_in.split_once('=').ok_or("session cookie")?.1,
        ))
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(pending, None);
        let result = worker
            .oneshot(native_challenge_request(
                "POST",
                "/oauth/challenge",
                &signed_in,
                &format!("{query}&_csrf={csrf_token}&answer={answer}"),
                lang,
            )?)
            .await?;
        assert_eq!(
            result.status(),
            if condition == "live" {
                StatusCode::FOUND
            } else {
                StatusCode::BAD_REQUEST
            },
            "{condition}"
        );
        if condition != "live" {
            assert!(!result.headers().contains_key(header::LOCATION));
            assert!(body(result).await?.contains(restart), "{condition}");
        }
        let state: (bool, i32) = sqlx::query_as("SELECT completed_at IS NOT NULL,answer_attempts FROM native_login_challenges WHERE id=$1")
            .bind(id).fetch_one(&db.pool).await?;
        assert_eq!(state, (matches!(condition, "live" | "completed"), 0));
    }
    db.close().await?;
    Ok(())
}

async fn native_challenge_login(
    app: &Router,
    lang: &str,
    guest: &str,
    email: &str,
) -> Result<Response, Box<dyn std::error::Error>> {
    let path = format!("/{lang}/login");
    let response = app
        .clone()
        .oneshot(request("GET", &path, guest, "")?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let guest = if guest.is_empty() {
        cookie(&response)?
    } else {
        guest.to_owned()
    };
    let html = body(response).await?;
    let result = app
        .clone()
        .oneshot(request(
            "POST",
            &path,
            &guest,
            &format!(
                "_csrf={}&email={email}&password=test+password",
                csrf(&html)?
            ),
        )?)
        .await?;
    assert_eq!(result.status(), StatusCode::FOUND);
    Ok(result)
}

fn native_challenge_request(
    method: &str,
    path: &str,
    cookie: &str,
    body: &str,
    lang: &str,
) -> Result<Request<Body>, Box<dyn std::error::Error>> {
    let mut request = request(method, path, cookie, body)?;
    request
        .headers_mut()
        .insert(header::ACCEPT_LANGUAGE, lang.parse()?);
    Ok(request)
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
        for mode in ["enabled", "disabled", "malformed"] {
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
        "enabled" => (OAUTH_RETURN_TARGET, StatusCode::SEE_OTHER),
        "disabled" => (OAUTH_RETURN_TARGET, StatusCode::NOT_FOUND),
        "malformed" => ("/oauth/authorize?state=s", StatusCode::BAD_REQUEST),
        _ => return Err("unexpected OAuth test mode".into()),
    };
    for locale in ["pl", "en"] {
        signup_oauth_return(&db.pool, locale, target, status).await?;
    }
    db.close().await
}

async fn signup_oauth_return(
    pool: &PgPool,
    locale: &'static str,
    target: &str,
    oauth_status: StatusCode,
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
    if resume {
        assert_eq!(
            oauth.headers()[header::LOCATION],
            format!("/{locale}/login")
        );
    }

    let register = format!("/{locale}/register");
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
        resume.then_some(target),
    );
    let html = body(form).await?;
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
    let verify = format!("/{locale}/verify-email?token={token}");
    let second = app();
    let response = send(&second, "POST", &verify, &signed_up, "").await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let confirmation = send(&second, "GET", &verify, &signed_up, "").await?;
    let html = body(confirmation).await?;
    let verify_csrf = csrf(&html)?;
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
        resume.then_some(target),
    );
    assert!(sqlx::query_scalar::<_, bool>(
        "SELECT a.status='active' AND a.email_verified_at IS NOT NULL AND t.used_at IS NOT NULL FROM accounts a JOIN account_email_tokens t ON t.account_id=a.id WHERE a.id=$1 AND t.purpose='verify_email'"
    ).bind(account).fetch_one(pool).await?);
    let login = format!("/{locale}/login");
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
    let redirect = if resume { target } else { home.as_str() };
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
    let destination = send(&second, "GET", redirect, &authenticated, "").await?;
    assert_eq!(destination.status(), StatusCode::OK);
    let html = body(destination).await?;
    if resume {
        assert!(html.contains("name=\"decision\" value=\"approve\""));
    } else {
        assert!(!html.contains("href=\"/oauth/authorize"));
    }
    Ok(())
}
