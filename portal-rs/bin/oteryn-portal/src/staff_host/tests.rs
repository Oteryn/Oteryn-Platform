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

mod continuations;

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
    Request::builder()
        .uri(path)
        .header(header::HOST, host)
        .header(header::ACCEPT, "text/html")
        .header(header::ACCEPT_LANGUAGE, locale)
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
    apps: (&Router, &Router),
    host: &str,
    sign_in: &str,
    locale: &str,
    recovery_code: &str,
    destination: &str,
) -> TestResult<String> {
    let (login_app, challenge_app) = apps;
    let request = |path: &str| browser_request_with_language(path, host, locale);
    let challenge = format!("/{locale}/mfa/challenge");
    let response = login_app
        .clone()
        .oneshot(request(sign_in).body(Body::empty())?)
        .await?;
    let (cookie, csrf, html) = form_page(response).await?;
    let login = login_action(&html)?;
    if host == STAFF {
        assert_staff_layout(&html, "Admin panel sign-in");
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
            login,
            &cookie,
            format!("_csrf={csrf}&email=operator%40example.test&password=test+password"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], challenge);
    let pending_cookie = session_cookie(&response)?;
    assert_ne!(pending_cookie, cookie);
    let response = challenge_app
        .clone()
        .oneshot(
            request(&challenge)
                .header(header::COOKIE, &pending_cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
    if host == STAFF {
        assert_staff_layout(&html, "Admin panel sign-in");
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
        .oneshot(post(&challenge, &pending_cookie, data)?)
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

fn login_action(html: &str) -> TestResult<&str> {
    Ok(html
        .split_once("<form class=\"op-stack\" method=\"post\" action=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .ok_or("missing login form")?
        .0)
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
    let invite_key = oteryn_identity::reset::DeliveryKey::parse(&"31".repeat(32));
    let app = public_routes(pool.clone())
        .merge(oteryn_content::news::configured_router(pool.clone())?)
        .merge(oteryn_admin::web::configured_router(pool.clone())?)
        .merge(oteryn_admin::web::configured_guard(
            crate::credentials_http::staff_confirmation_routes(pool.clone()),
            pool.clone(),
            oteryn_admin::rbac::Permission::GrantRoles,
        )?)
        .merge(oteryn_admin::staff_invites::router(
            pool.clone(),
            invite_key,
        )?)
        .merge(crate::coin_purchases::configured_router(pool.clone()))
        .merge(crate::passkeys_http::configured_router(pool.clone())?)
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
    let app = configured(oteryn_web::secure_public(oteryn_web::register::configured(
        app,
    )))?;
    Ok(crate::with_proxy_policy(
        app,
        pool.clone(),
        oteryn_web::ratelimit::TrustedProxies::configured()?,
    ))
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
        for enabled in ["true", "false"] {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "staff_host::tests::postgres_shared_host_mfa_resumes_localized_role_confirmation",
                    "--exact",
                    "--nocapture",
                ])
                .env(CHILD, enabled)
                .env("OTERYN_ADMIN_PANEL", enabled)
                .env("OTERYN_ADMIN_HOST", HOST)
                .env("OTERYN_PUBLIC_ORIGIN", format!("https://{HOST}"))
                .env("OTERYN_ACCOUNT_LOGIN", "true")
                .env("OTERYN_ACCOUNT_MFA", "true")
                .env("OTERYN_ACCOUNT_CREDENTIALS", "true")
                .env("OTERYN_MFA_KEY", "07".repeat(32))
                .status()?;
            assert!(result.success(), "admin panel enabled: {enabled}");
        }
        return Ok(());
    };
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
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
