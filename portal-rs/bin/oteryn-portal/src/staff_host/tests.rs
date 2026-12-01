use super::*;
use crate::mfa_http::test_db as database;
use axum::{
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, header, request::Builder},
};
use oteryn_admin::web::PortalIdentity;
use oteryn_identity::mfa::Mfa;
use oteryn_web::session::{COOKIE_NAME, SessionLayer};
use sqlx::PgPool;
use std::{
    net::SocketAddr,
    time::{SystemTime, UNIX_EPOCH},
};
use tower::ServiceExt;

const STAFF: &str = "staff.example.test";
const PUBLIC: &str = "public.example.test";
const SHARED: &str = "portal.example.test";
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn panel(enabled: bool) -> PanelConfig {
    PanelConfig {
        admin_panel: enabled,
        host: STAFF.to_owned(),
    }
}

fn browser_request(path: &str, host: &str) -> Builder {
    Request::builder()
        .uri(path)
        .header(header::HOST, host)
        .header(header::ACCEPT, "text/html")
        .header(header::ACCEPT_LANGUAGE, "en")
        .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 1234))))
}

fn public_routes(pool: PgPool) -> Router {
    oteryn_web::router(
        oteryn_web::AppState { db: pool },
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../static"),
    )
    .merge(oteryn_web::favicon::router())
}

