//! OAuth authorize through the full `oteryn_web::router` for an MFA-enrolled account.
//!
//! The router reads `OTERYN_MFA_KEY` and `PORTAL_OAUTH_CONFIG` from the environment and the
//! workspace forbids `unsafe` (`std::env::set_var`), so the parent test runs `router_flow` in a
//! child test process that carries those variables; nothing else in this run sees them.
use crate::{AccountId, login::Credentials, mfa::Mfa, verify::token_hash};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use sqlx::PgPool;
use std::{
    io::{self, Write},
    sync::{Arc, Mutex},
};
use tower::ServiceExt;
use tracing_subscriber::{filter::Targets, layer::SubscriberExt};
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const CHILD: &str = "PORTAL_OAUTH_MFA_WEB_CHILD";
const KEY: [u8; 32] = [7; 32];
const PASSWORD: &str = "test password";
const CSRF: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const REDIRECT: &str = "http://127.0.0.1:43210/callback";
// SOURCE: RFC 7636 Appendix B, public PKCE S256 test vector.
const AUTHORIZATION: [(&str, &str); 7] = [
    ("response_type", "code"),
    ("client_id", "native-test"),
    ("redirect_uri", REDIRECT),
    ("scope", "game:ticket"),
    ("state", "random-state-for-test"),
    (
        "code_challenge",
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM",
    ),
    ("code_challenge_method", "S256"),
];

