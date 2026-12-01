use super::*;
use axum::{
    body::Body,
    http::{Request, header},
};

const ORIGIN: &str = "https://portal.example.test";
const PASSWORD: &str = "a long replacement password";
const TEST_KEY: &str = "1111111111111111111111111111111111111111111111111111111111111111";

// Each configuration runs in a separate process so the actual router reads the
// flag and delivery settings without mutating the test runner's environment.
fn run_configuration(
    test: &str,
    mode: &str,
    login: bool,
    reset_enabled: bool,
    smtp: bool,
    origin: &str,
) -> TestResult {
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command
        .args(["--exact", test, "--nocapture"])
        .env("OTERYN_TEST_RESET_CONFIG", mode)
        .env("OTERYN_ACCOUNT_LOGIN", login.to_string())
        .env("OTERYN_ACCOUNT_PASSWORD_RESET", reset_enabled.to_string())
        .env("OTERYN_ACCOUNT_RECOVERY_KEYS", "true")
        .env("OTERYN_RESET_DELIVERY_KEY", TEST_KEY)
        .env("OTERYN_PUBLIC_ORIGIN", origin)
        .env_remove("OTERYN_SMTP_TLS_MODE")
        .env_remove("OTERYN_SMTP_PORT")
        .env_remove("OTERYN_SMTP_HOST")
        .env_remove("OTERYN_SMTP_USERNAME")
        .env_remove("OTERYN_SMTP_PASSWORD")
        .env_remove("OTERYN_MAIL_FROM");
    if smtp {
        command
            .env("OTERYN_SMTP_HOST", "smtp.example.test")
            .env("OTERYN_SMTP_USERNAME", "fixture")
            .env("OTERYN_SMTP_PASSWORD", "fixture")
            .env("OTERYN_MAIL_FROM", "fixture@example.test");
    }
    let output = command.output()?;
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{mode}: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn app(pool: &PgPool) -> Router {
    configured_router(pool.clone())
        .merge(crate::login_http::configured_router(pool.clone()))
        .layer(Extension(ConnectInfo(SocketAddr::from((
            [127, 0, 0, 1],
            1234,
        )))))
}

async fn account_state(pool: &PgPool, id: uuid::Uuid) -> Result<(String, bool, i64), sqlx::Error> {
    sqlx::query_as(
        "SELECT a.password_hash, r.used_at IS NOT NULL, a.native_security_generation
         FROM accounts a JOIN account_password_resets r ON r.account_id=a.id WHERE a.id=$1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
}

async fn prepare_password(pool: &PgPool) -> Result<(), sqlx::Error> {
    let digest = oteryn_identity::breach::sha1_hex(PASSWORD);
    sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact) VALUES($1,ARRAY[]::text[],now()+interval '1 hour',true,pg_current_xact_id())")
        .bind(&digest[..5])
        .execute(pool)
        .await?;
    Ok(())
}

fn reset_post(
    path: &str,
    cookie: &str,
    csrf: &str,
    token: &str,
    origin: &'static str,
) -> axum::extract::Request {
    let mut request = post(
        path,
        cookie,
        format!(
            "_csrf={csrf}&email=resend%40example.test&token={token}&password=a+long+replacement+password&password_confirmation=a+long+replacement+password"
        ),
    );
    request
        .headers_mut()
        .insert(header::ORIGIN, header::HeaderValue::from_static(origin));
    request
}

async fn html(response: Response) -> Result<String, Box<dyn std::error::Error>> {
    Ok(String::from_utf8(
        axum::body::to_bytes(response.into_body(), 100_000)
            .await?
            .to_vec(),
    )?)
}

#[tokio::test]
async fn completion_only_accepts_previously_issued_links_with_canonical_origin() -> TestResult {
    let Ok(mode) = std::env::var("OTERYN_TEST_RESET_CONFIG") else {
        let test = concat!(
            "reset_http::tests::configured",
            "::completion_only_accepts_previously_issued_links_with_canonical_origin"
        );
        run_configuration(
            test,
            "missing-smtp",
            true,
            true,
            false,
            &format!("{ORIGIN}/"),
        )?;
        // Full mode uses the same Origin and CSRF token checks.
        run_configuration(test, "full", true, true, true, &format!("{ORIGIN}/"))?;
        // An origin forbidden by the delivery validator must also be refused here.
        return run_configuration(
            test,
            "invalid-origin",
            true,
            true,
            false,
            "http://portal.example.test",
        );
    };

    for lang in ["en", "pl"] {
        let db = db::Database::open().await?.ok_or("PostgreSQL required")?;
        let id = resend_account(&db.pool).await?;
        let key = DeliveryKey::parse(TEST_KEY).ok_or("key")?;
        ForgotBrowser::open(&db.pool, key.clone())
            .await?
            .request(RESET_PRIMARY)
            .await?;
        let token = queued_reset_tokens(&db.pool, &key)
            .await?
            .pop()
            .ok_or("reset link")?;
        if lang == "pl" {
            // Older primary-email reset rows predate the recipient snapshot.
            sqlx::query(
                "UPDATE account_password_resets SET recovery_email=NULL WHERE account_id=$1",
            )
            .bind(id)
            .execute(&db.pool)
            .await?;
        }
        prepare_password(&db.pool).await?;
        let before = account_state(&db.pool, id).await?;
        let app = app(&db.pool);
        let forgot = format!("/{lang}/forgot-password");
        for method in ["GET", "POST"] {
            if mode != "full" {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method(method)
                            .uri(&forgot)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
            }
        }
        let reset_path = format!("/{lang}/reset-password");
        let link = format!("{reset_path}/{token}");
        let (cookie, form) = reissue_browser(&app, &link).await?;
        let csrf = reissue_field(&form, "_csrf")?;
        for (origin, token_csrf) in [
            ("https://other.example.test", csrf),
            (ORIGIN, ""),
            ("http://portal.example.test", csrf),
        ] {
            let response = app
                .clone()
                .oneshot(reset_post(&reset_path, &cookie, token_csrf, &token, origin))
                .await?;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert_eq!(account_state(&db.pool, id).await?, before);
        }
        if mode != "invalid-origin" {
            let response = app
                .oneshot(reset_post(&reset_path, &cookie, csrf, &token, ORIGIN))
                .await?;
            assert_eq!(response.status(), StatusCode::FOUND);
            let (hash, used, generation) = account_state(&db.pool, id).await?;
            assert!(oteryn_identity::password::verify(PASSWORD, &hash));
            assert!(used);
            assert_eq!(generation, before.2 + 1);
        }
        db.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn completed_reset_respects_login_availability() -> TestResult {
    let Ok(mode) = std::env::var("OTERYN_TEST_RESET_CONFIG") else {
        let test = concat!(
            "reset_http::tests::configured",
            "::completed_reset_respects_login_availability"
        );
        run_configuration(test, "login-off", false, true, true, ORIGIN)?;
        return run_configuration(test, "login-on", true, true, true, ORIGIN);
    };
    for (lang, success) in [
        ("en", "Your password has been reset."),
        ("pl", "Twoje hasło zostało zresetowane."),
    ] {
        let db = db::Database::open().await?.ok_or("PostgreSQL required")?;
        let id = resend_account(&db.pool).await?;
        if lang == "pl" {
            sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
                .bind(id).execute(&db.pool).await?;
        }
        let key = DeliveryKey::parse(TEST_KEY).ok_or("key")?;
        reset::request(&db.pool, RESET_PRIMARY, &key).await?;
        let token = queued_reset_tokens(&db.pool, &key)
            .await?
            .pop()
            .ok_or("reset link")?;
        prepare_password(&db.pool).await?;
        let (app, path) = (app(&db.pool), format!("/{lang}/reset-password"));
        let link = format!("{path}/{token}");
        let (cookie, form) = reissue_browser(&app, &link).await?;
        let csrf = reissue_field(&form, "_csrf")?;
        let response = app
            .clone()
            .oneshot(reset_post(&path, &cookie, csrf, &token, ORIGIN))
            .await?;
        assert!(
            response.headers()[header::SET_COOKIE]
                .to_str()?
                .contains("Max-Age=0")
        );
        if mode == "login-on" {
            assert_eq!(response.status(), StatusCode::FOUND);
            let login = format!("/{lang}/login");
            assert_eq!(response.headers()[header::LOCATION], login);
            assert_eq!(
                app.clone()
                    .oneshot(Request::get(login).body(Body::empty())?)
                    .await?
                    .status(),
                StatusCode::OK
            );
        } else {
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            assert_eq!(
                response.headers()[header::REFERRER_POLICY],
                "strict-origin-when-cross-origin"
            );
            assert!(!response.headers().contains_key(header::LOCATION));
            let rendered = html(response).await?;
            assert!(rendered.contains(&format!("<html lang=\"{lang}\">")));
            assert!(rendered.contains(&format!("<p role=\"status\">{success}</p>")));
            assert!(!rendered.contains("<form"));
            assert!(!rendered.contains(&token));
        }
        let state = account_state(&db.pool, id).await?;
        assert!(state.1);
        assert!(oteryn_identity::password::verify(PASSWORD, &state.0));
        // Replay from a new browser session after rebuilding the router.
        let app = self::app(&db.pool);
        let (cookie, form) = reissue_browser(&app, &link).await?;
        let response = app
            .oneshot(reset_post(
                &path,
                &cookie,
                reissue_field(&form, "_csrf")?,
                &token,
                ORIGIN,
            ))
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[header::LOCATION], link);
        assert_eq!(account_state(&db.pool, id).await?, state);
        db.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn recovery_forms_only_link_to_available_login() -> TestResult {
    let Ok(mode) = std::env::var("OTERYN_TEST_RESET_CONFIG") else {
        let test = concat!(
            "reset_http::tests::configured",
            "::recovery_forms_only_link_to_available_login"
        );
        run_configuration(test, "login-off", false, true, true, ORIGIN)?;
        run_configuration(test, "login-on", true, true, true, ORIGIN)?;
        return run_configuration(test, "reset-off", true, false, true, ORIGIN);
    };
    let db = db::Database::open().await?.ok_or("PostgreSQL required")?;
    let verifier = oteryn_identity::abuse::turnstile::Verifier::from_lookup(|key| {
        match key {
            "OTERYN_TURNSTILE_ENABLED" => Some("true"),
            "OTERYN_TURNSTILE_SITE_KEY" => Some("fixture-site-key"),
            "OTERYN_TURNSTILE_SECRET_KEY" => Some("fixture-siteverify-key"),
            _ => None,
        }
        .map(str::to_owned)
    })?
    .ok_or("Turnstile verifier")?;
    let app = app(&db.pool).layer(Extension(verifier));
    for lang in ["en", "pl"] {
        let login = format!("/{lang}/login");
        let login_response = app
            .clone()
            .oneshot(Request::get(&login).body(Body::empty())?)
            .await?;
        assert_eq!(
            login_response.status(),
            if mode == "login-off" {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::OK
            }
        );
        for page in ["forgot-password", "reset-password"] {
            let path = format!("/{lang}/{page}");
            let response = app
                .clone()
                .oneshot(Request::get(path).body(Body::empty())?)
                .await?;
            if mode == "reset-off" {
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
            } else {
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(
                    html(response).await?.contains(&format!("href=\"{login}\"")),
                    mode == "login-on"
                );
            }
        }
        if mode != "reset-off" {
            let path = format!("/{lang}/forgot-password");
            let (cookie, form) = reissue_browser(&app, &path).await?;
            let csrf = reissue_field(&form, "_csrf")?;
            // A missing challenge response is rejected locally, with no SMTP or siteverify call.
            let response = app
                .clone()
                .oneshot(post(
                    &path,
                    &cookie,
                    format!("_csrf={csrf}&email=resend%40example.test"),
                ))
                .await?;
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(
                html(response).await?.contains(&format!("href=\"{login}\"")),
                mode == "login-on"
            );
        }
    }
    db.close().await
}

#[tokio::test]
async fn reissue_results_only_link_to_available_login() -> TestResult {
    let Ok(mode) = std::env::var("OTERYN_TEST_RESET_CONFIG") else {
        let test = concat!(
            "reset_http::tests::configured",
            "::reissue_results_only_link_to_available_login"
        );
        run_configuration(test, "login-off", false, true, false, ORIGIN)?;
        return run_configuration(test, "login-on", true, true, true, ORIGIN);
    };
    for (lang, completed) in [
        ("en", "Your new recovery key is active."),
        ("pl", "Nowy klucz odzyskiwania jest aktywny."),
    ] {
        let db = db::Database::open().await?.ok_or("PostgreSQL required")?;
        let id = resend_account(&db.pool).await?;
        let backup = "backup@example.test";
        sqlx::query(
            "INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,$2,now())",
        )
        .bind(id)
        .bind(backup)
        .execute(&db.pool)
        .await?;
        let key = DeliveryKey::parse(TEST_KEY).ok_or("key")?;
        reset::request(&db.pool, backup, &key).await?;
        let token = queued_reset_tokens(&db.pool, &key)
            .await?
            .pop()
            .ok_or("reset link")?;
        let app = app(&db.pool);
        let path = format!("/{lang}/reset-password");
        let login_link = format!("href=\"/{lang}/login\"");
        let (cookie, form) = reissue_browser(&app, &format!("{path}/{token}")).await?;
        let csrf = reissue_field(&form, "_csrf")?;
        let issue = |email| {
            serde_urlencoded::to_string([("_csrf", csrf), ("email", email), ("token", &token)])
        };
        let start = format!("{path}/reissue/start");
        let response = app
            .clone()
            .oneshot(post(&start, &cookie, issue(RESET_PRIMARY)?))
            .await?;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            html(response).await?.contains(&login_link),
            mode == "login-on"
        );
        let response = app
            .clone()
            .oneshot(post(&start, &cookie, issue(backup)?))
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let issued = html(response).await?;
        assert_eq!(issued.contains(&login_link), mode == "login-on");
        let raw = issued
            .split_once("<code>")
            .and_then(|(_, rest)| rest.split_once("</code>"))
            .ok_or("recovery key")?
            .0;
        let confirmation = serde_urlencoded::to_string([
            ("_csrf", csrf),
            ("grant", reissue_field(&issued, "grant")?),
            ("recovery_key", raw),
        ])?;
        let response = app
            .oneshot(post(
                &format!("{path}/reissue/confirm"),
                &cookie,
                confirmation,
            ))
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let confirmed = html(response).await?;
        assert!(confirmed.contains(completed));
        assert_eq!(confirmed.contains(&login_link), mode == "login-on");
        let digest: String = sqlx::query_scalar("SELECT key_hash FROM account_recovery_keys WHERE account_id=$1 AND confirmed_at IS NOT NULL").bind(id).fetch_one(&db.pool).await?;
        assert!(oteryn_identity::password::verify(
            &oteryn_identity::recovery_key::normalize(raw),
            &digest
        ));
        db.close().await?;
    }
    Ok(())
}
