use super::*;
use axum::{
    Form, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use std::sync::{Arc, Mutex};

const SITE_KEY: &str = "fixture-public-site-key";
const SECRET: &str = "fixture-private-siteverify-key";
const TESTING_SECRET: &str = "1x0000000000000000000000000000000AA";
const PRODUCTION_TEST_MODE: &str = "production-testing-secret";
const PASSWORD: &str = "a turnstile browser test password";
const EMAIL: &str = "turnstile-existing@example.test";
const ORIGIN: &str = "https://localhost";
const REDIRECT: &str = "http://127.0.0.1:43210/callback";
const WIDGET: &str = "https://challenges.cloudflare.com";
const PROOF: &str = "fixture-siteverify-response-token";
const RESET_LINK: &str = r#"<p><a href="/en/forgot-password">Reset password</a></p>"#;

#[test]
fn turnstile_browser_forms() -> TestResult {
    if std::env::var_os(CHILD).is_some() {
        return run_case("turnstile::turnstile_browser_forms", false);
    }
    let dir = tempfile::tempdir()?;
    for mode in ["off", "off-mfa", "on", "mfa"] {
        launch_case(
            "turnstile::turnstile_browser_forms",
            false,
            dir.path(),
            mode,
        )?;
    }
    Ok(())
}

#[test]
fn turnstile_missing_keys_stop_startup() -> TestResult {
    if std::env::var_os(CHILD).is_some() {
        return run_case("turnstile::turnstile_missing_keys_stop_startup", false);
    }
    let dir = tempfile::tempdir()?;
    for key in ["OTERYN_TURNSTILE_SITE_KEY", "OTERYN_TURNSTILE_SECRET_KEY"] {
        launch_case(
            "turnstile::turnstile_missing_keys_stop_startup",
            false,
            dir.path(),
            key,
        )?;
    }
    Ok(())
}

#[test]
fn turnstile_testing_secret_stops_production_startup() -> TestResult {
    let test = "turnstile::turnstile_testing_secret_stops_production_startup";
    if std::env::var_os(CHILD).is_some() {
        return run_case(test, false);
    }
    let dir = tempfile::tempdir()?;
    launch_case(test, false, dir.path(), PRODUCTION_TEST_MODE)
}

pub(super) fn configure_child(command: &mut Command, mode: &str) {
    command
        .env("TURNSTILE_TEST_MODE", mode)
        .env(
            "OTERYN_TURNSTILE_ENABLED",
            if mode.starts_with("off") {
                "false"
            } else {
                "true"
            },
        )
        .env("OTERYN_TURNSTILE_SITE_KEY", SITE_KEY)
        .env("OTERYN_TURNSTILE_SECRET_KEY", SECRET)
        .env(
            "OTERYN_TERMS_VERSION",
            oteryn_identity::consents::DEFAULT_LEGAL_VERSION,
        )
        .env(
            "OTERYN_PRIVACY_VERSION",
            oteryn_identity::consents::DEFAULT_LEGAL_VERSION,
        )
        .env("OTERYN_ACCOUNT_LOGIN", "true")
        .env(
            "OTERYN_ACCOUNT_MFA",
            if mode.ends_with("mfa") {
                "true"
            } else {
                "false"
            },
        )
        .env("OTERYN_ACCOUNT_PASSWORD_RESET", "true")
        .env("OTERYN_RESET_DELIVERY_KEY", "19".repeat(32))
        .env("OTERYN_SMTP_HOST", "localhost")
        .env("OTERYN_SMTP_USERNAME", "fixture")
        .env("OTERYN_SMTP_PASSWORD", "fixture")
        .env("OTERYN_MAIL_FROM", "fixture@example.test")
        .env("TRUSTED_PROXIES", "127.0.0.1")
        .env(
            "PORTAL_OAUTH_CONFIG",
            serde_json::json!({
                "enabled": true,
                "clients": [{"client_id":"native-test","redirect_uris":[REDIRECT]}],
            })
            .to_string(),
        );
    if mode == "off" {
        command.env_remove("OTERYN_TURNSTILE_ENABLED");
    } else if mode.starts_with("OTERYN_") {
        command.env_remove(mode);
    } else if mode == PRODUCTION_TEST_MODE {
        command
            .env("OTERYN_ENV", "production")
            .env("OTERYN_TURNSTILE_SECRET_KEY", TESTING_SECRET);
    }
}

pub(super) fn check_logs(mode: &str, stdout: &str, stderr: &str) {
    for output in [stdout, stderr] {
        assert!(!output.contains(SECRET), "secret in log output");
        assert!(
            !output.contains(TESTING_SECRET),
            "testing secret in log output"
        );
        assert!(!output.contains(PROOF), "response token in log output");
    }
    let warnings = stderr
        .matches("Turnstile verification unavailable; using existing login rate limits")
        .count();
    assert_eq!(warnings, usize::from(matches!(mode, "on" | "mfa")));
}

type VerificationCalls = Arc<Mutex<Vec<BTreeMap<String, String>>>>;
async fn siteverify(
    State(calls): State<VerificationCalls>,
    Form(fields): Form<BTreeMap<String, String>>,
) -> Response {
    let token = fields.get("response").cloned().unwrap_or_default();
    if let Ok(mut calls) = calls.lock() {
        calls.push(fields);
    }
    match token.as_str() {
        PROOF => {
            axum::Json(serde_json::json!({"success":true,"hostname":"localhost"})).into_response()
        }
        "wrong-host" => {
            axum::Json(serde_json::json!({"success":true,"hostname":"other.example.test"}))
                .into_response()
        }
        "malformed" => (StatusCode::OK, "not json").into_response(),
        "oversized" => (StatusCode::OK, "x".repeat(4097)).into_response(),
        "non-200" => (
            StatusCode::TEMPORARY_REDIRECT,
            [("location", "/must-not-follow")],
        )
            .into_response(),
        "timeout" => std::future::pending().await,
        _ => axum::Json(
            serde_json::json!({"success":false,"error-codes":["invalid-input-response"]}),
        )
        .into_response(),
    }
}

pub(super) async fn exercise(pool: &PgPool) -> TestResult {
    let mode = std::env::var("TURNSTILE_TEST_MODE")?;
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .try_init()
        .map_err(|error| error.to_string())?;
    if mode == PRODUCTION_TEST_MODE {
        let result =
            tokio::time::timeout(Duration::from_secs(3), crate::run(crate::Role::Serve)).await;
        let error = match result {
            Ok(Err(error)) => error,
            _ => return Err("serve did not refuse the production testing secret".into()),
        };
        assert!(
            matches!(
                error.downcast_ref::<oteryn_identity::abuse::turnstile::ConfigError>(),
                Some(oteryn_identity::abuse::turnstile::ConfigError::TestingSecretInProduction)
            ),
            "{error}"
        );
        assert!(!error.to_string().contains(TESTING_SECRET));
        return Ok(());
    }
    if mode.starts_with("OTERYN_") {
        let result =
            tokio::time::timeout(Duration::from_secs(3), crate::run(crate::Role::Serve)).await;
        let error = match result {
            Ok(Err(error)) => error.to_string(),
            _ => return Err(format!("startup did not report missing {mode}").into()),
        };
        assert!(error.contains(&mode), "{error}");
        assert!(!error.contains(SECRET));
        return Ok(());
    }
    let verifier = oteryn_identity::abuse::turnstile::Verifier::from_env()?;
    assert!(!format!("{verifier:?}").contains(SECRET));
    assert_eq!(verifier.is_some(), !mode.starts_with("off"));
    let address: SocketAddr = std::env::var("OTERYN_BIND")?.parse()?;
    let verify_listener = tokio::net::TcpListener::bind(std::env::var(RETIRED_BINDS[0])?).await?;
    let calls = VerificationCalls::default();
    let server_calls = calls.clone();
    let stub = tokio::spawn(async move {
        axum::serve(
            verify_listener,
            Router::new()
                .route("/siteverify", post(siteverify))
                .route(
                    "/must-not-follow",
                    post(|| async {
                        axum::Json(serde_json::json!({"success":true,"hostname":"localhost"}))
                    }),
                )
                .with_state(server_calls),
        )
        .await
    });
    let account = seed(pool).await?;
    let serve = tokio::task::spawn_local(async { crate::run(crate::Role::Serve).await });
    let result = async {
        wait_for_serve(&serve, address).await?;
        let reset = http(address, "GET", "/en/reset-password", "", "", "").await?;
        assert_eq!(reset.status, 200);
        assert!(!reset.body.contains(WIDGET));
        assert!(
            !reset
                .headers
                .get("content-security-policy")
                .ok_or("CSP")?
                .contains(WIDGET)
        );
        if mode == "mfa" {
            let alias = http(address, "GET", "/en/mfa/login", "", "", "").await?;
            assert_eq!(alias.status, 307);
            assert_eq!(
                alias.headers.get("location").map(String::as_str),
                Some("/en/login")
            );
            let challenge = http(address, "GET", "/en/mfa/challenge", "", "", "").await?;
            assert!(!challenge.body.contains(WIDGET));
            assert!(
                !challenge
                    .headers
                    .get("content-security-policy")
                    .ok_or("CSP")?
                    .contains(WIDGET)
            );
        }
        for (path, expected) in [
            ("/en/login", 302),
            ("/pl/forgot-password", 302),
            ("/register", 303),
        ] {
            let page_path = if path == "/register" {
                "/en/register"
            } else {
                path
            };
            let page = http(address, "GET", page_path, "", "", "").await?;
            assert_eq!(page.status, 200, "{page_path}");
            if path == "/en/login" {
                assert!(page.body.contains(RESET_LINK));
            }
            assert_eq!(
                page.body
                    .contains("data-sitekey=\"fixture-public-site-key\""),
                !mode.starts_with("off"),
                "{page_path}"
            );
            let csp = page.headers.get("content-security-policy").ok_or("CSP")?;
            assert_eq!(
                csp.contains(WIDGET),
                !mode.starts_with("off"),
                "{page_path}"
            );
            let nonce = csp
                .split_once("'nonce-")
                .and_then(|(_, rest)| rest.split('\'').next());
            if mode.starts_with("off") {
                let normalized_body = page.body.replace(browser_csrf(&page.body)?, "{csrf}");
                let normalized_body = if page_path == "/en/login" {
                    login_snapshot_with_verified_reset_link(&normalized_body, &mode)?
                } else {
                    normalized_body
                };
                let normalized_csp =
                    nonce.map_or_else(|| csp.clone(), |nonce| csp.replace(nonce, "{nonce}"));
                let (digest, expected_csp) = disabled_page_baseline(page_path, &mode)?;
                assert_eq!(
                    format!("{:x}", Sha256::digest(normalized_body)),
                    digest,
                    "{page_path}"
                );
                assert_eq!(normalized_csp, expected_csp, "{page_path}");
            } else {
                assert!(csp.contains(&format!("frame-src {WIDGET}")), "{csp}");
                let nonce = nonce.ok_or("missing CSP nonce")?;
                assert!(page.body.contains(&format!(
                    "nonce=\"{nonce}\" src=\"{WIDGET}/turnstile/v0/api.js\""
                )));
            }
            let cookie = page
                .headers
                .get("set-cookie")
                .ok_or("cookie")?
                .split(';')
                .next()
                .ok_or("session cookie")?;
            let csrf = browser_csrf(&page.body)?;
            let registration = path == "/register";
            let fields = if registration {
                registration_fields(address, cookie, csrf).await?
            } else {
                serde_urlencoded::to_string([
                    ("_csrf", csrf),
                    ("email", EMAIL),
                    ("password", PASSWORD),
                ])?
            };

            if !mode.starts_with("off") {
                let calls_before = calls.lock().map_err(|_| "siteverify capture")?.len();
                let denied = http(
                    address,
                    "POST",
                    path,
                    cookie,
                    "invalid-csrf",
                    &format!("_csrf=invalid-csrf&cf-turnstile-response={PROOF}"),
                )
                .await?;
                assert_eq!(denied.status, 403, "{path}");
                assert_eq!(
                    calls.lock().map_err(|_| "siteverify capture")?.len(),
                    calls_before
                );
                let mut baseline = side_effects(pool).await?;
                for proof in [
                    "",
                    "invalid",
                    "wrong-host",
                    "malformed",
                    "oversized",
                    "non-200",
                    "timeout",
                ] {
                    let outage = matches!(proof, "malformed" | "oversized" | "non-200" | "timeout");
                    if outage
                        && (path.ends_with("/login") || (proof == "timeout" && path != "/register"))
                    {
                        continue;
                    }
                    let submission = if proof.is_empty() {
                        fields.clone()
                    } else {
                        format!("{fields}&cf-turnstile-response={proof}")
                    };
                    let response = http(address, "POST", path, cookie, csrf, &submission).await?;
                    let expected = if outage { 503 } else { 422 };
                    assert_eq!(response.status, expected, "{path} {proof}");
                    if expected == 422 {
                        assert!(response.body.contains("cf-turnstile"), "{path}");
                        if path == "/en/login" {
                            assert!(response.body.contains(RESET_LINK));
                        }
                        let error = if path.starts_with("/pl/") {
                            "Ukończ weryfikację"
                        } else {
                            "Complete the security check"
                        };
                        assert!(response.body.contains(error), "{path}");
                    }
                    // Even provider refusals consume exactly one source attempt.
                    let before = baseline[5].as_i64().ok_or("rate-limit count")?;
                    baseline[5] = serde_json::json!(before + 1);
                    assert_eq!(side_effects(pool).await?, baseline, "{path} {proof}");
                    if registration {
                        // This matrix visits more refusal types than the live
                        // registration cap allows in a single window.
                        sqlx::query("DELETE FROM web_rate_limits WHERE limiter_name='identity-registration-attempt'")
                            .execute(pool).await?;
                        baseline[5] = serde_json::json!(before);
                    }
                }
            }
            let proof = if mode.starts_with("off") {
                String::new()
            } else {
                format!("&cf-turnstile-response={PROOF}")
            };
            let response = http(
                address,
                "POST",
                path,
                cookie,
                csrf,
                &format!("{fields}{proof}"),
            )
            .await?;
            assert_eq!(response.status, expected, "{path}");
        }
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM accounts")
                .fetch_one(pool)
                .await?,
            2
        );
        for kind in ["email.verify", "email.password-reset"] {
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM outbox WHERE kind=$1")
                    .bind(kind)
                    .fetch_one(pool)
                    .await?,
                1,
                "{kind}"
            );
        }
        assert_eq!(authenticated_sessions(pool, account).await?, 1);
        if !mode.starts_with("off") {
            oauth_exchange(pool, address, account).await?;
            {
                let calls = calls.lock().map_err(|_| "siteverify capture")?;
                assert_eq!(
                    calls
                        .iter()
                        .filter(|fields| fields.get("response").is_some_and(|v| v == PROOF))
                        .count(),
                    3
                );
                for fields in calls.iter() {
                    assert!(
                        fields.get("secret").is_some_and(|value| value == SECRET),
                        "wrong secret"
                    );
                    assert!(
                        fields
                            .get("remoteip")
                            .is_some_and(|value| value == "203.0.113.17"),
                        "wrong resolved IP"
                    );
                }
            }
            let calls_before = calls.lock().map_err(|_| "siteverify capture")?.len();
            for (path, policy) in [
                ("/en/login", "identity-login-source"),
                ("/pl/forgot-password", "identity-password-recovery-source"),
                ("/en/register", "identity-registration-attempt"),
            ] {
                let page = http(address, "GET", path, "", "", "").await?;
                let cookie = page.headers.get("set-cookie").ok_or("cookie")?
                    .split(';').next().ok_or("session cookie")?;
                let csrf = browser_csrf(&page.body)?;
                let form = format!("_csrf={csrf}&cf-turnstile-response={PROOF}");
                if path.ends_with("/register") {
                    sqlx::query("UPDATE registration_abuse_policy SET enabled=false")
                        .execute(pool).await?;
                    let paused = http(address, "POST", path, cookie, csrf, &form).await?;
                    assert_eq!(paused.status, 503);
                    assert_eq!(calls.lock().map_err(|_| "siteverify capture")?.len(), calls_before);
                    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
                        .execute(pool).await?;
                }
                assert!(sqlx::query("UPDATE web_rate_limits SET count=1000 WHERE limiter_name=$1")
                    .bind(policy).execute(pool).await?.rows_affected() > 0);
                // Windows are clock-aligned: also exhaust the next one so a minute
                // boundary between the update and the POST cannot reset the budget.
                let window: i32 = if path.ends_with("/register") {
                    sqlx::query_scalar("SELECT rate_window_seconds FROM registration_abuse_policy")
                        .fetch_one(pool).await?
                } else {
                    60
                };
                sqlx::query(
                    "INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count) \
                     SELECT limiter_name,key_hash,window_start+make_interval(secs=>$2),1000 \
                     FROM web_rate_limits WHERE limiter_name=$1 \
                     ON CONFLICT (limiter_name,key_hash,window_start) DO UPDATE SET count=1000",
                )
                .bind(policy).bind(f64::from(window)).execute(pool).await?;
                let limited = http(address, "POST", path, cookie, csrf, &form).await?;
                assert_eq!(limited.status, 429, "{path}");
                assert!(limited.headers.contains_key("retry-after"), "{path}");
                assert_eq!(calls.lock().map_err(|_| "siteverify capture")?.len(), calls_before);
                sqlx::query("DELETE FROM web_rate_limits WHERE limiter_name=$1")
                    .bind(policy).execute(pool).await?;
            }
            stub.abort();
            let _ = stub.await;
            for path in ["/pl/login", "/en/forgot-password", "/pl/register"] {
                let page = http(address, "GET", path, "", "", "").await?;
                let cookie = page
                    .headers
                    .get("set-cookie")
                    .ok_or("cookie")?
                    .split(';')
                    .next()
                    .ok_or("session cookie")?;
                let csrf = browser_csrf(&page.body)?;
                let form = serde_urlencoded::to_string([
                    ("_csrf", csrf),
                    ("email", EMAIL),
                    ("password", PASSWORD),
                    ("cf-turnstile-response", PROOF),
                ])?;
                let response = http(address, "POST", path, cookie, csrf, &form).await?;
                assert_eq!(
                    response.status,
                    if path.ends_with("/login") { 302 } else { 503 },
                    "{path}"
                );
            }
            assert_eq!(authenticated_sessions(pool, account).await?, 2);
        } else {
            assert!(calls.lock().map_err(|_| "siteverify capture")?.is_empty());
            stub.abort();
        }
        Ok(())
    }
    .await;
    if serve.is_finished() {
        return serve.await?;
    }
    serve.abort();
    let _ = serve.await;
    result
}