#[test]
fn postgres_web_oauth_authorize_requires_account_bound_mfa() -> Result {
    if std::env::var_os("PORTAL_TEST_DATABASE_URL").is_none() {
        eprintln!("SKIPPED OAuth MFA web PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    }
    let key: String = KEY.iter().map(|b| format!("{b:02x}")).collect();
    let config = serde_json::json!({"enabled": true, "clients": [{"client_id": "native-test", "redirect_uris": [REDIRECT]}]});
    let output = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "oauth_mfa_web_tests::router_flow",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .env("OTERYN_MFA_KEY", key)
        .env("PORTAL_OAUTH_CONFIG", config.to_string())
        .env("OTERYN_ACCOUNT_LOGIN", "true")
        // gameauth/src/tickets/mod.rs:60 gates the OAuth ticket scope on both settings.
        .env("OTERYN_ENV", "testing")
        .env("PORTAL_GAME_TICKETS_ENABLED", "true")
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("1 passed"), "{stdout}\n{stderr}");
    assert!(!stderr.contains("SKIPPED"), "{stderr}");
    Ok(())
}

/// Runs only inside the child process started above.
#[tokio::test]
async fn router_flow() -> Result {
    if std::env::var_os(CHILD).is_none() {
        return Ok(());
    }
    // Schema creation and migrations are setup, not the guarded flow; in a full
    // parallel test binary they contend with every other migrating test.
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    tokio::time::timeout(std::time::Duration::from_secs(60), flow(&db)).await??;
    db.close().await
}

async fn flow(db: &Database) -> Result {
    let mfa = Mfa::new(db.pool.clone(), KEY);
    let (owner, grant) = db.mfa_login(&mfa, "owner@example.test").await?;
    let (other, other_grant) = db.mfa_login(&mfa, "other@example.test").await?;
    assert!(mfa.satisfied(other, &other_grant).await?);
    assert!(!mfa.satisfied(owner, &other_grant).await?);
    let app = oteryn_web::router(
        oteryn_web::AppState {
            db: db.pool.clone(),
        },
        "static",
    )
    .layer(axum::Extension(axum::extract::ConnectInfo(
        std::net::SocketAddr::from(([127, 0, 0, 1], 4321)),
    )));
    // A password-only session and a session holding another account's grant are refused.
    let password_only = db.session(owner, None).await?;
    let foreign = db.session(owner, Some(&other_grant)).await?;
    for cookie in [&password_only, &foreign] {
        for response in [
            app.clone().oneshot(show(cookie)?).await?,
            app.clone().oneshot(approve(cookie)?).await?,
        ] {
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            let location = response.headers()[header::LOCATION].to_str()?;
            let selector = location
                .strip_prefix("/en/login?native_login=")
                .ok_or("MFA login selector")?;
            let bound: (String, String) = sqlx::query_as(
                "SELECT attempt->>'target', attempt->>'step_up' FROM web_sessions,
                 jsonb_array_elements(data->'native_login_attempts') AS attempt
                 WHERE account_id IS NULL AND attempt->>'id'=$1",
            )
            .bind(selector)
            .fetch_one(&db.pool)
            .await?;
            assert_eq!(bound.0, show("")?.uri().to_string());
            assert_eq!(bound.1, owner.to_string());
            assert!(
                response
                    .headers()
                    .get_all(header::SET_COOKIE)
                    .iter()
                    .any(|value| value
                        .to_str()
                        .is_ok_and(|value| value.starts_with("__Host-oteryn_native_")))
            );
        }
    }
    assert_eq!(db.codes().await?, 0);
    // The owner's session with the grant from the real MFA completion gets consent and a code.
    let proven = db.session(owner, Some(&grant)).await?;
    let response = app.clone().oneshot(show(&proven)?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(body.contains("name=\"decision\" value=\"approve\""));
    assert!(body.contains(CSRF));
    let response = app.clone().oneshot(approve(&proven)?).await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let location = response
        .headers()
        .get(header::LOCATION)
        .ok_or("location")?
        .to_str()?;
    assert!(
        location.starts_with(&format!("{REDIRECT}?code=")),
        "{location}"
    );
    assert!(
        location.ends_with("&state=random-state-for-test"),
        "{location}"
    );
    assert_eq!(db.codes().await?, 1);
    Ok(())
}

fn show(cookie: &str) -> Result<Request<Body>> {
    Ok(Request::get(format!(
        "/oauth/authorize?{}",
        serde_urlencoded::to_string(AUTHORIZATION)?
    ))
    .header(header::COOKIE, cookie)
    .header(header::ACCEPT_LANGUAGE, "en")
    .body(Body::empty())?)
}

fn approve(cookie: &str) -> Result<Request<Body>> {
    let mut form = AUTHORIZATION.to_vec();
    form.extend([("_csrf", CSRF), ("decision", "approve")]);
    Ok(Request::post("/oauth/authorize")
        .header(header::COOKIE, cookie)
        .header(header::ACCEPT_LANGUAGE, "en")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(serde_urlencoded::to_string(form)?))?)
}

struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}
impl Database {
    async fn new() -> Result<Option<Self>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED OAuth MFA web PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = oteryn_db::lazy_pool(&url)?;
        let schema = format!("oauth_mfa_web_test_{}", uuid::Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let path = schema.clone();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(4)
            .after_connect(move |conn, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(path)
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        Ok(Some(Self {
            pool,
            admin,
            schema,
        }))
    }
    /// Enrolls TOTP, then signs in with password and a recovery code; returns the web grant.
    async fn mfa_login(&self, mfa: &Mfa, email: &str) -> Result<(AccountId, String)> {
        let id: AccountId = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'active','en',now()) RETURNING id")
            .bind(email).bind(crate::password::hash(PASSWORD)?).fetch_one(&self.pool).await?;
        let enrollment = mfa.enroll(id, PASSWORD).await?.ok_or("enrollment")?;
        let secret = totp_rs::Secret::try_from_base32(&enrollment.secret)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        let code = totp_rs::Builder::new()
            .with_secret(secret)
            .build()?
            .generate(now)
            .to_string();
        let codes = mfa.confirm(id, PASSWORD, &code).await?.ok_or("confirm")?;
        let required: bool =
            sqlx::query_scalar("SELECT login_mfa_required FROM accounts WHERE id=$1")
                .bind(id)
                .fetch_one(&self.pool)
                .await?;
        assert!(required);
        let challenge = mfa
            .begin_login(&Credentials {
                email: email.to_owned(),
                password: PASSWORD.to_owned(),
            })
            .await?
            .ok_or("challenge")?;
        let auth = mfa
            .complete(&challenge.token, codes.first().ok_or("code")?, false)
            .await?
            .ok_or("complete")?;
        assert_eq!(auth.account, id);
        Ok((id, auth.grant))
    }
    /// A signed-in web session row, holding `grant` under the session key the MFA flow uses.
    async fn session(&self, id: AccountId, grant: Option<&str>) -> Result<String> {
        let raw = format!(
            "{}{}",
            uuid::Uuid::now_v7().simple(),
            uuid::Uuid::now_v7().simple()
        );
        let data = grant.map_or_else(
            || serde_json::json!({}),
            |g| serde_json::json!({ crate::mfa::SESSION_GRANT_KEY: g }),
        );
        sqlx::query("INSERT INTO web_sessions (id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,data,authorization_generation) SELECT $1,id,$3,'test',now()+interval '1 hour',now()+interval '2 hours',$4::text::jsonb,native_security_generation FROM accounts WHERE id=$2").bind(token_hash(&raw)).bind(id).bind(CSRF).bind(data.to_string()).execute(&self.pool).await?;
        Ok(format!("__Host-oteryn_session={raw}"))
    }
    async fn codes(&self) -> Result<i64> {
        Ok(
            sqlx::query_scalar("SELECT count(*) FROM oauth_authorization_codes")
                .fetch_one(&self.pool)
                .await?,
        )
    }
    async fn close(self) -> Result {
        self.pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await?;
        self.admin.close().await;
        Ok(())
    }
}

