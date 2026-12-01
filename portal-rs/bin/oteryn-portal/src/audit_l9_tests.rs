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
    if name == "production_registration_account_exists" {
        command.env("OTERYN_ACCOUNT_LOGIN", "true");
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
        let link_expected = mode == "implicit";
        assert!(
            emails
                .iter()
                .any(|email| email.contains("Account already exists"))
        );
        for (lang, recipient, unavailable) in [
            (
                "en",
                "existing@example.test",
                "Password sign-in is currently unavailable",
            ),
            ("pl", "istniejace@example.test", "Logowanie has"),
        ] {
            let email = emails
                .iter()
                .find(|email| email.contains(recipient))
                .ok_or("missing account-exists email")?;
            let email = email.replace("=\r\n", "");
            assert_eq!(
                email.contains(&format!("https://portal.example.test/{lang}/login")),
                link_expected
            );
            assert_eq!(email.contains(unavailable), !link_expected);
        }
        assert_eq!(count, 2);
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

    if name.contains("credentials") || name.contains("suspended") {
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
    const SCHEMA: &str = "HV12_ACCOUNT_EXISTS_SCHEMA";
    if let Ok(schema) = std::env::var(SCHEMA) {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .after_connect(move |conn, _| {
                let schema = schema.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1 || ',pg_catalog',false)")
                        .bind(schema)
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        drain(&pool).await?;
        let restarted = crate::worker::configured(pool.clone()).await?;
        assert_eq!(restarted.batch(&pool).await?, 0);
        return Ok(());
    }
    if std::env::var("L9_CHILD").is_err() {
        fixture("production_registration_account_exists", "starttls").await?;
        return fixture("production_registration_account_exists", "implicit").await;
    }
    assert_eq!(std::env::var("OTERYN_ENV")?, "production");
    let start = Instant::now();
    let db = database().await?;
    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
        .execute(&db.pool)
        .await?;
    let delivery = crate::registration_delivery::ready();
    let signup = delivery && oteryn_identity::login::enabled();
    assert!(signup);
    let app = crate::registration_delivery::admission(app(db.pool.clone()), delivery, signup);
    for (email, lang, source) in [
        ("existing@example.test", "en", "192.0.2.1"),
        ("istniejace@example.test", "pl", "192.0.2.2"),
    ] {
        let id = account(&db.pool, email).await?;
        sqlx::query("UPDATE accounts SET locale=$1 WHERE id=$2")
            .bind(lang)
            .bind(id)
            .execute(&db.pool)
            .await?;
        let browser = browser(&db.pool, None).await?;
        let body = registration_body(&app, &db.pool, &browser, email, source).await?;
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                "/en/register",
                &browser,
                "10.0.0.1:1234",
                source,
                &body,
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()[header::LOCATION],
            "/en/register/check-inbox"
        );
    }
    // Persist a previous claim and let a separate process reclaim it after its lease expires.
    let claimed = oteryn_db::outbox::claim(&db.pool, 2, 30).await?;
    assert_eq!(claimed.len(), 2);
    assert!(claimed.iter().all(|job| job.kind == "email.account_exists"));
    sqlx::query("UPDATE outbox SET leased_until=now()-interval '1 second' WHERE kind='email.account_exists'")
        .execute(&db.pool).await?;
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(&db.pool)
        .await?;
    let mode = std::env::var("OTERYN_SMTP_TLS_MODE")?;
    let status = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "audit_l9_tests::production_registration_account_exists",
            "--nocapture",
        ])
        .env(SCHEMA, schema)
        .env(
            "OTERYN_ACCOUNT_LOGIN",
            if mode == "implicit" { "true" } else { "false" },
        )
        .status()?;
    assert!(status.success(), "worker dispatch failed");
    let done: i64 = sqlx::query_scalar("SELECT count(*) FROM outbox WHERE kind='email.account_exists' AND state='done' AND attempts=2")
        .fetch_one(&db.pool).await?;
    assert_eq!(done, 2);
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
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key(header::LOCATION));
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains("Your password has been changed"));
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
    let delivery = crate::registration_delivery::ready();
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
async fn passkey_mutations_return_to_a_mounted_sign_in() -> Result {
    use webauthn_authenticator_rs::{WebauthnAuthenticator, softpasskey::SoftPasskey};
    const CASE: &str = "HV12_PASSKEYS_CASE";
    let Ok(case) = std::env::var(CASE) else {
        for (case, passkeys, login) in [
            ("off", "false", "false"),
            ("passkeys-only", "true", "false"),
            ("password-login", "true", "true"),
        ] {
            let status = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "audit_l9_tests::passkey_mutations_return_to_a_mounted_sign_in",
                    "--nocapture",
                ])
                .env(CASE, case)
                .env("OTERYN_ACCOUNT_PASSKEYS", passkeys)
                .env("OTERYN_ACCOUNT_LOGIN", login)
                .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.test")
                .env("OTERYN_WEBAUTHN_RP_ID", "portal.example.test")
                .status()?;
            assert!(status.success(), "{case}");
        }
        return Ok(());
    };
    let db = empty_database().await?;
    let app = crate::passkeys_http::configured_router(db.pool.clone())?
        .merge(crate::login_http::configured_router(db.pool.clone()));
    for (lang, source) in [("en", "192.0.2.21:1234"), ("pl", "192.0.2.22:1234")] {
        let base = format!("/{lang}/account/passkeys");
        let login = format!("/{lang}/login");
        let send = |method, path: &str, session: &(String, String), body: &str| {
            request(method, path, session, source, "192.0.2.22", body)
        };
        if case == "off" {
            let guest = browser(&db.pool, None).await?;
            assert_eq!(
                app.clone()
                    .oneshot(send("GET", &base, &guest, "")?)
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                app.clone()
                    .oneshot(send("POST", &format!("{base}/register/start"), &guest, "")?)
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );
            continue;
        }
        let id = account(&db.pool, &format!("passkeys-{lang}@example.test")).await?;
        let session = browser(&db.pool, Some(id)).await?;
        let start = format!("{base}/register/start");
        let json_request = |path: &str, body: serde_json::Value| -> Result<Request<Body>> {
            let mut request = send("POST", path, &session, &body.to_string())?;
            request
                .headers_mut()
                .insert(header::CONTENT_TYPE, "application/json".parse()?);
            Ok(request)
        };
        let response = app
            .clone()
            .oneshot(json_request(
                &start,
                serde_json::json!({"password":"wrong"}),
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = app
            .clone()
            .oneshot(json_request(
                &start,
                serde_json::json!({"password":"old password"}),
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let value: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 65536).await?)?;
        let mut options = value["options"].clone();
        // The software authenticator can sign proofs but cannot create a resident key.
        options["publicKey"]["authenticatorSelection"]["residentKey"] = "discouraged".into();
        options["publicKey"]["authenticatorSelection"]["requireResidentKey"] = false.into();
        let registration = SoftPasskey::new(true).do_registration(
            "https://portal.example.test".parse()?,
            serde_json::from_value(options)?,
        )?;
        let completion = serde_json::json!({"token": value["token"], "credential": registration});
        let finish = format!("{base}/register/finish");
        let response = app
            .clone()
            .oneshot(json_request(&finish, completion.clone())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let value: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 65536).await?)?;
        let expected = if case == "passkeys-only" {
            &base
        } else {
            &login
        };
        assert_eq!(value["location"].as_str(), Some(expected.as_str()));
        let replay = app
            .clone()
            .oneshot(json_request(&finish, completion)?)
            .await?;
        assert_eq!(replay.status(), StatusCode::FORBIDDEN);

        let passkey: uuid::Uuid =
            sqlx::query_scalar("SELECT id FROM account_passkeys WHERE account_id=$1")
                .bind(id)
                .fetch_one(&db.pool)
                .await?;
        let session = browser(&db.pool, Some(id)).await?;
        let page = app
            .clone()
            .oneshot(send("GET", &base, &session, "")?)
            .await?;
        let html = String::from_utf8(to_bytes(page.into_body(), 65536).await?.to_vec())?;
        let removal = format!("{base}/{passkey}/remove");
        assert!(html.contains(&removal));
        let outsider = account(&db.pool, &format!("outsider-{lang}@example.test")).await?;
        let other = browser(&db.pool, Some(outsider)).await?;
        let form = |csrf: &str| format!("_csrf={csrf}&password=old+password");
        let response = app
            .clone()
            .oneshot(send("POST", &removal, &other, &form(&other.1))?)
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = app
            .clone()
            .oneshot(send("POST", &removal, &session, &form(&session.1))?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], expected.as_str());
        let (keys, sessions): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM account_passkeys WHERE account_id=$1),
                    (SELECT count(*) FROM web_sessions WHERE account_id=$1)",
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!((keys, sessions), (0, 0));
        let guest = browser(&db.pool, None).await?;
        let destination = app
            .clone()
            .oneshot(send("GET", expected, &guest, "")?)
            .await?;
        assert_eq!(destination.status(), StatusCode::OK);
        if case == "passkeys-only" {
            let html = String::from_utf8(to_bytes(destination.into_body(), 65536).await?.to_vec())?;
            assert!(html.contains("data-passkey=\"authenticate\""));
            assert_eq!(
                app.clone()
                    .oneshot(send("GET", &login, &guest, "")?)
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );
        }
    }
    db.close().await
}