#[tokio::test]
async fn staff_host_homes_redirect_and_public_routes_keep_their_responses() -> TestResult {
    let pool = oteryn_db::lazy_pool("postgres://localhost/unreachable")?;
    let routes = public_routes(pool);
    let app = layer(routes.clone(), panel(true));
    for path in ["/", "/en/", "/pl/"] {
        let staff = app
            .clone()
            .oneshot(browser_request(path, STAFF).body(Body::empty())?)
            .await?;
        assert_eq!(staff.status(), StatusCode::SEE_OTHER);
        assert_eq!(staff.headers()[header::LOCATION], "/admin");
        let old = routes
            .clone()
            .oneshot(browser_request(path, PUBLIC).body(Body::empty())?)
            .await?;
        let public = app
            .clone()
            .oneshot(browser_request(path, PUBLIC).body(Body::empty())?)
            .await?;
        assert_eq!(public.status(), old.status());
        assert_eq!(
            public.headers().get(header::LOCATION),
            old.headers().get(header::LOCATION)
        );
        assert_eq!(
            to_bytes(public.into_body(), 1024 * 1024).await?,
            to_bytes(old.into_body(), 1024 * 1024).await?,
        );
    }
    let wrong_host = browser_request("/", STAFF).header(header::HOST, PUBLIC);
    for (router, request) in [
        (app.clone(), wrong_host),
        (layer(routes, panel(false)), browser_request("/", STAFF)),
    ] {
        let response = router.oneshot(request.body(Body::empty())?).await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/en/");
    }
    for path in ["/healthz", "/en/register", "/administrator", "/en/wiki"] {
        let response = app
            .clone()
            .oneshot(browser_request(path, STAFF).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    for path in ["/favicon.ico", "/static/css/tokens.css"] {
        let response = app
            .clone()
            .oneshot(browser_request(path, STAFF).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
    }
    Ok(())
}

async fn form_page(response: Response) -> TestResult<(String, String, String)> {
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = session_cookie(&response)?;
    let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
    let csrf = csrf_token(&html)?.to_owned();
    Ok((cookie, csrf, html))
}

fn csrf_token(html: &str) -> TestResult<&str> {
    Ok(html
        .split_once("name=\"_csrf\" value=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .ok_or("missing CSRF token")?
        .0)
}

fn session_cookie(response: &Response) -> TestResult<String> {
    Ok(response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.split_once(';').map(|(pair, _)| pair))
        .find(|pair| {
            pair.strip_prefix(COOKIE_NAME)
                .is_some_and(|value| value.len() > 1)
        })
        .ok_or("missing session cookie")?
        .to_owned())
}

fn assert_staff_layout(html: &str, title: &str) {
    assert!(html.contains(&format!("<title>{title} · Oteryn</title>")));
    assert!(html.contains(&format!("<h1>{title}</h1>")));
    for public_markup in ["<nav", "<footer", "/register", "class=\"op-shell"] {
        assert!(
            !html.contains(public_markup),
            "staff page contains {public_markup}"
        );
    }
}

async fn finish_mfa(
    app: &Router,
    host: &str,
    sign_in: &str,
    recovery_code: &str,
    destination: &str,
) -> TestResult<String> {
    let response = app
        .clone()
        .oneshot(browser_request(sign_in, host).body(Body::empty())?)
        .await?;
    let (cookie, csrf, html) = form_page(response).await?;
    if host == STAFF {
        assert_staff_layout(&html, "Admin panel sign-in");
    } else {
        assert!(html.contains("<title>Sign in · Oteryn</title>"));
        assert!(html.contains("id=\"portal-navigation\""));
        assert!(html.contains("<footer"));
        assert!(html.contains("href=\"/en/register\""));
    }

    let post = |path: &str, cookie: &str, data: String| {
        browser_request(path, host)
            .method(Method::POST)
            .header(header::COOKIE, cookie)
            .header(header::ORIGIN, format!("https://{host}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(data))
    };
    let response = app
        .clone()
        .oneshot(post(
            "/en/login",
            &cookie,
            format!("_csrf={csrf}&email=operator%40example.test&password=test+password"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], "/en/mfa/challenge");
    let pending_cookie = session_cookie(&response)?;
    assert_ne!(pending_cookie, cookie);
    let response = app
        .clone()
        .oneshot(
            browser_request("/en/mfa/challenge", host)
                .header(header::COOKIE, &pending_cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
    if host == STAFF {
        assert_staff_layout(&html, "Admin panel sign-in");
    } else {
        assert!(html.contains("<title>Account security · Oteryn</title>"));
        assert!(html.contains("id=\"portal-navigation\""));
    }
    let csrf = csrf_token(&html)?;
    let data = serde_urlencoded::to_string([("_csrf", csrf), ("code", recovery_code)])?;
    let response = app
        .clone()
        .oneshot(post("/en/mfa/challenge", &pending_cookie, data)?)
        .await?;
    assert_eq!(
        response.status(),
        if host == STAFF {
            StatusCode::SEE_OTHER
        } else {
            StatusCode::FOUND
        }
    );
    assert_eq!(response.headers()[header::LOCATION], destination);
    let authenticated_cookie = session_cookie(&response)?;
    assert_ne!(authenticated_cookie, pending_cookie);
    Ok(authenticated_cookie)
}

#[tokio::test]
async fn postgres_staff_host_sign_in_completes_mfa_and_restricts_destinations() -> TestResult {
    const CHILD: &str = "STAFF_HOST_BROWSER_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new(std::env::current_exe()?)
            .args([
                "postgres_staff_host_sign_in_completes_mfa_and_restricts_destinations",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("OTERYN_ADMIN_PANEL", "true")
            .env("OTERYN_ADMIN_HOST", STAFF)
            .env("OTERYN_PUBLIC_ORIGIN", format!("https://{PUBLIC}"))
            .env("OTERYN_ACCOUNT_LOGIN", "true")
            .env("OTERYN_ACCOUNT_MFA", "true")
            .env("OTERYN_MFA_KEY", "07".repeat(32))
            .status()?;
        assert!(result.success());
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let account: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('operator@example.test',$1,'active','en',now()) RETURNING id",
    )
    .bind(oteryn_identity::password::hash("test password")?)
    .fetch_one(pool).await?;
    let mfa = Mfa::new(pool.clone(), [7; 32]);
    let enrollment = mfa
        .enroll(account, "test password")
        .await?
        .ok_or("enrollment")?;
    let secret = totp_rs::Secret::Encoded(enrollment.secret).to_bytes()?;
    let code = totp_rs::TOTP::new(totp_rs::Algorithm::SHA1, 6, 1, 30, secret)?
        .generate(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs());
    let codes = mfa
        .confirm(account, "test password", &code)
        .await?
        .ok_or("confirmation")?;
    let grant = sqlx::query("INSERT INTO account_roles(account_id, role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(account).execute(pool).await?;
    assert_eq!(grant.rows_affected(), 1);

    let identity = PortalIdentity::configured(pool.clone());
    let app = public_routes(pool.clone())
        .merge(oteryn_content::news::configured_router(pool.clone())?)
        .merge(oteryn_admin::web::router(
            pool.clone(),
            panel(true),
            identity.clone(),
            identity,
        ))
        .merge(crate::login_http::configured_router(pool.clone()));
    let app = crate::mfa_http::configured(app, pool.clone())?;
    let app = app.layer(middleware::from_fn_with_state(
        Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: SessionLayer::new(pool.clone()),
        },
        shell,
    ));
    let app = configured(oteryn_web::register::configured(app))?;

    let response = app
        .clone()
        .oneshot(browser_request("/pl/login", STAFF).body(Body::empty())?)
        .await?;
    let (_, _, html) = form_page(response).await?;
    assert_staff_layout(&html, "Logowanie do panelu administracyjnego");

    let response = app
        .clone()
        .oneshot(browser_request("/admin", STAFF).body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()[header::LOCATION].to_str()?;
    assert!(location.starts_with("/login?"));
    let mut codes = codes.iter();
    let cookie = finish_mfa(&app, STAFF, location, codes.next().ok_or("code")?, "/admin").await?;
    let admin = app
        .clone()
        .oneshot(
            browser_request("/admin", STAFF)
                .header(header::COOKIE, cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(admin.status(), StatusCode::OK);

    let path = "/admin/roles?view=active";
    let response = app
        .clone()
        .oneshot(browser_request(path, STAFF).body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()[header::LOCATION].to_str()?;
    finish_mfa(&app, STAFF, location, codes.next().ok_or("code")?, path).await?;
    for rejected in ["/en/news", "https://outside.example.test/admin"] {
        let query = serde_urlencoded::to_string([("next", rejected)])?;
        finish_mfa(
            &app,
            STAFF,
            &format!("/en/login?{query}"),
            codes.next().ok_or("code")?,
            "/admin",
        )
        .await?;
    }
    finish_mfa(
        &app,
        PUBLIC,
        "/en/login?next=%2Fadmin",
        codes.next().ok_or("code")?,
        "/en/",
    )
    .await?;
    for (host, admin, news) in [
        (STAFF, StatusCode::SEE_OTHER, StatusCode::NOT_FOUND),
        (PUBLIC, StatusCode::NOT_FOUND, StatusCode::OK),
    ] {
        for (path, status) in [("/admin", admin), ("/en/news", news)] {
            let response = app
                .clone()
                .oneshot(browser_request(path, host).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), status, "{host}{path}");
        }
    }
    db.close().await?;
    Ok(())
}

#[test]
fn the_public_host_is_not_a_dedicated_staff_host() {
    assert!(shares_public_host(
        "localhost:18443",
        Some("https://localhost:18443")
    ));
    assert!(shares_public_host(
        "Portal.Example",
        Some("https://portal.example/")
    ));
    assert!(!shares_public_host(
        "staff.example",
        Some("https://portal.example")
    ));
    assert!(!shares_public_host("staff.example", None));
    assert!(!shares_public_host("", Some("https://portal.example")));
}

#[test]
fn shared_host_uses_browser_authority_and_preserves_distinct_ports() {
    for (host, origin, shared) in [
        ("portal.example", "https://PORTAL.example:443/", true),
        ("PORTAL.example:443", "https://portal.example", true),
        ("portal.example", "http://portal.example:80/", true),
        ("[::1]", "https://[0:0:0:0:0:0:0:1]:443/", true),
        ("portal.example:8443", "https://portal.example", false),
        ("portal.example", "https://portal.example:8443", false),
        ("portal.example:443", "http://portal.example:443", true),
        ("portal.example", "https://portal.example/?query", false),
        ("portal.example", "https://portal.example//", false),
        ("portal.example/", "https://portal.example", false),
    ] {
        assert_eq!(
            shares_public_host(host, Some(origin)),
            shared,
            "{host} {origin}"
        );
    }
}

fn signup_app(pool: &PgPool) -> TestResult<Router> {
    let identity = PortalIdentity::configured(pool.clone());
    let mut registry = oteryn_ui::Registry::default();
    registry.login = oteryn_identity::login::enabled();
    registry.registration = registry.login;
    let app = public_routes(pool.clone()).merge(oteryn_admin::web::router(
        pool.clone(),
        PanelConfig::configured()?,
        identity.clone(),
        identity,
    ));
    let app = app.layer(middleware::from_fn_with_state(
        Shell {
            registry,
            sessions: SessionLayer::new(pool.clone()),
        },
        shell,
    ));
    let app = oteryn_web::register::configured(app);
    configured(crate::registration_delivery::admission(app))
}

fn signup_request(path: &str) -> Builder {
    // Exercise each locale with a separate browser source and its own rate budget.
    let client = if path.starts_with("/pl/") { 2 } else { 1 };
    browser_request(path, SHARED)
        .extension(ConnectInfo(SocketAddr::from(([192, 0, 2, client], 1234))))
}

async fn signup_get(app: &Router, path: &str) -> TestResult<Response> {
    Ok(app
        .clone()
        .oneshot(signup_request(path).body(Body::empty())?)
        .await?)
}

async fn signup_post(
    app: &Router,
    path: &str,
    cookie: &str,
    origin: &str,
    fields: &[(&str, &str)],
) -> TestResult<Response> {
    Ok(app
        .clone()
        .oneshot(
            signup_request(path)
                .method(Method::POST)
                .header(header::COOKIE, cookie)
                .header(header::ORIGIN, origin)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(serde_urlencoded::to_string(fields)?))?,
        )
        .await?)
}

async fn signup_work(
    app: &Router,
    path: &str,
    cookie: &str,
    csrf: &str,
    origin: &str,
) -> TestResult<(String, String)> {
    let response = app
        .clone()
        .oneshot(
            signup_request(&format!("{path}/abuse/challenge"))
                .method(Method::POST)
                .header(header::COOKIE, cookie)
                .header(header::ORIGIN, origin)
                .header("x-csrf-token", csrf)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let challenge: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
    let token = challenge["token"].as_str().ok_or("challenge token")?;
    let nonce = (0..10_000_000_u64)
        .map(|value| value.to_string())
        .find(|nonce| oteryn_identity::abuse::valid_solution(token, nonce))
        .ok_or("proof search exhausted")?;
    Ok((token.to_owned(), nonce))
}

async fn verification_jobs(pool: &PgPool, account: uuid::Uuid) -> TestResult<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT payload->>'token' FROM outbox WHERE kind='email.verify'
         AND payload->>'account_id'=$1 ORDER BY created_at, id",
    )
    .bind(account.to_string())
    .fetch_all(pool)
    .await?)
}

#[tokio::test]
async fn postgres_shared_staff_authority_preserves_localized_signup_and_verification() -> TestResult
{
    const TEST: &str = "staff_host::tests::postgres_shared_staff_authority_preserves_localized_signup_and_verification";
    const CHILD: &str = "SHARED_STAFF_SIGNUP_TEST_CASE";
    const ORIGIN: &str = "https://portal.example.test";
    const FOREIGN: &str = "https://foreign.example.test";
    const PASSWORD: &str = "long-test-password99";

    let Ok(case) = std::env::var(CHILD) else {
        for (case, admin, login, correct) in [
            ("shared", "true", "true", "true"),
            ("panel-off", "false", "true", "false"),
            ("signup-off", "true", "false", "false"),
        ] {
            let child = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, case)
                .env("OTERYN_ADMIN_PANEL", admin)
                .env("OTERYN_ADMIN_HOST", SHARED)
                .env("OTERYN_PUBLIC_ORIGIN", "https://PORTAL.example.test:443/")
                .env("OTERYN_ACCOUNT_LOGIN", login)
                .env(
                    "OTERYN_TERMS_VERSION",
                    oteryn_identity::consents::DEFAULT_LEGAL_VERSION,
                )
                .env(
                    "OTERYN_PRIVACY_VERSION",
                    oteryn_identity::consents::DEFAULT_LEGAL_VERSION,
                )
                .env("OTERYN_PENDING_SIGNUP_EMAIL_CORRECTION_ENABLED", correct)
                .env("OTERYN_SMTP_HOST", "smtp.example.test")
                .env("OTERYN_SMTP_USERNAME", "fixture-user")
                .env("OTERYN_SMTP_PASSWORD", "fixture-password")
                .env("OTERYN_SMTP_FROM", "security@example.test")
                .env("OTERYN_MAIL_FROM", "portal@example.test")
                .env_remove("OTERYN_SMTP_PORT")
                .env_remove("OTERYN_SMTP_TLS_MODE")
                .status()?;
            assert!(child.success(), "{case}");
        }
        return Ok(());
    };

    let db = crate::reset_http::tests::db::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let version = oteryn_identity::consents::DEFAULT_LEGAL_VERSION;
    oteryn_db::test_support::seed_final_signup_editions(pool, version).await?;
    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact)
         VALUES('AE9F0',ARRAY[]::text[],now()+interval '1 hour',true,pg_current_xact_id())",
    )
    .execute(pool)
    .await?;

    assert!(crate::registration_delivery::ready());
    let app = signup_app(pool)?;
    let admin = signup_get(&app, "/admin").await?;
    assert_eq!(
        admin.status(),
        if case == "panel-off" {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::SEE_OTHER
        }
    );
    let wrong_host = app
        .clone()
        .oneshot(browser_request("/admin", STAFF).body(Body::empty())?)
        .await?;
    assert_eq!(wrong_host.status(), StatusCode::NOT_FOUND);

    for locale in ["en", "pl"] {
        let signup = format!("/{locale}/register");
        let inbox = format!("{signup}/check-inbox");
        let verify = format!("/{locale}/verify-email");
        let resend = format!("{verify}/resend");
        let correction = format!("{verify}/correct");
        let response = signup_get(&app, &signup).await?;
        if case == "signup-off" {
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let post = signup_post(&app, &signup, "", ORIGIN, &[]).await?;
            assert_eq!(post.status(), StatusCode::SERVICE_UNAVAILABLE);
            let home = signup_get(&app, &format!("/{locale}/")).await?;
            assert_eq!(home.status(), StatusCode::OK);
            let html = to_bytes(home.into_body(), 1024 * 1024).await?;
            assert!(!std::str::from_utf8(&html)?.contains(&format!("href=\"{signup}\"")));
            continue;
        }

        let (cookie, csrf, _) = form_page(response).await?;
        let email = format!("{locale}@example.test");
        let (work_token, work_nonce) = signup_work(&app, &signup, &cookie, &csrf, ORIGIN).await?;
        let signup_fields = [
            ("_csrf", csrf.as_str()),
            ("work_token", work_token.as_str()),
            ("work_nonce", work_nonce.as_str()),
            ("email", email.as_str()),
            ("password", PASSWORD),
            ("password_confirmation", PASSWORD),
            ("terms", version),
            ("privacy", version),
        ];
        let refused = signup_post(&app, &signup, &cookie, FOREIGN, &signup_fields).await?;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM accounts WHERE email=$1)")
            .bind(&email)
            .fetch_one(pool)
            .await?;
        assert!(!exists);

        let registered = signup_post(&app, &signup, &cookie, ORIGIN, &signup_fields).await?;
        assert_eq!(registered.status(), StatusCode::SEE_OTHER);
        assert_eq!(registered.headers()[header::LOCATION], inbox);
        let (account, status, stored_locale): (uuid::Uuid, String, String) =
            sqlx::query_as("SELECT id,status,locale FROM accounts WHERE email=$1")
                .bind(&email)
                .fetch_one(pool)
                .await?;
        assert_eq!(status, "pending_verification");
        assert_eq!(stored_locale, locale);
        let jobs = verification_jobs(pool, account).await?;
        assert_eq!(jobs.len(), 1);
        let original = &jobs[0];

        let inbox_page = signup_get(&app, &inbox).await?;
        assert_eq!(inbox_page.status(), StatusCode::OK);
        let html = to_bytes(inbox_page.into_body(), 1024 * 1024).await?;
        let html = std::str::from_utf8(&html)?;
        assert!(html.contains(&format!("href=\"{resend}\"")));
        assert_eq!(
            html.contains(&format!("href=\"{correction}\"")),
            case == "shared"
        );

        let correction_page = signup_get(&app, &correction).await?;
        let email = if case == "shared" {
            let (cookie, csrf, _) = form_page(correction_page).await?;
            let corrected = format!("{locale}-corrected@example.test");
            let mut fields = [
                ("_csrf", csrf.as_str()),
                ("email", email.as_str()),
                ("new_email", corrected.as_str()),
                ("password", "incorrect password"),
            ];
            let refused = signup_post(&app, &correction, &cookie, ORIGIN, &fields).await?;
            assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(verification_jobs(pool, account).await?, jobs);
            fields[3].1 = PASSWORD;
            let result = signup_post(&app, &correction, &cookie, ORIGIN, &fields).await?;
            assert_eq!(result.status(), StatusCode::SEE_OTHER);
            assert_eq!(result.headers()[header::LOCATION], inbox);
            let stored: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
                .bind(account)
                .fetch_one(pool)
                .await?;
            assert_eq!(stored, corrected);
            let retired = signup_get(&app, &format!("{verify}?token={original}")).await?;
            assert_eq!(retired.status(), StatusCode::UNPROCESSABLE_ENTITY);
            corrected
        } else {
            assert_eq!(correction_page.status(), StatusCode::NOT_FOUND);
            email
        };

        let before_resend = verification_jobs(pool, account).await?;
        let token = before_resend.last().ok_or("missing verification job")?;
        assert_eq!(before_resend.len(), if case == "shared" { 2 } else { 1 });
        // The resend cooldown has passed, but the existing link is still live.
        sqlx::query("UPDATE account_email_tokens SET updated_at=now()-interval '61 seconds' WHERE account_id=$1")
            .bind(account)
            .execute(pool)
            .await?;
        let resend_page = signup_get(&app, &resend).await?;
        let (cookie, csrf, _) = form_page(resend_page).await?;
        let fields = [("_csrf", csrf.as_str()), ("email", email.as_str())];
        let refused = signup_post(&app, &resend, &cookie, FOREIGN, &fields).await?;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert_eq!(verification_jobs(pool, account).await?, before_resend);
        let (first, concurrent) = tokio::try_join!(
            signup_post(&app, &resend, &cookie, ORIGIN, &fields),
            signup_post(&app, &resend, &cookie, ORIGIN, &fields),
        )?;
        let retry = signup_post(&app, &resend, &cookie, ORIGIN, &fields).await?;
        for result in [first, concurrent, retry] {
            assert_eq!(result.status(), StatusCode::SEE_OTHER);
            assert_eq!(result.headers()[header::LOCATION], inbox);
        }
        let mut expected_jobs = before_resend.clone();
        expected_jobs.push(token.clone());
        assert_eq!(verification_jobs(pool, account).await?, expected_jobs);

        // Build the browser stack afresh and follow the link from the durable job.
        let restarted = signup_app(pool)?;
        let link = format!("{verify}?token={token}");
        let confirmation = signup_get(&restarted, &link).await?;
        let (cookie, csrf, _) = form_page(confirmation).await?;
        let fields = [("_csrf", csrf.as_str())];
        let refused = signup_post(&restarted, &link, &cookie, FOREIGN, &fields).await?;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        let still_pending: bool = sqlx::query_scalar(
            "SELECT status='pending_verification' AND email_verified_at IS NULL FROM accounts WHERE id=$1",
        )
        .bind(account)
        .fetch_one(pool)
        .await?;
        assert!(still_pending);
        let confirmed = signup_post(&restarted, &link, &cookie, ORIGIN, &fields).await?;
        assert_eq!(confirmed.status(), StatusCode::OK);
        let activated: bool = sqlx::query_scalar(
            "SELECT a.status='active' AND a.email_verified_at IS NOT NULL AND t.used_at IS NOT NULL
             FROM accounts a JOIN account_email_tokens t ON t.account_id=a.id
             WHERE a.id=$1 AND t.token_hash=$2",
        )
        .bind(account)
        .bind(oteryn_identity::verify::token_hash(token))
        .fetch_one(pool)
        .await?;
        assert!(activated);

        let fresh = signup_get(&restarted, &resend).await?;
        let (cookie, csrf, _) = form_page(fresh).await?;
        let replay = signup_post(&restarted, &link, &cookie, ORIGIN, &[("_csrf", &csrf)]).await?;
        assert_eq!(replay.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    if case == "signup-off" {
        let wrote: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM accounts) OR EXISTS(SELECT FROM outbox WHERE kind='email.verify')",
        )
        .fetch_one(pool)
        .await?;
        assert!(!wrote);
    }
    db.close().await?;
    Ok(())
}