const CHALLENGE_CHILD: &str = "PORTAL_NATIVE_CHALLENGE_WEB_CHILD";
const RETURN: &str = "http://127.0.0.1:50123/callback";
const RETURN_STATE: &str = "Zm9yLXRoZS1uYXRpdmUtbG9naW4tY2hhbGxlbmdlLXRlc3Q";
// SOURCE: RFC 7636 Appendix B, public PKCE S256 test vector.
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";

/// OTERYN_NATIVE_LOGIN_CHALLENGE_V1 through the full `oteryn_web::router`: a
/// source-triggered challenge stays completable under the shared limiter, a
/// failing outer audit does not replace the committed 403, a signed-out
/// browser returns to the exact challenge after sign-in, and the token and
/// challenge routes share one 40-a-minute budget.
#[test]
fn postgres_web_native_challenge_completes_through_the_router() -> Result {
    if std::env::var_os(CHALLENGE_CHILD).is_some() {
        return Ok(());
    }
    if std::env::var_os("PORTAL_TEST_DATABASE_URL").is_none() {
        eprintln!(
            "SKIPPED native challenge web PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset"
        );
        return Ok(());
    }
    let config = serde_json::json!({"enabled": true, "clients": [{"client_id": "native-test", "redirect_uris": [REDIRECT]}]});
    let output = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "oauth_mfa_web_tests::challenge_router_flow",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHALLENGE_CHILD, "1")
        .env("PORTAL_OAUTH_CONFIG", config.to_string())
        .env("OTERYN_ACCOUNT_LOGIN", "true")
        // gameauth/src/tickets/mod.rs:60 gates the challenge's ticket scope on both settings.
        .env("OTERYN_ENV", "testing")
        .env("PORTAL_GAME_TICKETS_ENABLED", "true")
        .env("PORTAL_NATIVE_LOGIN_CHALLENGE", r#"{"enabled":true}"#)
        .env(
            "PORTAL_NATIVE_LOGIN_CHALLENGE_KEYS",
            "k1=CQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQk",
        )
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("1 passed"), "{stdout}\n{stderr}");
    assert!(!stderr.contains("SKIPPED"), "{stderr}");
    Ok(())
}

/// Runs only inside the child process started above.
#[tokio::test(flavor = "current_thread")]
async fn challenge_router_flow() -> Result {
    if std::env::var_os(CHALLENGE_CHILD).is_none() {
        return Ok(());
    }
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    tokio::time::timeout(std::time::Duration::from_secs(60), challenge_flow(&db)).await??;
    db.close().await
}

fn query_value(location: &str, key: &str) -> Result<String> {
    let query = location.split_once('?').ok_or("query")?.1;
    let pairs: Vec<(String, String)> = serde_urlencoded::from_str(query)?;
    Ok(pairs
        .into_iter()
        .find(|(k, _)| k == key)
        .ok_or("missing query value")?
        .1)
}

fn token_post(body: String) -> Result<Request<Body>> {
    Ok(Request::post("/oauth/token")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))?)
}

#[derive(Clone, Default)]
struct TraceCapture(Arc<Mutex<Vec<u8>>>);

impl Write for TraceCapture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("trace buffer lock poisoned"))?
            .write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn assert_challenge_traces(capture: &TraceCapture, credentials: &[(&str, &str)]) -> Result {
    let bytes = capture.0.lock().map_err(|_| "trace buffer lock poisoned")?;
    let output = std::str::from_utf8(&bytes)?;
    for (label, credential) in credentials {
        assert!(!credential.is_empty(), "missing test credential: {label}");
        assert!(
            !output.contains(credential),
            "captured tracing exposed the test {label}"
        );
    }
    for (method, route, status) in [
        ("GET", "/oauth/authorize", 200),
        ("POST", "/oauth/authorize", 302),
        ("POST", "/oauth/token", 401),
        ("POST", "/oauth/token", 403),
        ("GET", "/oauth/challenge", 303),
        ("GET", "/oauth/challenge", 200),
        ("POST", "/oauth/challenge", 302),
        ("POST", "/oauth/token", 200),
        ("POST", "/oauth/token", 400),
        ("POST", "/oauth/token", 429),
        ("GET", "/oauth/challenge", 429),
    ] {
        let span = format!("method={method} route=\"{route}\"");
        let response = format!("status={status}");
        assert!(
            output.lines().any(|line| line.contains(&span)
                && line.contains("finished processing request")
                && line.contains(&response)),
            "missing request trace for {method} {route} with status {status}"
        );
    }
    Ok(())
}