#[tokio::test]
async fn verification_results_follow_login_and_delivery_availability() -> Result {
    const CASE: &str = "HV12_VERIFICATION_CASE";
    let Ok(case) = std::env::var(CASE) else {
        for login in ["true", "false"] {
            let status = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "audit_l9_tests::verification_results_follow_login_and_delivery_availability",
                    "--nocapture",
                ])
                .env(CASE, login)
                .env("OTERYN_ACCOUNT_LOGIN", login)
                .env("OTERYN_PENDING_SIGNUP_EMAIL_CORRECTION_ENABLED", "false")
                .status()?;
            assert!(status.success(), "login={login}");
        }
        return Ok(());
    };
    let login = case == "true";
    let db = empty_database().await?;
    let configured = |delivery, correction| {
        use oteryn_identity::consents::FeatureFlags;
        let mut flags = FeatureFlags::new();
        if correction {
            flags.insert("pending-signup-email-correction".into());
        }
        let routes = oteryn_web::router(
            oteryn_web::AppState {
                db: db.pool.clone(),
            },
            "static",
        )
        .merge(crate::login_http::configured_router(db.pool.clone()))
        .layer(axum::Extension(flags));
        crate::registration_delivery::admission(routes, delivery, delivery && login)
    };
    for (lang, peer, offline, sign_in_paused) in [
        (
            "en",
            "192.0.2.41:1234",
            "Verification emails are currently unavailable",
            "Password sign-in is currently unavailable",
        ),
        (
            "pl",
            "192.0.2.42:1234",
            "Wysyłanie wiadomości weryfikacyjnych jest obecnie niedostępne",
            "Logowanie hasłem jest obecnie niedostępne",
        ),
    ] {
        let pending = browser(&db.pool, None).await?;
        let email = format!("native-signup-{lang}@example.test");
        let id: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,locale,status) VALUES($1,'unused',$2,'pending_verification') RETURNING id",
        ).bind(&email).bind(lang).fetch_one(&db.pool).await?;
        let raw = pending.0.split_once('=').ok_or("cookie value")?.1;
        let token = uuid::Uuid::now_v7().simple().to_string().repeat(2);
        let target = "/oauth/authorize?response_type=code&state=signup";
        sqlx::query("UPDATE web_sessions SET data=jsonb_build_object('native_signups',jsonb_build_array(jsonb_build_object('account',$2::uuid,'target',$3::text))) WHERE id_hash=$1")
            .bind(Sha256::digest(raw.as_bytes()).to_vec()).bind(id).bind(target).execute(&db.pool).await?;
        sqlx::query("INSERT INTO account_email_tokens(account_id,token_hash,purpose,expires_at) VALUES($1,$2,'verify_email',now()+interval '1 hour')")
            .bind(id).bind(oteryn_identity::verify::token_hash(&token)).execute(&db.pool).await?;
        let send = |method, path: &str, session: &(String, String), body: &str| {
            request(method, path, session, peer, "192.0.2.41", body)
        };
        let verification = format!("/{lang}/verify-email");
        let resend = format!("{verification}/resend");
        let correct = format!("{verification}/correct");
        let app = configured(false, true);
        let verify = format!("{verification}?token={token}");
        let invalid = app
            .clone()
            .oneshot(send(
                "POST",
                &verify,
                &(pending.0.clone(), "wrong".into()),
                "",
            )?)
            .await?;
        assert_eq!(invalid.status(), StatusCode::FORBIDDEN);
        let response = app
            .clone()
            .oneshot(send("POST", &verify, &pending, "")?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let next = response.headers()[header::SET_COOKIE]
            .to_str()?
            .split(';')
            .next()
            .ok_or("verification cookie")?
            .to_owned();
        let raw = next.split_once('=').ok_or("verification cookie value")?.1;
        let native: String = sqlx::query_scalar(
            "SELECT data->>'native_oauth_return' FROM web_sessions WHERE id_hash=$1",
        )
        .bind(Sha256::digest(raw.as_bytes()).to_vec())
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(native, target);
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        let continuation = format!("/{lang}/login?native_login=");
        assert_eq!(html.contains(&continuation), login);
        assert_eq!(html.contains(sign_in_paused), !login);
        if login {
            let href = html
                .split_once(&format!("href=\"{continuation}"))
                .and_then(|(_, rest)| rest.split_once('"'))
                .ok_or("native login href")?
                .0;
            let response = app
                .clone()
                .oneshot(send(
                    "GET",
                    &format!("{continuation}{href}"),
                    &(next.to_owned(), String::new()),
                    "",
                )?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
        }
        let state: (bool, bool) = sqlx::query_as(
            "SELECT a.status='active' AND a.email_verified_at IS NOT NULL,t.used_at IS NOT NULL
             FROM accounts a JOIN account_email_tokens t ON t.account_id=a.id WHERE a.id=$1",
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(state, (true, true));

        // Reuse the consumed link after rebuilding the router with each delivery configuration.
        for (delivery, correction) in [(false, true), (true, false), (true, true)] {
            let app = configured(delivery, correction);
            let guest = browser(&db.pool, None).await?;
            for (path, status) in [
                (verify.clone(), StatusCode::UNPROCESSABLE_ENTITY),
                (format!("/{lang}/register/check-inbox"), StatusCode::OK),
            ] {
                let response = app.clone().oneshot(send("GET", &path, &guest, "")?).await?;
                assert_eq!(response.status(), status);
                let html =
                    String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
                assert_eq!(html.contains(offline), !delivery);
                assert_eq!(html.contains(&format!("href=\"{resend}\"")), delivery);
                assert_eq!(
                    html.contains(&format!("href=\"{correct}\"")),
                    delivery && correction
                );
            }
            for (path, enabled) in [(&resend, true), (&correct, correction)] {
                let response = app.clone().oneshot(send("GET", path, &guest, "")?).await?;
                assert_eq!(
                    response.status(),
                    match (delivery, enabled) {
                        (false, _) => StatusCode::SERVICE_UNAVAILABLE,
                        (true, false) => StatusCode::NOT_FOUND,
                        (true, true) => StatusCode::OK,
                    }
                );
                if !delivery {
                    let response = app.clone().oneshot(send("POST", path, &guest, "")?).await?;
                    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
                }
            }
        }
        let queued: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM outbox WHERE kind IN ('email.verify','email.account_exists')",
        )
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(queued, 0);
    }
    db.close().await
}