// Verify the exact insertion after the login form, then compare the remaining
// markup byte for byte with the Turnstile-off snapshot.
fn login_snapshot_with_verified_reset_link(html: &str, mode: &str) -> TestResult<String> {
    const ACTION: &str = r#"action="/en/login""#;
    let (before, form) = html.split_once(ACTION).ok_or("login form action")?;
    let (fields, after) = form.split_once("</form>").ok_or("login form end")?;
    let gap = if mode == "off-mfa" { "\n\n" } else { "\n" };
    let suffix = after
        .strip_prefix(gap)
        .and_then(|after| after.strip_prefix(RESET_LINK))
        .and_then(|after| after.strip_prefix('\n'))
        .ok_or("password reset link after login form")?;
    Ok(format!("{before}{ACTION}{fields}</form>{gap}{suffix}"))
}

// Captured on 8b8b8e21. The comparison normalizes per-request CSRF and CSP values.
fn disabled_page_baseline(path: &str, mode: &str) -> TestResult<(&'static str, &'static str)> {
    const STANDARD: &str = "default-src 'none'; script-src 'self' 'nonce-{nonce}'; style-src 'self'; img-src 'self' data:; font-src 'self'; connect-src 'self'; form-action 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";
    const MFA: &str = "default-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; font-src 'self'; img-src 'self'";
    match path {
        "/en/login" if mode == "off-mfa" => Ok((
            "b9070623edeb268ceb00c1532e2de3ce3bf9682ac2485b9cde2eafdb95567c6d",
            MFA,
        )),
        "/en/login" => Ok((
            "7e56cd683a7b9d44bd89ad064aeee153f3f7e0b954f53a94e5f5b62675b6d2f2",
            STANDARD,
        )),
        "/pl/forgot-password" => Ok((
            "be0fda2980e9b1662e712c97eaec228edcfa714165c2c60e2d2cf0ac7b83fdfa",
            STANDARD,
        )),
        "/en/register" => Ok((
            "422847df198721b0c0b631dff94bd7e8e4750fbe94d0f8351f6e23b07f097957",
            STANDARD,
        )),
        _ => Err("no disabled form baseline".into()),
    }
}