async fn challenge_flow(db: &Database) -> Result {
    let capture = TraceCapture::default();
    let writer = capture.clone();
    let subscriber = tracing_subscriber::registry()
        // Omit SQL query timings, whose digits can coincide with the browser answer.
        .with(
            Targets::new()
                .with_default(tracing::Level::TRACE)
                .with_target("sqlx::query", tracing::Level::WARN),
        )
        .with(
            tracing_subscriber::fmt::layer()
                .without_time()
                .with_ansi(false)
                .with_writer(move || writer.clone()),
        );
    let _subscriber = tracing::subscriber::set_default(subscriber);
    let id: AccountId = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('native@example.test',$1,'active','en',now()) RETURNING id")
        .bind(crate::password::hash(PASSWORD)?).fetch_one(&db.pool).await?;
    let cookie = db.session(id, None).await?;
    let app = oteryn_web::router(
        oteryn_web::AppState {
            db: db.pool.clone(),
        },
        "static",
    )
    .layer(axum::Extension(axum::extract::ConnectInfo(
        std::net::SocketAddr::from(([127, 0, 0, 1], 4321)),
    )));
    assert_eq!(
        app.clone().oneshot(show(&cookie)?).await?.status(),
        StatusCode::OK
    );
    let response = app.clone().oneshot(approve(&cookie)?).await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let code = query_value(
        response
            .headers()
            .get(header::LOCATION)
            .ok_or("location")?
            .to_str()?,
        "code",
    )?;
    let exchange = serde_urlencoded::to_string([
        ("grant_type", "authorization_code"),
        ("client_id", "native-test"),
        ("redirect_uri", REDIRECT),
        ("code_verifier", VERIFIER),
        ("code", code.as_str()),
    ])?;
    // Nineteen refused token requests from the same source, then the real one:
    // the twentieth attempt in the minute is challenged, not throttled.
    for _ in 0..19 {
        let r = app
            .clone()
            .oneshot(token_post(exchange.replace("native-test", "unknown"))?)
            .await?;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }
    // The outer refusal audit fails from here on; the committed 403 still wins.
    sqlx::query("CREATE FUNCTION refuse_http_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.event='oauth_http_refused' THEN RAISE EXCEPTION 'audit unavailable'; END IF; RETURN NEW; END $$")
        .execute(&db.pool).await?;
    sqlx::query("CREATE TRIGGER refuse_http_audit BEFORE INSERT ON oauth_security_events FOR EACH ROW EXECUTE FUNCTION refuse_http_audit()")
        .execute(&db.pool).await?;
    let r = app.clone().oneshot(token_post(exchange.clone())?).await?;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let body: serde_json::Value = serde_json::from_slice(&to_bytes(r.into_body(), 4096).await?)?;
    assert_eq!(body["error"], "oteryn_challenge_required");
    let challenge = body["challenge_id"]
        .as_str()
        .ok_or("challenge_id")?
        .to_owned();
    sqlx::query("DROP TRIGGER refuse_http_audit ON oauth_security_events")
        .execute(&db.pool)
        .await?;
    // The browser check and the retry pass the shared limiter. The browser
    // starts signed out and is sent to sign in.
    let query = serde_urlencoded::to_string([
        ("client_id", "native-test"),
        ("challenge_id", challenge.as_str()),
        ("redirect_uri", RETURN),
        ("state", RETURN_STATE),
    ])?;
    let target = format!("/oauth/challenge?{query}");
    let r = app
        .clone()
        .oneshot(
            Request::get(&target)
                .header(header::ACCEPT_LANGUAGE, "en")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    let location = r.headers().get(header::LOCATION).ok_or("login")?.to_str()?;
    let selector = location
        .strip_prefix("/en/login?native_login=")
        .ok_or("native login selector")?;
    let _: uuid::Uuid = selector.parse()?;
    let guest = set_cookie(&r)?;
    assert!(guest.starts_with("__Host-oteryn_native_"));
    assert!(r.headers().get_all(header::SET_COOKIE).iter().all(|value| {
        value
            .to_str()
            .is_ok_and(|value| !value.starts_with("__Host-oteryn_session="))
    }));
    let (stored, rollback): (String, String) = sqlx::query_as(
        "SELECT attempt->>'target', data->>'oauth_return' FROM web_sessions,
         jsonb_array_elements(data->'native_login_attempts') AS attempt
         WHERE account_id IS NULL AND attempt->>'id'=$1",
    )
    .bind(selector)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(stored, target);
    assert_eq!(rollback, target);
    assert!(!sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT FROM web_sessions WHERE account_id IS NOT NULL AND data ? 'oauth_return')",
    )
    .fetch_one(&db.pool)
    .await?);
    let signed_in = cookie;
    let r = app
        .clone()
        .oneshot(
            Request::get(&target)
                .header(header::COOKIE, &signed_in)
                .header(header::ACCEPT_LANGUAGE, "en")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(r.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(r.into_body(), 65536).await?.to_vec())?;
    let csrf = CSRF;
    let answer: String = html
        .split("aria-describedby=\"challenge-alternative\">")
        .nth(1)
        .and_then(|v| v.split("</strong>").next())
        .ok_or("code")?
        .chars()
        .filter(char::is_ascii_digit)
        .collect();
    let r = app
        .clone()
        .oneshot(
            Request::post("/oauth/challenge")
                .header(header::COOKIE, &signed_in)
                .header(header::ACCEPT_LANGUAGE, "en")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("{query}&_csrf={csrf}&answer={answer}")))?,
        )
        .await?;
    assert_eq!(r.status(), StatusCode::FOUND);
    let proof = query_value(
        r.headers().get(header::LOCATION).ok_or("back")?.to_str()?,
        "code",
    )?;
    let retry = format!(
        "{exchange}&{}",
        serde_urlencoded::to_string([
            ("challenge_id", challenge.as_str()),
            ("challenge_token", proof.as_str()),
        ])?
    );
    let r = app.clone().oneshot(token_post(retry.clone())?).await?;
    assert_eq!(r.status(), StatusCode::OK);
    let tokens: serde_json::Value = serde_json::from_slice(&to_bytes(r.into_body(), 4096).await?)?;
    let access = tokens["access_token"].as_str().ok_or("access token")?;
    let refresh = tokens["refresh_token"].as_str().ok_or("refresh token")?;
    let replay = app.clone().oneshot(token_post(retry)?).await?;
    assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
    // One budget for both routes: from a fresh window, token and challenge
    // requests alternate, forty pass and the forty-first and -second (one of
    // each) are refused. The limiter's window is wall-clock; a run that
    // straddles a rollover is repeated once.
    for round in 0..2 {
        sqlx::query("DELETE FROM web_rate_limits WHERE limiter_name='oauth-challenge-source'")
            .execute(&db.pool)
            .await?;
        let mut statuses = Vec::new();
        for n in 0..42 {
            let request = if n % 2 == 0 {
                token_post(exchange.replace("native-test", "unknown"))?
            } else {
                Request::get(&target)
                    .header(header::COOKIE, &signed_in)
                    .header(header::ACCEPT_LANGUAGE, "en")
                    .body(Body::empty())?
            };
            statuses.push(app.clone().oneshot(request).await?.status());
        }
        let windows: i64 = sqlx::query_scalar(
            "SELECT count(DISTINCT window_start) FROM web_rate_limits WHERE limiter_name='oauth-challenge-source'",
        )
        .fetch_one(&db.pool)
        .await?;
        if windows == 1 {
            assert!(
                statuses[..40]
                    .iter()
                    .all(|s| *s != StatusCode::TOO_MANY_REQUESTS),
                "{statuses:?}"
            );
            assert_eq!(statuses[40..], [StatusCode::TOO_MANY_REQUESTS; 2]);
            return assert_challenge_traces(
                &capture,
                &[
                    ("OAuth code", &code),
                    ("PKCE verifier", VERIFIER),
                    ("challenge ID", &challenge),
                    ("challenge answer", &answer),
                    ("challenge proof", &proof),
                    ("access token", access),
                    ("refresh token", refresh),
                    ("CSRF token", csrf),
                    (
                        "signed-in session token",
                        signed_in.split_once('=').ok_or("session cookie")?.1,
                    ),
                    (
                        "anonymous session token",
                        guest.split_once('=').ok_or("session cookie")?.1,
                    ),
                ],
            );
        }
        assert_eq!(round, 0, "the limiter window rolled over twice");
    }
    Err("the shared budget was never checked".into())
}

fn set_cookie(response: &axum::response::Response) -> Result<String> {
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
