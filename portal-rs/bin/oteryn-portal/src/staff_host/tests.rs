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
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::{
    net::SocketAddr,
    time::{SystemTime, UNIX_EPOCH},
};
use tower::ServiceExt;

const STAFF: &str = "staff.example.test";
const PUBLIC: &str = "public.example.test";
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn panel(enabled: bool) -> PanelConfig {
    PanelConfig {
        admin_panel: enabled,
        host: STAFF.to_owned(),
    }
}

fn browser_request(path: &str, host: &str) -> Builder {
    browser_request_with_language(path, host, "en")
}

fn browser_request_with_language(path: &str, host: &str, locale: &str) -> Builder {
    let client = if locale == "pl" {
        [127, 0, 0, 2]
    } else {
        [127, 0, 0, 1]
    };
    Request::builder()
        .uri(path)
        .header(header::HOST, host)
        .header(header::ACCEPT, "text/html")
        .header(header::ACCEPT_LANGUAGE, locale)
        .extension(ConnectInfo(SocketAddr::from((client, 1234))))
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

fn form_action<'a>(html: &'a str, path: &str) -> TestResult<&'a str> {
    html.split("method=\"post\" action=\"")
        .skip(1)
        .filter_map(|form| form.split_once('"').map(|(action, _)| action))
        .find(|action| action.split('?').next() == Some(path))
        .ok_or_else(|| format!("missing form for {path}").into())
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
    apps: (&Router, &Router),
    host: &str,
    sign_in: &str,
    locale: &str,
    recovery_code: &str,
    destination: &str,
) -> TestResult<String> {
    let (login_app, challenge_app) = apps;
    let request = |path: &str| browser_request_with_language(path, host, locale);
    let login = format!("/{locale}/login");
    let challenge = format!("/{locale}/mfa/challenge");
    let response = login_app
        .clone()
        .oneshot(request(sign_in).body(Body::empty())?)
        .await?;
    let (cookie, csrf, html) = form_page(response).await?;
    let staff_title = if locale == "en" {
        "Admin panel sign-in"
    } else {
        "Logowanie do panelu administracyjnego"
    };
    if host == STAFF {
        assert_staff_layout(&html, staff_title);
    } else {
        let title = if locale == "en" {
            "Sign in"
        } else {
            "Zaloguj się"
        };
        assert!(html.contains(&format!("<title>{title} · Oteryn</title>")));
        assert!(html.contains("id=\"portal-navigation\""));
        assert!(html.contains("<footer"));
        assert!(html.contains(&format!("href=\"/{locale}/register\"")));
    }
    let action = form_action(&html, &login)?;
    if destination == format!("/{locale}/") {
        assert_eq!(action, login);
    }

    let post = |path: &str, cookie: &str, data: String| {
        request(path)
            .method(Method::POST)
            .header(header::COOKIE, cookie)
            .header(header::ORIGIN, format!("https://{host}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(data))
    };
    let response = login_app
        .clone()
        .oneshot(post(
            action,
            &cookie,
            format!("_csrf={csrf}&email=operator%40example.test&password=test+password"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let challenge_url = response.headers()[header::LOCATION].to_str()?;
    assert_eq!(challenge_url.split('?').next(), Some(challenge.as_str()));
    let pending_cookie = session_cookie(&response)?;
    assert_ne!(pending_cookie, cookie);
    let response = challenge_app
        .clone()
        .oneshot(
            request(challenge_url)
                .header(header::COOKIE, &pending_cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
    if host == STAFF {
        assert_staff_layout(&html, staff_title);
    } else {
        let title = if locale == "en" {
            "Account security"
        } else {
            "Bezpieczeństwo konta"
        };
        assert!(html.contains(&format!("<title>{title} · Oteryn</title>")));
        assert!(html.contains("id=\"portal-navigation\""));
    }
    let csrf = csrf_token(&html)?;
    let data = serde_urlencoded::to_string([("_csrf", csrf), ("code", recovery_code)])?;
    let response = challenge_app
        .clone()
        .oneshot(post(
            form_action(&html, &challenge)?,
            &pending_cookie,
            data,
        )?)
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

async fn seed_staff(pool: &PgPool) -> TestResult<(uuid::Uuid, Vec<String>)> {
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

    Ok((account, codes))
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
    let (_, codes) = seed_staff(pool).await?;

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
    let app = crate::mfa_http::configured(app, pool.clone(), None)?;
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
    let cookie = finish_mfa(
        (&app, &app),
        STAFF,
        location,
        "en",
        codes.next().ok_or("code")?,
        "/admin",
    )
    .await?;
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
    finish_mfa(
        (&app, &app),
        STAFF,
        location,
        "en",
        codes.next().ok_or("code")?,
        path,
    )
    .await?;
    for rejected in ["/en/news", "https://outside.example.test/admin"] {
        let query = serde_urlencoded::to_string([("next", rejected)])?;
        finish_mfa(
            (&app, &app),
            STAFF,
            &format!("/en/login?{query}"),
            "en",
            codes.next().ok_or("code")?,
            "/admin",
        )
        .await?;
    }
    finish_mfa(
        (&app, &app),
        PUBLIC,
        "/en/login?next=%2Fadmin",
        "en",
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

fn shared_host_router(pool: &PgPool) -> TestResult<Router> {
    let app = public_routes(pool.clone())
        .merge(oteryn_content::news::configured_router(pool.clone())?)
        .merge(oteryn_admin::web::configured_router(pool.clone())?)
        .merge(oteryn_admin::web::configured_guard(
            crate::credentials_http::staff_confirmation_routes(pool.clone()),
            pool.clone(),
            oteryn_admin::rbac::Permission::GrantRoles,
        )?)
        .merge(crate::login_http::configured_router(pool.clone()));
    let app = crate::mfa_http::configured(app, pool.clone(), None)?;
    let app = app.layer(middleware::from_fn_with_state(
        Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: SessionLayer::new(pool.clone()),
        },
        shell,
    ));
    let app = if let Some(dashboard) = oteryn_admin::web::configured_dashboard_link(pool.clone())? {
        app.layer(axum::Extension(dashboard))
    } else {
        app
    };
    configured(oteryn_web::secure_public(oteryn_web::register::configured(
        app,
    )))
}

fn cookie_hash(cookie: &str) -> TestResult<[u8; 32]> {
    let id = cookie
        .strip_prefix(COOKIE_NAME)
        .and_then(|suffix| suffix.strip_prefix('='))
        .ok_or("session cookie")?;
    Ok(Sha256::digest(id.as_bytes()).into())
}

#[tokio::test]
async fn postgres_shared_host_mfa_resumes_localized_role_confirmation() -> TestResult {
    const CHILD: &str = "SHARED_HOST_BROWSER_TEST_CHILD";
    const HOST: &str = "localhost:18443";
    let Ok(panel_flag) = std::env::var(CHILD) else {
        for (panel, mfa) in [("true", "true"), ("false", "true"), ("true", "false")] {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "staff_host::tests::postgres_shared_host_mfa_resumes_localized_role_confirmation",
                    "--exact",
                    "--nocapture",
                ])
                .env(CHILD, panel)
                .env("OTERYN_ADMIN_PANEL", panel)
                .env("OTERYN_ADMIN_HOST", HOST)
                .env("OTERYN_PUBLIC_ORIGIN", format!("https://{HOST}"))
                .env("OTERYN_ACCOUNT_LOGIN", "true")
                .env("OTERYN_ACCOUNT_MFA", mfa)
                .env("OTERYN_ACCOUNT_CREDENTIALS", "true")
                .env("OTERYN_MFA_KEY", "07".repeat(32))
                .status()?;
            assert!(result.success(), "admin panel: {panel}, MFA: {mfa}");
        }
        return Ok(());
    };
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    if !oteryn_identity::navigation::mfa_enabled() {
        let app = shared_host_router(pool)?;
        for lang in ["en", "pl"] {
            let login = format!("/{lang}/login");
            let target = format!("/{lang}/admin/roles/confirm");
            let query = serde_urlencoded::to_string([("next", target)])?;
            let response = app
                .clone()
                .oneshot(browser_request(&format!("{login}?{query}"), HOST).body(Body::empty())?)
                .await?;
            let (_, _, html) = form_page(response).await?;
            assert_eq!(form_action(&html, &login)?, login);
            assert!(!html.contains("/mfa/challenge"));
            for path in ["challenge", "email"] {
                let response = app
                    .clone()
                    .oneshot(
                        browser_request(&format!("/{lang}/mfa/{path}?{query}"), HOST)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
            }
        }
        db.close().await?;
        return Ok(());
    }
    let (account, codes) = seed_staff(pool).await?;
    let mut codes = codes.iter();
    let app = shared_host_router(pool)?;
    // Rebuild the router for the challenge requests against the same PostgreSQL session store.
    let challenge_app = shared_host_router(pool)?;
    let apps = (&app, &challenge_app);
    let stale = finish_mfa(
        apps,
        HOST,
        "/en/login",
        "en",
        codes.next().ok_or("code")?,
        "/en/",
    )
    .await?;
    let expired =
        sqlx::query("UPDATE web_sessions SET idle_expires_at=clock_timestamp() WHERE id_hash=$1")
            .bind(cookie_hash(&stale)?.as_slice())
            .execute(pool)
            .await?;
    assert_eq!(expired.rows_affected(), 1);
    for (locale, title) in [("en", "Confirm your password"), ("pl", "Potwierdź hasło")] {
        let path = format!("/{locale}/admin/roles/confirm");
        let target = format!("{path}?view=active");
        let response = app
            .clone()
            .oneshot(
                browser_request_with_language(&target, HOST, locale)
                    .header(header::COOKIE, &stale)
                    .body(Body::empty())?,
            )
            .await?;
        let query = serde_urlencoded::to_string([("next", &target)])?;
        let login = format!("/login?{query}");
        if panel_flag == "false" {
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert!(oteryn_admin::web::configured_dashboard_link(pool.clone())?.is_none());
            let cookie = finish_mfa(
                apps,
                HOST,
                &login,
                locale,
                codes.next().ok_or("code")?,
                &format!("/{locale}/"),
            )
            .await?;
            let response = app
                .clone()
                .oneshot(
                    browser_request_with_language("/admin/roles", HOST, locale)
                        .header(header::COOKIE, cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            continue;
        }
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], login);
        let cookie = finish_mfa(
            apps,
            HOST,
            &login,
            locale,
            codes.next().ok_or("code")?,
            &target,
        )
        .await?;

        let response = app
            .clone()
            .oneshot(
                browser_request_with_language(&target, HOST, locale)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
        assert!(html.contains(title));
        let confirm = |cookie: &str, csrf: &str| -> TestResult<_> {
            let form = serde_urlencoded::to_string([
                ("_csrf", csrf),
                ("current_password", "test password"),
            ])?;
            Ok(browser_request_with_language(&path, HOST, locale)
                .method(Method::POST)
                .header(header::COOKIE, cookie)
                .header(header::ORIGIN, format!("https://{HOST}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form))?)
        };
        let roles = app
            .clone()
            .oneshot(
                browser_request_with_language("/admin/roles", HOST, locale)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(roles.status(), StatusCode::OK);
        let roles_html =
            String::from_utf8(to_bytes(roles.into_body(), 256 * 1024).await?.to_vec())?;
        assert!(roles_html.contains(&format!("href=\"{path}\"")));
        let csrf = csrf_token(&html)?;
        let response = app.clone().oneshot(confirm(&cookie, "invalid")?).await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = app.clone().oneshot(confirm(&cookie, csrf)?).await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[header::LOCATION], "/admin/roles");
        let rotated = session_cookie(&response)?;
        assert_ne!(rotated, cookie);
        assert_eq!(
            oteryn_identity::credentials::sudo_account(pool, cookie_hash(&rotated)?.as_slice())
                .await?,
            Some(account),
        );
        let replay = app.clone().oneshot(confirm(&cookie, csrf)?).await?;
        assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    }

    for (locale, next) in [
        ("en", "https://outside.example.test/en/admin/roles/confirm"),
        ("pl", "/pl/admin/roles/%2e%2e/roles/confirm"),
    ] {
        let query = serde_urlencoded::to_string([("next", next)])?;
        finish_mfa(
            apps,
            HOST,
            &format!("/login?{query}"),
            locale,
            codes.next().ok_or("code")?,
            &format!("/{locale}/"),
        )
        .await?;
    }
    let confirmations: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM credential_security_events WHERE account_id=$1 AND kind='sudo_confirmed'",
    ).bind(account).fetch_one(pool).await?;
    assert_eq!(confirmations, if panel_flag == "true" { 2 } else { 0 });
    db.close().await?;
    Ok(())
}

#[test]
fn shared_staff_return_accepts_only_localized_role_confirmation() {
    for path in [
        "/en/admin/roles/confirm?view=active",
        "/pl/admin/roles/confirm",
    ] {
        assert_eq!(shared_return_path(path), Some(path));
    }
    for path in [
        "/admin",
        "/admin/roles",
        "/en/news",
        "/fr/admin/roles/confirm",
        "https://outside.example.test/en/admin/roles/confirm",
        "/pl/admin/roles/%2e%2e/roles/confirm",
    ] {
        assert_eq!(shared_return_path(path), None);
    }
}

#[derive(Clone, Copy)]
enum Interrupted {
    Password,
    Mfa,
    ExpiredChallenge,
}

#[tokio::test]
async fn postgres_role_confirmation_restarts_after_lost_password_response() -> TestResult {
    interrupted_role_confirmation(Interrupted::Password).await
}

#[tokio::test]
async fn postgres_role_confirmation_restarts_after_lost_mfa_response() -> TestResult {
    interrupted_role_confirmation(Interrupted::Mfa).await
}

#[tokio::test]
async fn postgres_role_confirmation_restarts_from_expired_challenge_and_email() -> TestResult {
    interrupted_role_confirmation(Interrupted::ExpiredChallenge).await
}

async fn interrupted_role_confirmation(interrupted: Interrupted) -> TestResult {
    const CHILD: &str = "INTERRUPTED_STAFF_LOGIN_TEST_HOST";
    let Ok(host) = std::env::var(CHILD) else {
        let test = match interrupted {
            Interrupted::Password => {
                "postgres_role_confirmation_restarts_after_lost_password_response"
            }
            Interrupted::Mfa => "postgres_role_confirmation_restarts_after_lost_mfa_response",
            Interrupted::ExpiredChallenge => {
                "postgres_role_confirmation_restarts_from_expired_challenge_and_email"
            }
        };
        for (host, public) in [(STAFF, PUBLIC), (PUBLIC, PUBLIC)] {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args([
                    &format!("staff_host::tests::{test}"),
                    "--exact",
                    "--nocapture",
                ])
                .env(CHILD, host)
                .env("OTERYN_ADMIN_PANEL", "true")
                .env("OTERYN_ADMIN_HOST", host)
                .env("OTERYN_PUBLIC_ORIGIN", format!("https://{public}"))
                .env("OTERYN_ACCOUNT_LOGIN", "true")
                .env("OTERYN_ACCOUNT_MFA", "true")
                .env("OTERYN_ACCOUNT_CREDENTIALS", "true")
                .env("OTERYN_MFA_KEY", "07".repeat(32))
                .status()?;
            assert!(result.success(), "{test}: {host}");
        }
        return Ok(());
    };

    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let (account, codes) = seed_staff(pool).await?;
    let mut codes = codes.iter();
    // Both instances share only PostgreSQL. Retrying can reach a restarted process.
    let app = shared_host_router(pool)?;
    let restarted = shared_host_router(pool)?;
    for locale in ["en", "pl"] {
        let request = |path: &str| browser_request_with_language(path, &host, locale);
        let post = |path: &str, cookie: &str, fields: &[(&str, &str)]| -> TestResult<_> {
            Ok(request(path)
                .method(Method::POST)
                .header(header::COOKIE, cookie)
                .header(header::ORIGIN, format!("https://{host}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(serde_urlencoded::to_string(fields)?))?)
        };
        let confirm = format!("/{locale}/admin/roles/confirm");
        let target = format!("{confirm}?view=active&source=roles");
        let query = serde_urlencoded::to_string([("next", &target)])?;
        let login = format!("/{locale}/login");
        let retry_url = format!("{login}?{query}");
        let challenge = format!("/{locale}/mfa/challenge");
        let challenge_url = format!("{challenge}?{query}");

        if matches!(interrupted, Interrupted::ExpiredChallenge) {
            let verifier =
                oteryn_identity::abuse::turnstile::Verifier::from_lookup(|key| match key {
                    "OTERYN_TURNSTILE_ENABLED" => Some("true".to_owned()),
                    "OTERYN_TURNSTILE_SITE_KEY" => Some("test-site-key".to_owned()),
                    "OTERYN_TURNSTILE_SECRET_KEY" => Some("test-secret-key".to_owned()),
                    "OTERYN_PUBLIC_ORIGIN" => Some(format!("https://{host}")),
                    _ => None,
                })?
                .ok_or("missing Turnstile verifier")?;
            let alias = format!("/{locale}/mfa/login?{query}");
            let response = app
                .clone()
                .layer(axum::Extension(verifier))
                .oneshot(request(&alias).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
            assert_eq!(response.headers()[header::LOCATION], retry_url);
        }

        let guarded = app
            .clone()
            .oneshot(request(&target).body(Body::empty())?)
            .await?;
        assert_eq!(guarded.status(), StatusCode::SEE_OTHER);
        let entry = guarded.headers()[header::LOCATION].to_str()?;
        let page = app
            .clone()
            .oneshot(request(entry).body(Body::empty())?)
            .await?;
        let (anonymous, csrf, html) = form_page(page).await?;
        let action = form_action(&html, &login)?;
        let credentials = [
            ("_csrf", csrf.as_str()),
            ("email", "operator@example.test"),
            ("password", "test password"),
        ];
        if matches!(interrupted, Interrupted::Password) {
            let mut wrong_password = credentials;
            wrong_password[2].1 = "wrong password";
            let denied = app
                .clone()
                .oneshot(post(action, &anonymous, &wrong_password)?)
                .await?;
            assert_eq!(denied.status(), StatusCode::FOUND);
            assert_eq!(denied.headers()[header::LOCATION], retry_url);
        }
        let pending = app
            .clone()
            .oneshot(post(action, &anonymous, &credentials)?)
            .await?;
        assert_eq!(pending.status(), StatusCode::FOUND);

        let (stale_cookie, replay, reopen) = if matches!(interrupted, Interrupted::Password) {
            // Drop the challenge response, including both the cookie and Location.
            drop(pending);
            (
                anonymous.clone(),
                post(action, &anonymous, &credentials)?,
                action.to_owned(),
            )
        } else {
            let location = pending.headers()[header::LOCATION].to_str()?;
            let cookie = session_cookie(&pending)?;
            // Open the legacy bare challenge URL with the still-live session.
            let page = restarted
                .clone()
                .oneshot(
                    request(&challenge)
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(page.status(), StatusCode::OK);
            let body = String::from_utf8(to_bytes(page.into_body(), 128 * 1024).await?.to_vec())?;
            let action = form_action(&body, &challenge)?;
            let challenge_csrf = csrf_token(&body)?;
            match interrupted {
                Interrupted::Mfa => {
                    let code = codes.next().ok_or("first recovery code")?;
                    let fields = [("_csrf", challenge_csrf), ("code", code)];
                    let invalid = restarted
                        .clone()
                        .oneshot(post(
                            action,
                            &cookie,
                            &[("_csrf", challenge_csrf), ("code", "invalid")],
                        )?)
                        .await?;
                    assert_eq!(invalid.status(), StatusCode::FOUND);
                    assert_eq!(invalid.headers()[header::LOCATION], challenge_url);
                    let (first, second) = tokio::join!(
                        app.clone().oneshot(post(action, &cookie, &fields)?),
                        restarted.clone().oneshot(post(action, &cookie, &fields)?),
                    );
                    let (mut committed, mut duplicate) = (first?, second?);
                    if committed
                        .headers()
                        .get(header::LOCATION)
                        .is_none_or(|path| path != target.as_str())
                    {
                        std::mem::swap(&mut committed, &mut duplicate);
                    }
                    assert_eq!(committed.headers()[header::LOCATION], target);
                    assert_ne!(
                        duplicate.headers().get(header::LOCATION),
                        committed.headers().get(header::LOCATION)
                    );
                    assert!(!duplicate.headers().contains_key(header::SET_COOKIE));
                    let authenticated = session_cookie(&committed)?;
                    let stored: Option<uuid::Uuid> =
                        sqlx::query_scalar("SELECT account_id FROM web_sessions WHERE id_hash=$1")
                            .bind(cookie_hash(&authenticated)?.as_slice())
                            .fetch_one(pool)
                            .await?;
                    assert_eq!(stored, Some(account));
                    // Drop the authenticated response and try the same form with the old cookie.
                    drop(committed);
                    (
                        cookie.clone(),
                        post(action, &cookie, &fields)?,
                        action.to_owned(),
                    )
                }
                Interrupted::ExpiredChallenge => {
                    let expired = sqlx::query(
                        "UPDATE account_mfa_tokens SET expires_at=clock_timestamp()
                         WHERE account_id=$1 AND purpose='challenge'",
                    )
                    .bind(account)
                    .execute(pool)
                    .await?;
                    assert!(expired.rows_affected() > 0);
                    let email_path = format!("/{locale}/mfa/email");
                    let email_action = form_action(&body, &email_path)?;
                    for path in [action, email_action] {
                        let response = restarted
                            .clone()
                            .oneshot(post(path, &cookie, &[("_csrf", challenge_csrf)])?)
                            .await?;
                        assert_eq!(response.status(), StatusCode::FOUND);
                        assert_eq!(response.headers()[header::LOCATION], retry_url);
                    }
                    // The originally issued challenge URL also survives expiry.
                    assert_eq!(location, challenge_url);
                    (
                        cookie.clone(),
                        post(email_action, &cookie, &[("_csrf", "invalid")])?,
                        location.to_owned(),
                    )
                }
                Interrupted::Password => unreachable!(),
            }
        };

        let refused = restarted.clone().oneshot(replay).await?;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert!(!refused.headers().contains_key(header::SET_COOKIE));
        let refusal = String::from_utf8(to_bytes(refused.into_body(), 128 * 1024).await?.to_vec())?;
        let restart_link = if locale == "en" {
            "Start sign-in again"
        } else {
            "Rozpocznij logowanie ponownie"
        };
        assert!(refusal.contains(&format!("href=\"{retry_url}\">{restart_link}</a>")));
        assert!(!refusal.contains("name=\"_csrf\""));
        if matches!(interrupted, Interrupted::Password) {
            let forged = format!("{login}?next=https%3A%2F%2Foutside.example.test%2Fadmin");
            let refused = restarted
                .clone()
                .oneshot(post(&forged, &stale_cookie, &credentials)?)
                .await?;
            assert_eq!(refused.status(), StatusCode::FORBIDDEN);
            assert!(!refused.headers().contains_key(header::LOCATION));
            let body = to_bytes(refused.into_body(), 128 * 1024).await?;
            assert!(!std::str::from_utf8(&body)?.contains("outside.example.test"));
        }

        let opened = restarted
            .clone()
            .oneshot(
                request(&reopen)
                    .header(header::COOKIE, &stale_cookie)
                    .body(Body::empty())?,
            )
            .await?;
        if matches!(interrupted, Interrupted::Password) {
            let (fresh, fresh_csrf, html) = form_page(opened).await?;
            assert_ne!(fresh, stale_cookie);
            assert_ne!(fresh_csrf, csrf);
            assert_eq!(form_action(&html, &login)?, retry_url);
        } else {
            assert_eq!(opened.status(), StatusCode::FOUND);
            assert_eq!(opened.headers()[header::LOCATION], retry_url);
        }

        let cookie = finish_mfa(
            (&restarted, &app),
            &host,
            &retry_url,
            locale,
            codes.next().ok_or("fresh recovery code")?,
            &target,
        )
        .await?;
        let confirmation = app
            .clone()
            .oneshot(
                request(&target)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(confirmation.status(), StatusCode::OK);
        let html = String::from_utf8(
            to_bytes(confirmation.into_body(), 128 * 1024)
                .await?
                .to_vec(),
        )?;
        let confirmed = app
            .clone()
            .oneshot(post(
                &confirm,
                &cookie,
                &[
                    ("_csrf", csrf_token(&html)?),
                    ("current_password", "test password"),
                ],
            )?)
            .await?;
        assert_eq!(confirmed.status(), StatusCode::FOUND);
        assert_eq!(confirmed.headers()[header::LOCATION], "/admin/roles");
        assert_eq!(
            oteryn_identity::credentials::sudo_account(
                pool,
                cookie_hash(&session_cookie(&confirmed)?)?.as_slice(),
            )
            .await?,
            Some(account),
        );
        if locale == "pl" && matches!(interrupted, Interrupted::Mfa) {
            sqlx::query(
                "UPDATE account_roles SET role_id=(SELECT id FROM roles WHERE key='support')
                 WHERE account_id=$1",
            )
            .bind(account)
            .execute(pool)
            .await?;
            let denied = app
                .clone()
                .oneshot(
                    request(&target)
                        .header(header::COOKIE, session_cookie(&confirmed)?)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        }
    }
    db.close().await?;
    Ok(())
}