async fn authenticated_sessions(pool: &PgPool, account: Uuid) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
            .bind(account)
            .fetch_one(pool)
            .await?,
    )
}

async fn seed(pool: &PgPool) -> TestResult<Uuid> {
    oteryn_db::test_support::seed_final_signup_editions(
        pool,
        oteryn_identity::consents::DEFAULT_LEGAL_VERSION,
    )
    .await?;
    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
        .execute(pool)
        .await?;
    let digest = oteryn_identity::breach::sha1_hex(PASSWORD);
    sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact) VALUES($1,'{}',now()+interval '1 hour',true,pg_current_xact_id())")
        .bind(&digest[..5]).execute(pool).await?;
    Ok(sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'active','en',now()) RETURNING id")
        .bind(EMAIL).bind(oteryn_identity::password::hash(PASSWORD)?).fetch_one(pool).await?)
}

async fn side_effects(pool: &PgPool) -> TestResult<serde_json::Value> {
    Ok(sqlx::query_scalar(
        "SELECT jsonb_build_array(
        (SELECT count(*) FROM accounts),
        (SELECT count(*) FROM account_email_tokens),
        (SELECT count(*) FROM outbox),
        (SELECT count(*) FROM web_sessions WHERE account_id IS NOT NULL),
        (SELECT count(*) FROM account_mfa_tokens),
        (SELECT coalesce(sum(count), 0) FROM web_rate_limits),
        (SELECT count(*) FROM registration_work)
    )",
    )
    .fetch_one(pool)
    .await?)
}

