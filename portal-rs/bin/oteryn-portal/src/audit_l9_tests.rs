//! Production composition regressions. Child processes isolate startup-only env.
use axum::{
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode, header},
};
use sha2::{Digest, Sha256};
use std::{error::Error, sync::Arc, time::Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tower::ServiceExt;
type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

async fn smtp_session<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    stream: S,
    greet: bool,
    messages: Arc<std::sync::Mutex<Vec<String>>>,
) -> Result {
    let mut io = BufReader::new(stream);
    if greet {
        io.get_mut().write_all(b"220 localhost ESMTP\r\n").await?;
    }
    let mut data = false;
    let mut message = String::new();
    loop {
        let mut line = String::new();
        if io.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        if data {
            if line == ".\r\n" {
                messages
                    .lock()
                    .map_err(|_| "capture lock")?
                    .push(std::mem::take(&mut message));
                data = false;
                io.get_mut().write_all(b"250 accepted\r\n").await?;
            } else {
                message.push_str(&line);
            }
            continue;
        }
        let reply: &[u8] = if line.starts_with("EHLO") {
            b"250-localhost\r\n250 AUTH PLAIN\r\n"
        } else if line.starts_with("AUTH") {
            b"235 authenticated\r\n"
        } else if line.starts_with("DATA") {
            data = true;
            b"354 send data\r\n"
        } else if line.starts_with("QUIT") {
            io.get_mut().write_all(b"221 bye\r\n").await?;
            return Ok(());
        } else {
            b"250 OK\r\n"
        };
        io.get_mut().write_all(reply).await?;
    }
}
async fn fixture(name: &str, mode: &str) -> Result {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
    let temp = tempfile::tempdir()?;
    let ca = temp.path().join("smtp.pem");
    std::fs::write(&ca, cert.cert.pem())?;
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(vec![cert.cert.der().clone()], key.into())?;
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let messages = Arc::new(std::sync::Mutex::new(Vec::new()));
    let capture = messages.clone();
    let implicit = mode == "implicit";
    let server = tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            let messages = capture.clone();
            tokio::spawn(async move {
                let result: Result = async {
                    if implicit {
                        smtp_session(acceptor.accept(socket).await?, true, messages).await
                    } else {
                        let mut io = BufReader::new(socket);
                        io.get_mut().write_all(b"220 localhost ESMTP\r\n").await?;
                        let mut line = String::new();
                        io.read_line(&mut line).await?;
                        if !line.starts_with("EHLO") {
                            return Err("expected EHLO".into());
                        }
                        io.get_mut()
                            .write_all(b"250-localhost\r\n250 STARTTLS\r\n")
                            .await?;
                        line.clear();
                        io.read_line(&mut line).await?;
                        if line != "STARTTLS\r\n" {
                            return Err("expected STARTTLS".into());
                        }
                        io.get_mut().write_all(b"220 start TLS\r\n").await?;
                        smtp_session(acceptor.accept(io.into_inner()).await?, false, messages).await
                    }
                }
                .await;
                if let Err(error) = result {
                    eprintln!("SMTP fixture: {error}");
                }
            });
        }
    });
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command
        .args(["--exact", &format!("audit_l9_tests::{name}"), "--nocapture"])
        .env("L9_CHILD", "true")
        .env("OTERYN_ENV", "testing")
        .env(
            "OTERYN_TERMS_VERSION",
            oteryn_identity::consents::DEFAULT_LEGAL_VERSION,
        )
        .env(
            "OTERYN_PRIVACY_VERSION",
            oteryn_identity::consents::DEFAULT_LEGAL_VERSION,
        )
        .env("TRUSTED_PROXIES", "10.0.0.1")
        .env("OTERYN_SMTP_HOST", "localhost")
        .env("OTERYN_SMTP_PORT", port.to_string())
        .env("OTERYN_SMTP_TLS_MODE", mode)
        .env("OTERYN_SMTP_USERNAME", "fixture")
        .env("OTERYN_SMTP_PASSWORD", "fixture")
        .env("OTERYN_MAIL_FROM", "portal@example.test")
        .env("OTERYN_SMTP_FROM", "portal@example.test")
        .env("SSL_CERT_FILE", ca)
        .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.test")
        .env("OTERYN_ACCOUNT_CREDENTIALS", "true")
        .env("OTERYN_ACCOUNT_BADGES_ENABLED", "true")
        .env("OTERYN_ACCOUNT_SESSIONS", "false")
        .env("OTERYN_ACCOUNT_LOGIN", "false")
        .env("OTERYN_ACCOUNT_PASSKEYS", "false");
    if matches!(
        name,
        "production_registration_account_exists" | "production_legal_signup_refusals"
    ) {
        command
            .env("OTERYN_ENV", "production")
            .env_remove("OTERYN_TERMS_VERSION")
            .env_remove("OTERYN_PRIVACY_VERSION");
    }
    if name == "production_badge_selection_uses_current_evidence" {
        command
            .env("OTERYN_CHARACTER_PROFILES_ENABLED", "true")
            .env("OTERYN_LCFA_ENABLED", "true")
            .env(
                "OTERYN_LCFA_SOURCE_AUTHORITY",
                "oteryn:character-authority:primary",
            );
    }
    if name == "correction_flag_precedes_delivery_for_all_aliases" {
        command.env_remove("OTERYN_PENDING_SIGNUP_EMAIL_CORRECTION_ENABLED");
    }
    if name == "signup_offers_follow_live_prerequisites" {
        command
            .env("OTERYN_ENV", "production")
            .env("OTERYN_ACCOUNT_LOGIN", "true")
            .env("OTERYN_ACCOUNT_MFA", "true")
            .env("OTERYN_MFA_KEY", "07".repeat(32));
    }
    if name == "missing_mail_refuses_admission" {
        command.env("OTERYN_ACCOUNT_LOGIN", "true");
        command.env_remove("OTERYN_SMTP_HOST");
    }
    if name == "production_smtp_senders_both_tls_modes" {
        command
            .env("OTERYN_ACCOUNT_SESSIONS", "true")
            .env("OTERYN_ACCOUNT_PASSWORD_RESET", "true")
            .env("OTERYN_RESET_DELIVERY_KEY", "11".repeat(32));
    }
    if name == "production_suspended_report_notification" {
        command
            .env("OTERYN_ACCOUNT_SESSIONS", "true")
            .env("OTERYN_MFA_KEY", "07".repeat(32))
            .env("OTERYN_ADMIN_PANEL", "true")
            .env("OTERYN_ADMIN_HOST", "staff.test")
            .env("OTERYN_REPORTS_ENABLED", "true")
            .env("OTERYN_NOTIFY_UNSUBSCRIBE_KEY", "07".repeat(32))
            .env(
                "OTERYN_NOTIFY_UNSUBSCRIBE_URL",
                "https://portal.example.test/unsubscribe",
            );
    }
    let output = tokio::task::spawn_blocking(move || command.output()).await??;
    server.abort();
    eprintln!("{}", String::from_utf8_lossy(&output.stdout));
    eprintln!("{}", String::from_utf8_lossy(&output.stderr));
    assert!(
        output.status.success(),
        "production child failed: {name} ({mode})"
    );
    let emails = messages.lock().map_err(|_| "capture lock")?;
    let count = emails.len();
    if name == "production_registration_account_exists" {
        assert!(
            emails
                .iter()
                .any(|email| email.contains("existing@example.test")
                    && email.contains("Account already exists"))
        );
    }
    if name == "production_credentials_notification" {
        assert!(
            emails
                .iter()
                .any(|email| email.contains("password@example.test"))
        );
    }
    if name == "production_suspended_report_notification" {
        assert!(
            emails
                .iter()
                .any(|email| email.contains("reporter@example.test") && !email.contains("Private"))
        );
    }
    if name == "production_smtp_senders_both_tls_modes" {
        for fragment in ["/verify-email?token=", "/reset-password/", "123456"] {
            assert!(
                emails
                    .iter()
                    .any(|email| email.replace("=\r\n", "").contains(fragment)),
                "missing production message: {fragment}"
            );
        }
    }

    if name.contains("registration") || name.contains("credentials") || name.contains("suspended") {
        assert_eq!(count, 1);
    }
    if name == "production_smtp_senders_both_tls_modes" {
        assert_eq!(count, 4);
    }
    Ok(())
}
async fn empty_database() -> Result<crate::reset_http::tests::db::Database> {
    crate::reset_http::tests::db::Database::open()
        .await?
        .ok_or_else(|| "PORTAL_TEST_DATABASE_URL required; no skipped audit tests".into())
}
async fn database() -> Result<crate::reset_http::tests::db::Database> {
    let db = empty_database().await?;
    oteryn_db::test_support::seed_final_signup_editions(
        &db.pool,
        oteryn_identity::consents::DEFAULT_LEGAL_VERSION,
    )
    .await?;
    Ok(db)
}
fn app(pool: sqlx::PgPool) -> axum::Router {
    oteryn_web::register::configured(oteryn_web::router(
        oteryn_web::AppState { db: pool.clone() },
        "static",
    ))
    .merge(crate::credentials_http::configured_router(pool, false))
}
async fn account(pool: &sqlx::PgPool, email: &str) -> Result<uuid::Uuid> {
    Ok(sqlx::query_scalar("INSERT INTO accounts(email,password_hash,locale,status,email_verified_at,created_at) VALUES($1,$2,'en','active',now(),now()-interval '3 years') RETURNING id")
        .bind(email).bind(oteryn_identity::password::hash("old password")?).fetch_one(pool).await?)
}
async fn browser(pool: &sqlx::PgPool, id: Option<uuid::Uuid>) -> Result<(String, String)> {
    let raw = uuid::Uuid::now_v7().simple().to_string().repeat(2);
    let csrf = "b".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) VALUES($1,$2,$3,'audit',now()+interval '1 hour',now()+interval '1 day',(SELECT native_security_generation FROM accounts WHERE id=$2))")
        .bind(Sha256::digest(raw.as_bytes()).to_vec()).bind(id).bind(&csrf).execute(pool).await?;
    Ok((format!("{}={raw}", oteryn_web::session::COOKIE_NAME), csrf))
}
fn request(
    method: &str,
    path: &str,
    browser: &(String, String),
    peer: &str,
    source: &str,
    body: &str,
) -> Result<Request<Body>> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::COOKIE, &browser.0)
        .header("x-csrf-token", &browser.1)
        .header("x-forwarded-for", source)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body.to_owned()))?;
    request
        .extensions_mut()
        .insert(ConnectInfo(peer.parse::<std::net::SocketAddr>()?));
    Ok(request)
}
async fn registration_body(
    app: &axum::Router,
    pool: &sqlx::PgPool,
    browser: &(String, String),
    email: &str,
    source: &str,
) -> Result<String> {
    // Complete, empty fixture range for the exact test password's SHA-1 prefix.
    sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact) VALUES($1,ARRAY[]::text[],now()+interval '1 hour',true,pg_current_xact_id()) ON CONFLICT(prefix) DO NOTHING")
        .bind("AEB30").execute(pool).await?;
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/en/register/abuse/challenge",
            browser,
            "10.0.0.1:1234",
            source,
            "",
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let challenge: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
    let token = challenge["token"].as_str().ok_or("challenge token")?;
    let nonce = (0..10_000_000_u64)
        .map(|n| n.to_string())
        .find(|nonce| oteryn_identity::abuse::valid_solution(token, nonce))
        .ok_or("proof search exhausted")?;
    let consent = oteryn_identity::consents::ConsentConfig::default();
    Ok(serde_urlencoded::to_string([
        ("_csrf", browser.1.as_str()),
        ("work_token", token),
        ("work_nonce", &nonce),
        ("email", email),
        ("password", "valid password"),
        ("password_confirmation", "valid password"),
        ("terms", &consent.terms_version),
        ("privacy", &consent.privacy_version),
    ])?)
}
async fn drain(pool: &sqlx::PgPool) -> Result {
    let registry = crate::worker::configured(pool.clone()).await?;
    assert!(registry.batch(pool).await? > 0);
    let failed: i64 = sqlx::query_scalar("SELECT count(*) FROM outbox WHERE state <> 'done'")
        .fetch_one(pool)
        .await?;
    assert_eq!(failed, 0);
    Ok(())
}
#[tokio::test]
async fn production_proxy_budgets() -> Result {
    if std::env::var("L9_CHILD").is_err() {
        return fixture("production_proxy_budgets", "starttls").await;
    }
    let start = Instant::now();
    let db = database().await?;
    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
        .execute(&db.pool)
        .await?;
    let app = app(db.pool.clone());
    let browser = browser(&db.pool, None).await?;
    for i in 0..5 {
        for _ in 0..5 {
            let response = app
                .clone()
                .oneshot(request(
                    "POST",
                    "/en/register",
                    &browser,
                    "10.0.0.1:1234",
                    &format!("192.0.2.{}", i + 1),
                    "",
                )?)
                .await?;
            assert_ne!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        }
    }
    assert_eq!(
        app.clone()
            .oneshot(request(
                "POST",
                "/en/register",
                &browser,
                "10.0.0.1:1234",
                "192.0.2.1",
                ""
            )?)
            .await?
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    for i in 0..5 {
        assert_ne!(
            app.clone()
                .oneshot(request(
                    "POST",
                    "/pl/register",
                    &browser,
                    "198.51.100.9:1234",
                    &format!("203.0.113.{i}"),
                    ""
                )?)
                .await?
                .status(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }
    assert_eq!(
        app.clone()
            .oneshot(request(
                "POST",
                "/pl/register",
                &browser,
                "198.51.100.9:1234",
                "203.0.113.99",
                ""
            )?)
            .await?
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    let body = registration_body(
        &app,
        &db.pool,
        &browser,
        "new-client@example.test",
        "192.0.2.99",
    )
    .await?;
    assert_eq!(
        app.clone()
            .oneshot(request(
                "POST",
                "/en/register",
                &browser,
                "10.0.0.1:1234",
                "192.0.2.99",
                &body
            )?)
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    db.close().await?;
    eprintln!(
        "PG production_proxy_budgets {:.3}s",
        start.elapsed().as_secs_f64()
    );
    Ok(())
}
#[tokio::test]
async fn signup_delivery_controls_localized_links_and_forms() -> Result {
    let db = database().await?;
    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
        .execute(&db.pool)
        .await?;
    let consents = oteryn_identity::consents::ConsentConfig::published(
        oteryn_identity::consents::DEFAULT_LEGAL_VERSION.into(),
        oteryn_identity::consents::DEFAULT_LEGAL_VERSION.into(),
        false,
    );
    for (delivery, login) in [(false, true), (true, false), (true, true)] {
        let signup = delivery && login;
        let mut registry = oteryn_ui::Registry::default();
        registry.login = login;
        registry.registration = signup;
        let app = oteryn_web::register::configured(
            oteryn_web::router_with_portal_entry_points(
                oteryn_web::AppState {
                    db: db.pool.clone(),
                },
                "static",
            )
            .merge(oteryn_content::pages::router(db.pool.clone())),
        )
        .layer(axum::Extension(consents.clone()))
        .layer(axum::middleware::from_fn_with_state(
            oteryn_web::chrome::Shell {
                registry,
                sessions: oteryn_web::session::SessionLayer::new(db.pool.clone()),
            },
            oteryn_web::chrome::middleware,
        ));
        let app = crate::registration_delivery::admission(app, delivery, signup);
        for locale in ["en", "pl"] {
            let guide = app
                .clone()
                .oneshot(Request::get(format!("/{locale}/start")).body(Body::empty())?)
                .await?;
            assert_eq!(guide.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(guide.into_body(), 1_000_000).await?.to_vec())?;
            assert_eq!(
                html.contains(&format!("href=\"/{locale}/register\"")),
                signup
            );
        }
        for (prefix, language) in [
            ("", oteryn_web::Language::Pl),
            ("/pl", oteryn_web::Language::Pl),
            ("/en", oteryn_web::Language::En),
        ] {
            let locale = language.code();
            let path = format!("{prefix}/register");
            let action = format!("/{locale}/register");
            let page = app
                .clone()
                .oneshot(
                    Request::get(&path)
                        .header(header::ACCEPT, "text/html")
                        .header(header::ACCEPT_LANGUAGE, locale)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(
                page.status(),
                if signup {
                    StatusCode::OK
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                }
            );
            let html = String::from_utf8(to_bytes(page.into_body(), 1_000_000).await?.to_vec())?;
            assert_eq!(html.contains(&format!("action=\"{action}\"")), signup);
            assert_eq!(
                html.contains(&language.text("register-paused-title")),
                !signup,
                "{path}: {:?}",
                html.split_once("<title>")
                    .and_then(|(_, rest)| rest.split_once("</title>").map(|(title, _)| title)),
            );
            let post = app
                .clone()
                .oneshot(Request::post(&path).body(Body::empty())?)
                .await?;
            assert_eq!(
                post.status(),
                if signup {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                }
            );
            let email = format!(
                "signup-{}@example.test",
                if prefix.is_empty() { "default" } else { locale }
            );
            let browser = browser(&db.pool, None).await?;
            let body = if signup {
                registration_body(&app, &db.pool, &browser, &email, "192.0.2.2").await?
            } else {
                String::new()
            };
            let response = app
                .clone()
                .oneshot(request(
                    "POST",
                    &path,
                    &browser,
                    "10.0.0.1:1234",
                    "192.0.2.2",
                    &body,
                )?)
                .await?;
            assert_eq!(
                response.status(),
                if signup {
                    StatusCode::SEE_OTHER
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                }
            );
        }
        let accounts: i64 = sqlx::query_scalar("SELECT count(*) FROM accounts")
            .fetch_one(&db.pool)
            .await?;
        assert_eq!(accounts, if signup { 3 } else { 0 });
    }
    db.close().await
}

#[tokio::test]
async fn production_legal_signup_refusals() -> Result {
    if std::env::var("L9_CHILD").is_err() {
        return fixture("production_legal_signup_refusals", "starttls").await;
    }
    assert_eq!(std::env::var("OTERYN_ENV")?, "production");
    use oteryn_db::test_support::{APPROVED_SIGNUP_EDITION, seed_signup_editions};
    use oteryn_identity::consents::{ConsentConfig, DEFAULT_LEGAL_VERSION};

    let legacy = (APPROVED_SIGNUP_EDITION.0, APPROVED_SIGNUP_EDITION.1, false);
    let fictional = ("Tax ID (NIP) (000) 000-00-00", "NIP (000) 000-00-00", true);
    let fictional_image = (
        "Service terms.\n\n![Tax ID (NIP) 000-000-00-00](/missing-image.png)",
        "Warunki świadczenia usług.\n\n<img src='/missing-image.png' alt='NIP 000-000-00-00'>",
        true,
    );
    let invalid_nip = ("Tax ID (NIP) PL 123-456-78-03", "NIP 123-456-78-03", true);
    let blank = ("<!-- Draft terms -->", "<!-- Projekt regulaminu -->", true);
    let invisible = ("&#xfe0f;", "&#x034f;", true);
    let allow_placeholders = ConsentConfig::published(
        DEFAULT_LEGAL_VERSION.into(),
        DEFAULT_LEGAL_VERSION.into(),
        true,
    );
    for (reason, refused, has_visible_body) in [
        ("fictional operator", fictional, true),
        (
            "fictional operator in image alternative",
            fictional_image,
            true,
        ),
        ("invalid operator NIP", invalid_nip, true),
        (
            "unresolved operator field",
            (
                "Operator: {{operator}}",
                "Dane operatora: {{operator}}",
                true,
            ),
            true,
        ),
        ("unapproved legacy snapshot", legacy, true),
        ("empty sanitized body", blank, false),
        ("invisible sanitized body", invisible, false),
    ] {
        for slug in ["terms", "privacy"] {
            let (terms, privacy) = if slug == "terms" {
                (refused, APPROVED_SIGNUP_EDITION)
            } else {
                (APPROVED_SIGNUP_EDITION, refused)
            };
            let db = empty_database().await?;
            seed_signup_editions(&db.pool, DEFAULT_LEGAL_VERSION, terms, privacy).await?;
            sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
                .execute(&db.pool)
                .await?;
            let app = app(db.pool.clone());
            let browser = browser(&db.pool, None).await?;
            for locale in ["en", "pl"] {
                if has_visible_body {
                    // Both live rows match their immutable snapshots. Only the
                    // production approval gate can reject these editions.
                    allow_placeholders
                        .check_publication(&db.pool, locale)
                        .await?;
                }
                let path = format!("/{locale}/register");
                let peer = "10.0.0.1:1234";
                let source = "192.0.2.1";
                let page = app
                    .clone()
                    .oneshot(request("GET", &path, &browser, peer, source, "")?)
                    .await?;
                assert_eq!(
                    page.status(),
                    StatusCode::SERVICE_UNAVAILABLE,
                    "{locale} {slug} {reason}"
                );
                let body =
                    registration_body(&app, &db.pool, &browser, "new@example.test", source).await?;
                let response = app
                    .clone()
                    .oneshot(request("POST", &path, &browser, peer, source, &body)?)
                    .await?;
                assert_eq!(
                    response.status(),
                    StatusCode::SERVICE_UNAVAILABLE,
                    "{locale} {slug} {reason}"
                );
                let counts: (i64, i64, i64) = sqlx::query_as(
                    "SELECT (SELECT count(*) FROM accounts),
                            (SELECT count(*) FROM account_consents),
                            (SELECT count(*) FROM outbox)",
                )
                .fetch_one(&db.pool)
                .await?;
                assert_eq!(counts, (0, 0, 0), "{locale} {slug} {reason}");
            }
            db.close().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn production_registration_account_exists() -> Result {
    if std::env::var("L9_CHILD").is_err() {
        return fixture("production_registration_account_exists", "starttls").await;
    }
    assert_eq!(std::env::var("OTERYN_ENV")?, "production");
    let start = Instant::now();
    let db = database().await?;
    account(&db.pool, "existing@example.test").await?;
    let browser = browser(&db.pool, None).await?;
    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
        .execute(&db.pool)
        .await?;
    let app = app(db.pool.clone());
    let body = registration_body(
        &app,
        &db.pool,
        &browser,
        "existing@example.test",
        "192.0.2.1",
    )
    .await?;
    let response = app
        .oneshot(request(
            "POST",
            "/en/register",
            &browser,
            "10.0.0.1:1234",
            "192.0.2.1",
            &body,
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        "/en/register/check-inbox"
    );
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM outbox WHERE kind='email.account_exists'")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(count, 1);
    drain(&db.pool).await?;
    db.close().await?;
    eprintln!(
        "PG production_registration_account_exists {:.3}s",
        start.elapsed().as_secs_f64()
    );
    Ok(())
}
#[tokio::test]
async fn production_credentials_notification() -> Result {
    if std::env::var("L9_CHILD").is_err() {
        return fixture("production_credentials_notification", "starttls").await;
    }
    let start = Instant::now();
    let db = database().await?;
    let id = account(&db.pool, "password@example.test").await?;
    let browser = browser(&db.pool, Some(id)).await?;
    // Complete, empty breach-cache range for "next password" (SHA-1 prefix E6AC2).
    sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact) VALUES('E6AC2',ARRAY[]::text[],now()+interval '1 hour',true,pg_current_xact_id()) ON CONFLICT(prefix) DO NOTHING").execute(&db.pool).await?;
    let response=app(db.pool.clone()).oneshot(request("POST","/en/password/change",&browser,"10.0.0.1:1234","192.0.2.1","current_password=old+password&password=next+password&password_confirmation=next+password")?).await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM email_outbox WHERE category='security'")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(count, 1);
    drain(&db.pool).await?;
    db.close().await?;
    eprintln!(
        "PG production_credentials_notification {:.3}s",
        start.elapsed().as_secs_f64()
    );
    Ok(())
}
#[tokio::test]
async fn production_badge_redirects() -> Result {
    if std::env::var("L9_CHILD").is_err() {
        return fixture("production_badge_redirects", "starttls").await;
    }
    let start = Instant::now();
    let db = database().await?;
    let id = account(&db.pool, "badges@example.test").await?;
    let browser = browser(&db.pool, Some(id)).await?;
    let app = app(db.pool.clone());
    for lang in ["en", "pl"] {
        let mut submission = request(
            "POST",
            "/account/badges",
            &browser,
            "10.0.0.1:1234",
            "192.0.2.1",
            "badge=account-age",
        )?;
        submission
            .headers_mut()
            .insert(header::ACCEPT_LANGUAGE, lang.parse()?);
        let response = app.clone().oneshot(submission).await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let target = response.headers()[header::LOCATION].to_str()?.to_owned();
        assert_eq!(target, format!("/{lang}/account/badges"));
        let response = app
            .clone()
            .oneshot(request(
                "GET",
                &target,
                &browser,
                "10.0.0.1:1234",
                "192.0.2.1",
                "",
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 1024 * 1024).await?.to_vec())?;
        assert!(html.contains("account-age"));
    }
    db.close().await?;
    eprintln!(
        "PG production_badge_redirects {:.3}s",
        start.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn production_badge_selection_uses_current_evidence() -> Result {
    if std::env::var("L9_CHILD").is_err() {
        return fixture(
            "production_badge_selection_uses_current_evidence",
            "starttls",
        )
        .await;
    }
    let db = database().await?;
    let owner = account(&db.pool, "badge-owner@example.test").await?;
    let character = uuid::Uuid::now_v7();
    let world = uuid::Uuid::now_v7();
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority=$1,complete_through=floor(extract(epoch FROM clock_timestamp()))::bigint,observed_at=floor(extract(epoch FROM clock_timestamp()))::bigint WHERE id=1")
        .bind("oteryn:character-authority:primary").execute(&db.pool).await?;
    sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,$2,'1','3',floor(extract(epoch FROM clock_timestamp()))::bigint,decode(repeat('00',32),'hex'))")
        .bind(owner).bind("oteryn:character-authority:primary").execute(&db.pool).await?;
    sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Badge Hero','AVAILABLE')")
        .bind(owner).bind(character).bind(world).execute(&db.pool).await?;
    sqlx::query(
        "INSERT INTO character_profiles(account_id,character_id,hidden) VALUES($1,$2,false)",
    )
    .bind(owner)
    .bind(character)
    .execute(&db.pool)
    .await?;
    sqlx::query("INSERT INTO premium_authority(account_id,authority_revision) VALUES($1,3)")
        .bind(owner)
        .execute(&db.pool)
        .await?;
    // A ten-day grant shortened to three days, plus a still-future grant.
    sqlx::query("INSERT INTO premium_ledger(request_id,account_id,actor_id,event_type,duration_days,reason_sha256,entitlement_id,lifecycle_revision,delta_seconds,effective_from,effective_until)
        SELECT uuidv7(),$1,$1,event_type,days,decode(repeat('00',32),'hex'),entitlement,revision,delta,base+starts,base+ends
        FROM (SELECT date_trunc('second',now()) AS base,uuidv7() AS first,uuidv7() AS future) seed
        CROSS JOIN LATERAL (VALUES
            ('GRANT',10,first,1,864000,interval '-5 days',interval '5 days'),
            ('REVOKE',NULL,first,2,-604800,interval '-5 days',interval '-2 days'),
            ('GRANT',10,future,3,864000,interval '5 days',interval '15 days')
        ) events(event_type,days,entitlement,revision,delta,starts,ends)")
        .bind(owner).execute(&db.pool).await?;

    let creation: uuid::Uuid = sqlx::query_scalar("INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,binding_json,intent_json)
        VALUES(uuidv7(),uuidv7(),'badge-create','CreateCharacter',$1,'{}','{}') RETURNING id")
        .bind(owner).fetch_one(&db.pool).await?;
    sqlx::query("UPDATE character_commands SET state='TERMINAL',receipt_json=$2 WHERE id=$1")
        .bind(creation)
        .bind(
            serde_json::json!({
                "contract_version":1,"operation":"PublishCharacterCommandReceiptV1",
                "source_authority":"oteryn:character-authority:primary",
                "command":"CreateCharacter","operation_id":creation,
                "outcome":"COMMITTED","result_code":"CHAR_CMD_OK","character_id":character,
                "account_id":owner,"world_id":world,"name":"Badge Hero","character_revision":"1",
                "projection_epoch":"1","projection_revision":"1",
                "recovery_generation":"1","decided_at":"1790000000"
            })
            .to_string(),
        )
        .execute(&db.pool)
        .await?;

    let browser = browser(&db.pool, Some(owner)).await?;
    let app = app(db.pool.clone());
    let path = "/en/account/badges";
    let response = app
        .clone()
        .oneshot(request(
            "GET",
            path,
            &browser,
            "10.0.0.1:1234",
            "192.0.2.1",
            "",
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 1024 * 1024).await?.to_vec())?;
    assert!(html.contains("Badge Hero"));

    let service = oteryn_characters::badges::http::configured(db.pool.clone());
    let facts = service.owner(owner).await?.facts;
    assert_eq!(
        facts.badges,
        vec![("account-age".into(), 3), ("loyalty".into(), 3)]
    );
    assert!(
        facts
            .characters
            .iter()
            .all(|character| character.earned.is_none())
    );

    let submission = format!("badge=loyalty&profile={character}&ranking={character}");
    let response = app
        .oneshot(request(
            "POST",
            path,
            &browser,
            "10.0.0.1:1234",
            "192.0.2.1",
            &submission,
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let stored = service.owner(owner).await?.selection;
    assert_eq!(stored.profile, Some(character));
    assert_eq!(stored.loyalty, Some(character));
    assert_eq!(stored.badges, ["loyalty"]);
    assert_eq!(
        service.public(owner, character).await?.badges,
        vec![("loyalty".into(), 3)]
    );
    assert_eq!(service.loyalty_character(owner).await?, Some(character));

    let (revision, last_issued): (i64, bool) = sqlx::query_as("SELECT authority_revision,last_issued_at IS NOT NULL FROM premium_authority WHERE account_id=$1")
        .bind(owner).fetch_one(&db.pool).await?;
    assert_eq!((revision, last_issued), (3, false));
    let materialized: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM loyalty_state WHERE account_id=$1)")
            .bind(owner)
            .fetch_one(&db.pool)
            .await?;
    assert!(!materialized);

    // A normal roster refresh keeps the selection; either privacy hide suppresses it.
    sqlx::query(
        "UPDATE account_character_snapshots SET projection_revision='4' WHERE account_id=$1",
    )
    .bind(owner)
    .execute(&db.pool)
    .await?;
    assert_eq!(service.loyalty_character(owner).await?, Some(character));
    sqlx::query(
        "UPDATE character_profiles SET hidden=true WHERE account_id=$1 AND character_id=$2",
    )
    .bind(owner)
    .bind(character)
    .execute(&db.pool)
    .await?;
    assert!(service.public(owner, character).await?.badges.is_empty());
    assert_eq!(service.loyalty_character(owner).await?, None);
    sqlx::query(
        "UPDATE character_profiles SET hidden=false WHERE account_id=$1 AND character_id=$2",
    )
    .bind(owner)
    .bind(character)
    .execute(&db.pool)
    .await?;
    sqlx::query("UPDATE accounts SET character_profiles_hidden=true WHERE id=$1")
        .bind(owner)
        .execute(&db.pool)
        .await?;
    assert_eq!(service.loyalty_character(owner).await?, None);
    sqlx::query("UPDATE accounts SET character_profiles_hidden=false WHERE id=$1")
        .bind(owner)
        .execute(&db.pool)
        .await?;
    let successor = account(&db.pool, "badge-successor@example.test").await?;
    let transfer: uuid::Uuid = sqlx::query_scalar("INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,target_account_id,binding_json,intent_json)
        VALUES(uuidv7(),uuidv7(),'badge-transfer','TransferCharacterOwnership',$1,$2,$3,'{}') RETURNING id")
        .bind(owner).bind(successor)
        .bind(serde_json::json!({"character_id":character}).to_string())
        .fetch_one(&db.pool).await?;
    assert_eq!(service.loyalty_character(owner).await?, None);
    sqlx::query("UPDATE character_commands SET state='TERMINAL',receipt_json=$2 WHERE id=$1")
        .bind(transfer)
        .bind(
            serde_json::json!({
                "contract_version":1,"operation":"PublishCharacterCommandReceiptV1",
                "source_authority":"oteryn:character-authority:primary",
                "command":"TransferCharacterOwnership","operation_id":transfer,
                "outcome":"COMMITTED","result_code":"CHAR_CMD_OK","character_id":character,
                "from_account_id":owner,"to_account_id":successor,"character_revision":"2",
                "projection_epoch":"1","from_projection_revision":"5","to_projection_revision":"1",
                "recovery_generation":"1","decided_at":"1790000000"
            })
            .to_string(),
        )
        .execute(&db.pool)
        .await?;
    assert_eq!(service.loyalty_character(owner).await?, None);
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn production_badge_refusals_preserve_selection() -> Result {
    if std::env::var("L9_CHILD").is_err() {
        return fixture("production_badge_refusals_preserve_selection", "starttls").await;
    }
    let db = database().await?;
    let owner = account(&db.pool, "badge-refusals@example.test").await?;
    let browser = browser(&db.pool, Some(owner)).await?;
    let app = app(db.pool.clone());
    let path = "/en/account/badges";
    let post = |body: &str| request("POST", path, &browser, "10.0.0.1:1234", "192.0.2.1", body);
    let response = app.clone().oneshot(post("badge=account-age")?).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);

    let row = || {
        sqlx::query_scalar::<_, serde_json::Value>(
            "SELECT to_jsonb(s) FROM account_badge_selections s WHERE account_id=$1",
        )
        .bind(owner)
        .fetch_one(&db.pool)
    };
    let saved = row().await?;
    let mut missing_csrf = post("")?;
    missing_csrf.headers_mut().remove("x-csrf-token");
    let mut foreign_origin = post("")?;
    foreign_origin
        .headers_mut()
        .insert(header::ORIGIN, "https://foreign.example.test".parse()?);
    let ineligible = post(&format!("profile={}", uuid::Uuid::now_v7()))?;
    for (case, submission) in [
        ("missing CSRF", missing_csrf),
        ("foreign Origin", foreign_origin),
        ("ineligible character", ineligible),
    ] {
        let response = app.clone().oneshot(submission).await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{case}");
        assert_eq!(row().await?, saved, "{case}");
    }
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn production_suspended_report_notification() -> Result {
    if std::env::var("L9_CHILD").is_err() {
        return fixture("production_suspended_report_notification", "starttls").await;
    }
    let start = Instant::now();
    let db = database().await?;
    let owner = account(&db.pool, "reporter@example.test").await?;
    let staff = account(&db.pool, "staff@example.test").await?;
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(owner)
        .execute(&db.pool)
        .await?;
    sqlx::query("INSERT INTO account_notification_prefs(account_id,category,email_enabled,portal_enabled) VALUES($1,'support',true,true)").bind(owner).execute(&db.pool).await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key IN ('support','moderator')").bind(staff).execute(&db.pool).await?;
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
        .bind(staff)
        .fetch_one(&db.pool)
        .await?;
    let grant = oteryn_identity::mfa::random_token()?;
    let generation:uuid::Uuid=sqlx::query_scalar("INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,decode('01','hex'),true) RETURNING generation").bind(staff).fetch_one(&db.pool).await?;
    sqlx::query("INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at) VALUES($1,$2,$3,$4,'grant',now()+interval '1 hour')").bind(oteryn_identity::mfa::digest(&grant)).bind(staff).bind(generation).bind(oteryn_identity::mfa::digest(&hash)).execute(&db.pool).await?;
    let browser = browser(&db.pool, Some(staff)).await?;
    let raw = browser.0.split('=').nth(1).ok_or("cookie")?;
    sqlx::query("UPDATE web_sessions SET data=$2 WHERE id_hash=$1")
        .bind(Sha256::digest(raw.as_bytes()).to_vec())
        .bind(serde_json::json!({"mfa_grant":grant}))
        .execute(&db.pool)
        .await?;
    let report:uuid::Uuid=sqlx::query_scalar("INSERT INTO player_reports(reporter_account_id,request_key,report_type,category,target_reference) VALUES($1,$2,'player','conduct','Reported player') RETURNING id").bind(owner).bind(uuid::Uuid::now_v7()).fetch_one(&db.pool).await?;
    let app = oteryn_support::tickets::configured_staff_router(db.pool.clone())?;
    let mut request = request(
        "POST",
        &format!("/admin/moderation/reports/{report}"),
        &browser,
        "10.0.0.1:1234",
        "192.0.2.1",
        "lock_version=1&action=moderate&status=rejected&public_outcome=Reviewed&moderator_notes=Private",
    )?;
    request
        .headers_mut()
        .insert(header::HOST, "staff.test".parse()?);
    let response = app.oneshot(request).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let count:i64=sqlx::query_scalar("SELECT count(*) FROM email_outbox WHERE category='support' AND text_body NOT LIKE '%Private%'").fetch_one(&db.pool).await?;
    assert_eq!(count, 1);
    drain(&db.pool).await?;
    use oteryn_notify::{AccountState, Category};
    let resolver = oteryn_identity::sessions::NotificationAccounts(db.pool.clone());
    assert!(
        resolver
            .recipient(owner, Category::Security)
            .await
            .map_err(|e| e.to_string())?
            .is_none()
    );
    assert!(
        resolver
            .recipient(owner, Category::Support)
            .await
            .map_err(|e| e.to_string())?
            .is_some()
    );
    sqlx::query("UPDATE accounts SET status='closed' WHERE id=$1")
        .bind(owner)
        .execute(&db.pool)
        .await?;
    assert!(
        resolver
            .recipient(owner, Category::Support)
            .await
            .map_err(|e| e.to_string())?
            .is_none()
    );
    db.close().await?;
    eprintln!(
        "PG production_suspended_report_notification {:.3}s",
        start.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn production_smtp_senders_both_tls_modes() -> Result {
    if std::env::var("L9_CHILD").is_err() {
        fixture("production_smtp_senders_both_tls_modes", "starttls").await?;
        return fixture("production_smtp_senders_both_tls_modes", "implicit").await;
    }
    let start = Instant::now();
    let db = database().await?;
    let active = account(&db.pool, "smtp@example.test").await?;
    let pending:uuid::Uuid=sqlx::query_scalar("INSERT INTO accounts(email,password_hash,locale,status) VALUES('verify@example.test','unused','en','pending_verification') RETURNING id").fetch_one(&db.pool).await?;
    let mut tx = db.pool.begin().await?;
    oteryn_identity::verify::issue(&mut tx, pending, "en").await?;
    let notifications = oteryn_identity::sessions::security_notifications(db.pool.clone())
        .map_err(|e| e.to_string())?;
    notifications
        .enqueue(
            &mut tx,
            active,
            &oteryn_notify::EmailTemplate::PasswordChanged,
        )
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await?;
    let key = oteryn_identity::reset::DeliveryKey::parse(&"11".repeat(32)).ok_or("reset key")?;
    oteryn_identity::reset::request(&db.pool, "smtp@example.test", &key).await?;
    drain(&db.pool).await?;
    crate::mfa_http::send_email(
        "localhost",
        "portal@example.test",
        "smtp@example.test",
        "MFA code".into(),
        "123456".into(),
    )
    .await
    .map_err(|_| "MFA send failed")?;
    db.close().await?;
    eprintln!(
        "PG production_smtp_senders_both_tls_modes {} {:.3}s",
        std::env::var("OTERYN_SMTP_TLS_MODE")?,
        start.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn missing_mail_refuses_admission() -> Result {
    if std::env::var("L9_CHILD").is_err() {
        fixture("missing_mail_refuses_admission", "starttls").await?;
        // Restart with complete delivery configuration and dispatch through real TLS SMTP.
        return fixture("production_registration_account_exists", "starttls").await;
    }
    let start = Instant::now();
    let db = database().await?;
    let browser = browser(&db.pool, None).await?;
    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
        .execute(&db.pool)
        .await?;
    let delivery = crate::registration_delivery::ready(db.pool.clone());
    let signup = oteryn_identity::login::enabled() && delivery;
    let app = crate::registration_delivery::admission(app(db.pool.clone()), delivery, signup);
    let body = registration_body(
        &app,
        &db.pool,
        &browser,
        "delivery-unavailable@example.test",
        "192.0.2.90",
    )
    .await?;
    assert_eq!(
        app.oneshot(request(
            "POST",
            "/en/register",
            &browser,
            "10.0.0.1:1234",
            "192.0.2.90",
            &body
        )?)
        .await?
        .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let accounts: i64 = sqlx::query_scalar("SELECT count(*) FROM accounts")
        .fetch_one(&db.pool)
        .await?;
    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM outbox")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!((accounts, jobs), (0, 0));
    assert!(crate::worker::configured(db.pool.clone()).await.is_err());
    db.close().await?;
    eprintln!(
        "PG missing_mail_refuses_admission {:.3}s",
        start.elapsed().as_secs_f64()
    );
    Ok(())
}
#[tokio::test]
async fn browser_account_source_budgets_separate_proxy_clients() -> Result {
    if std::env::var("L9_CHILD").is_err() {
        return fixture(
            "browser_account_source_budgets_separate_proxy_clients",
            "starttls",
        )
        .await;
    }
    let start = Instant::now();
    let db = database().await?;
    let id = account(&db.pool, "budget@example.test").await?;
    let browser = browser(&db.pool, Some(id)).await?;
    let app = app(db.pool.clone());
    for _ in 0..5 {
        let response = app.clone().oneshot(request("POST", "/en/password/change", &browser, "10.0.0.1:1234", "192.0.2.1", "current_password=incorrect&password=next+password&password_confirmation=next+password")?).await?;
        assert_ne!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    }
    for (source, expected) in [("192.0.2.1", true), ("192.0.2.2", false)] {
        let response = app.clone().oneshot(request("POST", "/en/password/change", &browser, "10.0.0.1:1234", source, "current_password=incorrect&password=next+password&password_confirmation=next+password")?).await?;
        assert_eq!(
            response.status() == StatusCode::TOO_MANY_REQUESTS,
            expected,
            "{source}"
        );
    }
    // Untrusted sockets cannot split their budget by changing forwarding headers.
    for n in 0..5 {
        let response = app.clone().oneshot(request("POST", "/en/password/change", &browser, "198.51.100.7:1234", &format!("203.0.113.{n}"), "current_password=incorrect&password=next+password&password_confirmation=next+password")?).await?;
        assert_ne!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    }
    assert_eq!(
        app.oneshot(request(
            "POST",
            "/en/password/change",
            &browser,
            "198.51.100.7:1234",
            "203.0.113.99",
            "current_password=incorrect&password=next+password&password_confirmation=next+password"
        )?)
        .await?
        .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    db.close().await?;
    eprintln!(
        "PG browser_account_source_budgets_separate_proxy_clients {:.3}s",
        start.elapsed().as_secs_f64()
    );
    Ok(())
}

#[tokio::test]
async fn verification_delivery_outage_hides_actions_and_preserves_issued_links() -> Result {
    let db = database().await?;
    let mut tx = db.pool.begin().await?;
    let mut accounts = Vec::new();
    for lang in ["en", "pl"] {
        let id: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,locale,status,created_at)
             VALUES($1,'unused',$2,'pending_verification',now()-interval '1 day') RETURNING id",
        )
        .bind(format!("pending-{lang}@example.test"))
        .bind(lang)
        .fetch_one(&mut *tx)
        .await?;
        oteryn_identity::verify::issue(&mut tx, id, lang).await?;
        accounts.push((lang, id));
    }
    tx.commit().await?;

    let flags = axum::Extension(oteryn_identity::consents::FeatureFlags::from([
        "pending-signup-email-correction".into(),
    ]));
    let online = crate::registration_delivery::admission(app(db.pool.clone()), true, true)
        .layer(flags.clone());
    let offline =
        crate::registration_delivery::admission(app(db.pool.clone()), false, false).layer(flags);
    let anon = browser(&db.pool, None).await?;
    for (lang, id) in accounts {
        let signed_in = browser(&db.pool, Some(id)).await?;
        let source = if lang == "en" {
            "192.0.2.30:443"
        } else {
            "192.0.2.31:443"
        };
        let notice = if lang == "en" {
            "Verification e-mail delivery is temporarily unavailable"
        } else {
            "Wysyłanie wiadomości weryfikacyjnych jest tymczasowo niedostępne"
        };
        let token: String = sqlx::query_scalar(
            "SELECT payload->>'token' FROM outbox WHERE kind='email.verify' AND payload->>'account_id'=$1",
        )
        .bind(id.to_string())
        .fetch_one(&db.pool)
        .await?;
        let expired = "a".repeat(63) + if lang == "en" { "1" } else { "2" };
        sqlx::query(
            "INSERT INTO account_email_tokens(account_id,token_hash,purpose,expires_at)
             VALUES($1,$2,'verify_email',now()-interval '1 hour')",
        )
        .bind(id)
        .bind(oteryn_identity::verify::token_hash(&expired))
        .execute(&db.pool)
        .await?;
        for (session, authenticated) in [(&anon, false), (&signed_in, true)] {
            for (path, status) in [
                (format!("/{lang}/register/check-inbox"), StatusCode::OK),
                (
                    format!("/{lang}/verify-email?token={expired}"),
                    StatusCode::UNPROCESSABLE_ENTITY,
                ),
            ] {
                for (router, delivery) in [(&offline, false), (&online, true)] {
                    let response = router
                        .clone()
                        .oneshot(request("GET", &path, session, source, "192.0.2.99", "")?)
                        .await?;
                    assert_eq!(response.status(), status, "{path}");
                    let html =
                        String::from_utf8(to_bytes(response.into_body(), 65_536).await?.to_vec())?;
                    assert_eq!(html.contains(notice), !delivery, "{path}");
                    assert_eq!(html.contains("/verify-email/resend"), delivery, "{path}");
                    assert_eq!(
                        html.contains("/verify-email/correct"),
                        delivery && !authenticated,
                        "{path}"
                    );
                }
            }
            for (method, action) in [
                ("GET", "resend"),
                ("POST", "resend"),
                ("GET", "correct"),
                ("POST", "correct"),
            ] {
                let path = format!("/{lang}/verify-email/{action}");
                let response = offline
                    .clone()
                    .oneshot(request(method, &path, session, source, "192.0.2.99", "")?)
                    .await?;
                assert_eq!(
                    response.status(),
                    StatusCode::SERVICE_UNAVAILABLE,
                    "{method} {path}"
                );
                assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
                let html =
                    String::from_utf8(to_bytes(response.into_body(), 65_536).await?.to_vec())?;
                assert!(html.contains(notice));
                assert!(!html.contains("<form"));
            }
        }
        let path = format!("/{lang}/verify-email?token={token}");
        let form = offline
            .clone()
            .oneshot(request("GET", &path, &anon, source, "192.0.2.99", "")?)
            .await?;
        assert_eq!(form.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(form.into_body(), 65_536).await?.to_vec())?;
        assert!(html.contains(&format!("action=\"/{lang}/verify-email?token=")));
        let bad_session = (anon.0.clone(), "invalid".to_owned());
        let bad = offline
            .clone()
            .oneshot(request(
                "POST",
                &path,
                &bad_session,
                source,
                "192.0.2.99",
                "",
            )?)
            .await?;
        assert_eq!(bad.status(), StatusCode::FORBIDDEN);
        assert!(oteryn_identity::verify::available(&db.pool, &token).await?);
        // Use a fresh client after each confirmation, which rotates the anonymous session.
        let verifier = browser(&db.pool, None).await?;
        let success = offline
            .clone()
            .oneshot(request("POST", &path, &verifier, source, "192.0.2.99", "")?)
            .await?;
        assert_eq!(success.status(), StatusCode::OK);
        let replay = browser(&db.pool, None).await?;
        let rejected = offline
            .clone()
            .oneshot(request("POST", &path, &replay, source, "192.0.2.99", "")?)
            .await?;
        assert_eq!(rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(sqlx::query_scalar::<_, bool>(
            "SELECT a.status='active' AND a.email_verified_at IS NOT NULL AND t.used_at IS NOT NULL
             FROM accounts a JOIN account_email_tokens t ON t.account_id=a.id
             WHERE a.id=$1 AND t.token_hash=$2",
        )
        .bind(id)
        .bind(oteryn_identity::verify::token_hash(&token))
        .fetch_one(&db.pool)
        .await?);
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM outbox WHERE kind='email.verify'")
            .fetch_one(&db.pool)
            .await?,
        2
    );
    // The same browser can retry when delivery returns. A duplicate submit is
    // still subject to the resend cooldown across route aliases.
    let address = "retry-after-mail@example.test";
    let pending: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale,status)
         VALUES($1,'unused','en','pending_verification') RETURNING id",
    )
    .bind(address)
    .fetch_one(&db.pool)
    .await?;
    let resend = format!("email={address}");
    for locale in ["en", "pl"] {
        let path = format!("/{locale}/verify-email/resend");
        let response = online
            .clone()
            .oneshot(request(
                "POST",
                &path,
                &anon,
                "192.0.2.32:443",
                "192.0.2.32",
                &resend,
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("/{locale}/register/check-inbox")
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM outbox WHERE kind='email.verify' AND payload->>'account_id'=$1",
        )
        .bind(pending.to_string())
        .fetch_one(&db.pool)
        .await?,
        1
    );
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn correction_flag_precedes_delivery_for_all_aliases() -> Result {
    if std::env::var("L9_CHILD").is_err() {
        return fixture(
            "correction_flag_precedes_delivery_for_all_aliases",
            "starttls",
        )
        .await;
    }
    let db = database().await?;
    for delivery in [false, true] {
        for enabled in [false, true] {
            let flags: oteryn_identity::consents::FeatureFlags = if enabled {
                ["pending-signup-email-correction".into()].into()
            } else {
                Default::default()
            };
            let app =
                crate::registration_delivery::admission(app(db.pool.clone()), delivery, delivery)
                    .layer(axum::Extension(flags));
            for path in [
                "/verify-email/correct",
                "/pl/verify-email/correct",
                "/en/verify-email/correct",
            ] {
                for (method, expected) in [
                    ("GET", StatusCode::OK),
                    ("HEAD", StatusCode::OK),
                    ("POST", StatusCode::FORBIDDEN),
                ] {
                    let response = app
                        .clone()
                        .oneshot(
                            Request::builder()
                                .method(method)
                                .uri(path)
                                .body(Body::empty())?,
                        )
                        .await?;
                    let status = match (enabled, delivery) {
                        (false, _) => StatusCode::NOT_FOUND,
                        (true, false) => StatusCode::SERVICE_UNAVAILABLE,
                        (true, true) => expected,
                    };
                    assert_eq!(
                        response.status(),
                        status,
                        "{method} {path}, enabled={enabled}, delivery={delivery}"
                    );
                    if method == "HEAD" {
                        assert!(to_bytes(response.into_body(), 65_536).await?.is_empty());
                    }
                }
            }
        }
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM account_email_tokens")
            .fetch_one(&db.pool)
            .await?,
        0
    );
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn signup_offers_follow_live_prerequisites() -> Result {
    if std::env::var("L9_CHILD").is_err() {
        return fixture("signup_offers_follow_live_prerequisites", "starttls").await;
    }
    use oteryn_characters::create_web::Settings;
    let db = database().await?;
    let pool = &db.pool;
    let pool_state = oteryn_web::AppState { db: pool.clone() };
    let app = oteryn_web::router_with_portal_entry_points(pool_state, "static")
        .merge(crate::login_http::configured_router(pool.clone()))
        .merge(oteryn_content::pages::configured_router(pool.clone())?)
        .merge(oteryn_admin::web::configured_router(pool.clone())?);
    let app = crate::mfa_http::configured(app, pool.clone())?;
    let mut registry = oteryn_ui::Registry::default();
    registry.login = true;
    registry.registration = true;
    let app = app.layer(axum::middleware::from_fn_with_state(
        oteryn_web::chrome::Shell {
            registry,
            sessions: oteryn_web::session::SessionLayer::new(pool.clone()),
        },
        crate::staff_host::shell,
    ));
    assert!(crate::registration_delivery::ready(pool.clone()));
    assert!(oteryn_identity::login::enabled());
    let proxies = oteryn_web::ratelimit::TrustedProxies::parse("10.0.0.1")?;
    let compose = |settings: Settings| {
        let app = oteryn_web::register::with_signup_offers(app.clone(), pool.clone())
            .layer(axum::Extension(settings));
        let app = oteryn_web::register::configured(app);
        let app = crate::registration_delivery::admission(app, true, true);
        crate::with_proxy_policy(app, pool.clone(), proxies.clone())
    };
    let app = compose(Settings::default());
    let session = browser(pool, None).await?;
    let staff_token = "a".repeat(86);

    let assert_offers = |router: axum::Router, available: bool, stage: &'static str| {
        let pool = pool.clone();
        let staff_token = staff_token.clone();
        async move {
            let session = browser(&pool, None).await?;
            for lang in ["en", "pl"] {
                for path in [
                    "",
                    "start",
                    "login",
                    "mfa/login",
                    &format!("staff-invitation?token={staff_token}"),
                ] {
                    let path = format!("/{lang}/{path}");
                    let response = router
                        .clone()
                        .oneshot(request(
                            "GET",
                            &path,
                            &session,
                            "192.0.2.98:443",
                            "192.0.2.98",
                            "",
                        )?)
                        .await?;
                    assert_eq!(response.status(), StatusCode::OK, "{stage}: {path}");
                    let html = String::from_utf8(
                        to_bytes(response.into_body(), 1_000_000).await?.to_vec(),
                    )?;
                    assert_eq!(
                        html.contains(&format!("href=\"/{lang}/register\"")),
                        available,
                        "{stage}: {path}"
                    );
                }
                let invitation = format!("/{lang}/staff-invitation");
                let response = router
                    .clone()
                    .oneshot(request(
                        "POST",
                        &invitation,
                        &session,
                        "192.0.2.98:443",
                        "192.0.2.98",
                        &format!("token={staff_token}"),
                    )?)
                    .await?;
                assert_eq!(
                    response.status(),
                    StatusCode::UNAUTHORIZED,
                    "{stage}: {invitation}"
                );
                let html =
                    String::from_utf8(to_bytes(response.into_body(), 1_000_000).await?.to_vec())?;
                assert_eq!(
                    html.contains(&format!("href=\"/{lang}/register\"")),
                    available,
                    "{invitation}"
                );
                let path = format!("/{lang}/register");
                let page = router
                    .clone()
                    .oneshot(request(
                        "GET",
                        &path,
                        &session,
                        "192.0.2.98:443",
                        "192.0.2.98",
                        "",
                    )?)
                    .await?;
                assert_eq!(
                    page.status(),
                    if available {
                        StatusCode::OK
                    } else {
                        StatusCode::SERVICE_UNAVAILABLE
                    }
                );
                let html =
                    String::from_utf8(to_bytes(page.into_body(), 1_000_000).await?.to_vec())?;
                assert_eq!(html.contains(&format!("action=\"{path}\"")), available);
                if !available {
                    assert!(!html.contains(&format!("href=\"{path}\"")));
                }
            }
            Ok::<_, Box<dyn Error>>(())
        }
    };

    let turnstile = oteryn_identity::abuse::turnstile::Verifier::from_lookup(|key| {
        let value = match key {
            "OTERYN_TURNSTILE_ENABLED" => "true",
            "OTERYN_TURNSTILE_SITE_KEY" | "OTERYN_TURNSTILE_SECRET_KEY" => "unused-test-key",
            "OTERYN_TURNSTILE_VERIFY_URL" => "http://127.0.0.1:1",
            _ => return None,
        };
        Some(value.into())
    })?
    .ok_or("missing test Turnstile verifier")?;
    let assert_login_retry_offers = |available: bool| {
        let router = app.clone().layer(axum::Extension(turnstile.clone()));
        let session = session.clone();
        async move {
            for lang in ["en", "pl"] {
                for suffix in ["login", "mfa/login"] {
                    let path = format!("/{lang}/{suffix}");
                    let submit = |path: &str| {
                        request(
                            "POST",
                            path,
                            &session,
                            "192.0.2.98:443",
                            "192.0.2.98",
                            "cf-turnstile-response=",
                        )
                    };
                    let response = router.clone().oneshot(submit(&path)?).await?;
                    let response = if suffix == "mfa/login" {
                        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT, "{path}");
                        let target = response.headers()[header::LOCATION].to_str()?;
                        assert_eq!(target, format!("/{lang}/login"));
                        router.clone().oneshot(submit(target)?).await?
                    } else {
                        response
                    };
                    assert_eq!(
                        response.status(),
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "{path}"
                    );
                    let html = String::from_utf8(
                        to_bytes(response.into_body(), 1_000_000).await?.to_vec(),
                    )?;
                    assert_eq!(
                        html.contains(&format!("href=\"/{lang}/register\"")),
                        available,
                        "{path}"
                    );
                }
            }
            Ok::<_, Box<dyn Error>>(())
        }
    };

    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
        .execute(pool)
        .await?;
    assert_offers(app.clone(), true, "initial readiness").await?;
    assert_login_retry_offers(true).await?;
    let body = registration_body(&app, pool, &session, "offers@example.test", "192.0.2.98").await?;
    sqlx::query("UPDATE registration_abuse_policy SET enabled=false")
        .execute(pool)
        .await?;
    assert_offers(app.clone(), false, "policy paused").await?;
    assert_login_retry_offers(false).await?;
    let submit = || {
        request(
            "POST",
            "/en/register",
            &session,
            "192.0.2.98:443",
            "192.0.2.98",
            &body,
        )
    };
    assert_eq!(
        app.clone().oneshot(submit()?).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM accounts")
            .fetch_one(pool)
            .await?,
        0
    );
    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
        .execute(pool)
        .await?;
    assert_offers(app.clone(), true, "policy resumed").await?;
    assert_eq!(
        app.clone().oneshot(submit()?).await?.status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM accounts a JOIN outbox o ON o.payload->>'account_id'=a.id::text
         WHERE a.email='offers@example.test' AND a.status='pending_verification' AND o.kind='email.verify'",
    ).fetch_one(pool).await?, 1);

    let unpublished = "UPDATE editorial_pages SET published_at=$1
        WHERE page_id=(SELECT id FROM pages WHERE slug='terms-of-service') AND locale='pl'";
    let published_at: sqlx::types::time::OffsetDateTime = sqlx::query_scalar(
        "SELECT published_at FROM editorial_pages WHERE page_id=(SELECT id FROM pages WHERE slug='terms-of-service') AND locale='pl'",
    ).fetch_one(pool).await?;
    sqlx::query(unpublished)
        .bind(time::OffsetDateTime::now_utc() + time::Duration::days(365))
        .execute(pool)
        .await?;
    assert_offers(app.clone(), false, "unpublished legal edition").await?;
    sqlx::query(unpublished)
        .bind(published_at)
        .execute(pool)
        .await?;
    assert_offers(app.clone(), true, "legal edition restored").await?;

    let mut held = pool.begin().await?;
    sqlx::query(
        "SELECT e.page_id FROM editorial_pages e JOIN pages p ON p.id=e.page_id
         WHERE p.slug='terms-of-service' AND e.locale='en' FOR UPDATE OF e",
    )
    .fetch_one(&mut *held)
    .await?;
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        app.clone().oneshot(request(
            "GET",
            "/en/",
            &session,
            "192.0.2.98:443",
            "192.0.2.98",
            "",
        )?),
    )
    .await??;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 1_000_000).await?.to_vec())?;
    assert!(!html.contains("href=\"/en/register\""));
    held.rollback().await?;
    assert_offers(app.clone(), true, "legal row lock released").await?;

    let settings = Settings {
        enabled: true,
        commands: oteryn_characters::commands::Settings {
            enabled: true,
            create_enabled: true,
            source_authority: "oteryn:character-authority:primary".into(),
            ..Default::default()
        },
    };
    Settings::configure_exchange(settings.commands.clone());
    let character_app = compose(settings);
    assert_offers(character_app.clone(), false, "world list empty").await?;
    sqlx::query("INSERT INTO world_status(id,name) VALUES(uuidv7(),'Signup Test World')")
        .execute(pool)
        .await?;
    assert_offers(character_app.clone(), true, "world available").await?;
    sqlx::query("ALTER TABLE reserved_names RENAME TO unavailable_reserved_names")
        .execute(pool)
        .await?;
    assert_offers(character_app.clone(), false, "name source unavailable").await?;
    sqlx::query("ALTER TABLE unavailable_reserved_names RENAME TO reserved_names")
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM world_status WHERE name='Signup Test World'")
        .execute(pool)
        .await?;
    assert_offers(character_app, false, "world removed").await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM character_commands")
            .fetch_one(pool)
            .await?,
        0
    );
    db.close().await?;
    Ok(())
}