async fn registration_fields(address: SocketAddr, cookie: &str, csrf: &str) -> TestResult<String> {
    let response = http(
        address,
        "POST",
        "/register/abuse/challenge",
        cookie,
        csrf,
        "",
    )
    .await?;
    assert_eq!(response.status, 200);
    let challenge: serde_json::Value = serde_json::from_str(&response.body)?;
    let token = challenge["token"].as_str().ok_or("proof-of-work token")?;
    let nonce = (0..2_000_000)
        .map(|n| n.to_string())
        .find(|nonce| oteryn_identity::abuse::valid_solution(token, nonce))
        .ok_or("unsolved proof")?;
    let version = oteryn_identity::consents::DEFAULT_LEGAL_VERSION;
    Ok(serde_urlencoded::to_string([
        ("_csrf", csrf),
        ("email", "turnstile-new@example.test"),
        ("password", PASSWORD),
        ("password_confirmation", PASSWORD),
        ("terms", version),
        ("privacy", version),
        ("work_token", token),
        ("work_nonce", &nonce),
    ])?)
}

async fn oauth_exchange(pool: &PgPool, address: SocketAddr, account: Uuid) -> TestResult {
    use oteryn_gameauth::oauth::{self, Authorization};
    let code = oauth::authorize(
        pool,
        &oauth::Config::from_env(),
        account,
        &Authorization {
            response_type: "code".into(),
            client_id: "native-test".into(),
            redirect_uri: REDIRECT.into(),
            scope: "game:ticket".into(),
            state: "test-oauth-state".into(),
            code_challenge: "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM".into(),
            code_challenge_method: "S256".into(),
        },
    )
    .await?;
    let body = serde_urlencoded::to_string([
        ("grant_type", "authorization_code"),
        ("client_id", "native-test"),
        ("redirect_uri", REDIRECT),
        (
            "code_verifier",
            "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
        ),
        ("code", &code),
    ])?;
    let response = http(address, "POST", "/oauth/token", "", "", &body).await?;
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert!(body["access_token"].is_string());
    Ok(())
}

struct Http {
    status: u16,
    headers: BTreeMap<String, String>,
    body: String,
}
async fn http(
    address: SocketAddr,
    method: &str,
    path: &str,
    cookie: &str,
    csrf: &str,
    body: &str,
) -> TestResult<Http> {
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nOrigin: {ORIGIN}\r\nAccept: text/html\r\nAccept-Language: en\r\nX-Forwarded-For: 203.0.113.17\r\nCookie: {cookie}\r\nX-CSRF-Token: {csrf}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );
    let reply = tokio::time::timeout(Duration::from_secs(8), async {
        let mut connection = tokio::net::TcpStream::connect(address).await?;
        connection.write_all(request.as_bytes()).await?;
        let mut reply = Vec::new();
        connection.read_to_end(&mut reply).await?;
        std::io::Result::Ok(reply)
    })
    .await??;
    let reply = std::str::from_utf8(&reply)?;
    assert!(!reply.contains(SECRET), "secret in HTTP response");
    assert!(!reply.contains(PROOF), "response token in HTTP response");
    let (head, body) = reply
        .split_once("\r\n\r\n")
        .ok_or("HTTP header terminator")?;
    let status = head
        .split_whitespace()
        .nth(1)
        .ok_or("HTTP status")?
        .parse()?;
    let headers = head
        .lines()
        .filter_map(|line| line.split_once(": "))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
    Ok(Http {
        status,
        headers,
        body: body.to_owned(),
    })
}
