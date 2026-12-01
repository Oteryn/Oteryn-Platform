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

async fn seed_operator(pool: &PgPool) -> TestResult<uuid::Uuid> {
    Ok(sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('operator@example.test',$1,'active','en',now()) RETURNING id",
    )
    .bind(oteryn_identity::password::hash("test password")?)
    .fetch_one(pool).await?)
}

async fn seed_staff(pool: &PgPool) -> TestResult<(uuid::Uuid, Vec<String>)> {
    let account = seed_operator(pool).await?;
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
        .merge(oteryn_admin::staff_invites::router(pool.clone(), None)?)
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

fn login_action(html: &str) -> TestResult<&str> {
    html.split_once("method=\"post\" action=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(action, _)| action)
        .ok_or_else(|| "missing login form action".into())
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
fn staff_login_destinations_validate_on_get_and_post() -> TestResult {
    for method in [Method::GET, Method::HEAD, Method::POST] {
        for (path, accepted) in [
            ("/en/admin/roles/confirm?view=active", true),
            ("/pl/admin/roles/confirm", true),
            ("/admin", true),
            ("/admin/roles?lang=pl&after=cursor", true),
            ("/admin/roles/invitations", true),
            ("/admin/staff-invites", true),
            ("/en/news", false),
            ("/fr/admin/roles/confirm", false),
            ("https://outside.example.test/en/admin/roles/confirm", false),
            ("/pl/admin/roles/%2e%2e/roles/confirm", false),
        ] {
            let query = serde_urlencoded::to_string([("next", path)])?;
            let request = Request::builder()
                .method(method.clone())
                .uri(format!("/en/mfa/login?{query}"))
                .body(Body::empty())?;
            assert_eq!(
                login_destination(&request).as_deref(),
                accepted.then_some(path)
            );
        }
    }
    Ok(())
}

const SHARED: &str = "localhost:18443";

fn staff_test_child(test: &str, host: &str, panel: bool, mfa: bool) -> TestResult<bool> {
    const CHILD: &str = "STAFF_DESTINATION_TEST_CHILD";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        return Ok(true);
    }
    let public = if host == STAFF { PUBLIC } else { host };
    let result = std::process::Command::new(std::env::current_exe()?)
        .arg(format!("staff_host::tests::{test}"))
        .args(["--exact", "--nocapture"])
        .env(CHILD, test)
        .env("OTERYN_ADMIN_PANEL", panel.to_string())
        .env("OTERYN_ADMIN_HOST", host)
        .env("OTERYN_PUBLIC_ORIGIN", format!("https://{public}"))
        .env("OTERYN_ACCOUNT_LOGIN", "true")
        .env("OTERYN_ACCOUNT_MFA", mfa.to_string())
        .env("OTERYN_ACCOUNT_CREDENTIALS", "true")
        .env("OTERYN_MFA_KEY", "07".repeat(32))
        .status()?;
    assert!(result.success(), "{test}, panel enabled: {panel}");
    Ok(false)
}

fn login_url(locale: &str, destination: &str) -> TestResult<String> {
    let query = serde_urlencoded::to_string([("next", destination)])?;
    Ok(format!("/{locale}/login?{query}"))
}

async fn open_login(
    app: &Router,
    host: &str,
    path: &str,
    cookie: Option<&str>,
) -> TestResult<(String, String, String)> {
    let mut request = browser_request(path, host);
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    let response = app.clone().oneshot(request.body(Body::empty())?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = match cookie {
        Some(cookie) => cookie.to_owned(),
        None => session_cookie(&response)?,
    };
    let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
    Ok((
        cookie,
        csrf_token(&html)?.to_owned(),
        login_action(&html)?.to_owned(),
    ))
}

fn post_form(
    host: &str,
    path: &str,
    cookie: &str,
    fields: &[(&str, &str)],
) -> TestResult<Request<Body>> {
    Ok(browser_request(path, host)
        .method(Method::POST)
        .header(header::COOKIE, cookie)
        .header(header::ORIGIN, format!("https://{host}"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(serde_urlencoded::to_string(fields)?))?)
}

fn password_post(
    host: &str,
    form: &(String, String, String),
    password: &str,
    proof: &str,
) -> TestResult<Request<Body>> {
    let (cookie, csrf, action) = form;
    post_form(
        host,
        action,
        cookie,
        &[
            ("_csrf", csrf),
            ("email", "operator@example.test"),
            ("password", password),
            ("cf-turnstile-response", proof),
        ],
    )
}

async fn challenge_csrf(app: &Router, path: &str, cookie: &str) -> TestResult<String> {
    let response = app
        .clone()
        .oneshot(
            browser_request(path, SHARED)
                .header(header::COOKIE, cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
    Ok(csrf_token(&html)?.to_owned())
}

#[tokio::test]
async fn postgres_pending_staff_mfa_keeps_destination_after_another_login_get() -> TestResult {
    if !staff_test_child(
        "postgres_pending_staff_mfa_keeps_destination_after_another_login_get",
        SHARED,
        true,
        true,
    )? {
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (account, codes) = seed_staff(&db.pool).await?;
    let app = shared_host_router(&db.pool)?;
    let destination = "/en/admin/roles/confirm?view=active";
    let other = "/pl/admin/roles/confirm?view=pending";
    let sign_in = login_url("en", destination)?;
    let form = open_login(&app, SHARED, &sign_in, None).await?;
    let bad = app
        .clone()
        .oneshot(password_post(SHARED, &form, "wrong password", "")?)
        .await?;
    assert_eq!(bad.status(), StatusCode::FOUND);
    // Follow the refusal and submit the credentials again using the rendered action.
    let retry_path = bad.headers()[header::LOCATION].to_str()?;
    let retry = open_login(&app, SHARED, retry_path, Some(&form.0)).await?;
    let response = app
        .clone()
        .oneshot(password_post(SHARED, &retry, "test password", "")?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let challenge = response.headers()[header::LOCATION].to_str()?;
    assert_eq!(challenge, "/en/mfa/challenge");
    let cookie = session_cookie(&response)?;
    let other_login = login_url("pl", other)?;
    open_login(&app, SHARED, &other_login, Some(&cookie)).await?;
    drop(app);

    let app = shared_host_router(&db.pool)?;
    let csrf = challenge_csrf(&app, challenge, &cookie).await?;
    let submit = |code: &str, csrf: &str| {
        post_form(
            SHARED,
            challenge,
            &cookie,
            &[("_csrf", csrf), ("code", code)],
        )
    };
    let invalid = app.clone().oneshot(submit("wrong code", &csrf)?).await?;
    assert_eq!(invalid.status(), StatusCode::FOUND);
    assert_eq!(invalid.headers()[header::LOCATION], challenge);
    let csrf_refusal = app.clone().oneshot(submit(&codes[0], "invalid")?).await?;
    assert_eq!(csrf_refusal.status(), StatusCode::FORBIDDEN);
    let success = app.clone().oneshot(submit(&codes[0], &csrf)?).await?;
    assert_eq!(success.status(), StatusCode::FOUND);
    assert_eq!(success.headers()[header::LOCATION], destination);
    assert_eq!(retry_path, sign_in);
    let authenticated = session_cookie(&success)?;
    let stored: (uuid::Uuid, Option<String>) = sqlx::query_as(
        "SELECT account_id,data->>'identity.staff_return' FROM web_sessions WHERE id_hash=$1",
    )
    .bind(cookie_hash(&authenticated)?.as_slice())
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(stored, (account, None));
    let replay = app.clone().oneshot(submit(&codes[0], &csrf)?).await?;
    assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    assert!(session_cookie(&replay).is_err());

    // Existing pending rows use the same session data and still complete.
    let form = open_login(&app, SHARED, &other_login, None).await?;
    let response = app
        .clone()
        .oneshot(password_post(SHARED, &form, "test password", "")?)
        .await?;
    let path = response.headers()[header::LOCATION].to_str()?;
    let cookie = session_cookie(&response)?;
    let updated = sqlx::query(
        "UPDATE web_sessions SET data=jsonb_build_object(
            'mfa_pending', data->'mfa_pending', 'identity.staff_return', $2::text
         ) WHERE id_hash=$1",
    )
    .bind(cookie_hash(&cookie)?.as_slice())
    .bind(other)
    .execute(&db.pool)
    .await?;
    assert_eq!(updated.rows_affected(), 1);
    let csrf = challenge_csrf(&app, path, &cookie).await?;
    let success = app
        .clone()
        .oneshot(post_form(
            SHARED,
            path,
            &cookie,
            &[("_csrf", &csrf), ("code", &codes[1])],
        )?)
        .await?;
    assert_eq!(success.status(), StatusCode::FOUND);
    assert_eq!(success.headers()[header::LOCATION], other);

    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_expired_staff_challenge_restarts_at_the_original_login() -> TestResult {
    if !staff_test_child(
        "postgres_expired_staff_challenge_restarts_at_the_original_login",
        SHARED,
        true,
        true,
    )? {
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (account, codes) = seed_staff(&db.pool).await?;
    let app = shared_host_router(&db.pool)?;
    let destination = "/pl/admin/roles/confirm?view=active";
    let sign_in = login_url("pl", destination)?;
    let login = open_login(&app, SHARED, &sign_in, None).await?;
    let response = app
        .clone()
        .oneshot(password_post(SHARED, &login, "test password", "")?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let cookie = session_cookie(&response)?;
    let challenge = "/pl/mfa/challenge";
    let csrf = challenge_csrf(&app, challenge, &cookie).await?;
    let expired = sqlx::query(
        "UPDATE account_mfa_tokens SET expires_at=clock_timestamp()
         WHERE purpose='challenge' AND account_id=$1",
    )
    .bind(account)
    .execute(&db.pool)
    .await?;
    assert_eq!(expired.rows_affected(), 1);
    for request in [
        browser_request(challenge, SHARED)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())?,
        post_form(
            SHARED,
            challenge,
            &cookie,
            &[("_csrf", &csrf), ("code", &codes[0])],
        )?,
        post_form(SHARED, "/pl/mfa/email", &cookie, &[("_csrf", &csrf)])?,
    ] {
        let expired = app.clone().oneshot(request).await?;
        assert_eq!(expired.status(), StatusCode::FOUND);
        assert_eq!(expired.headers()[header::LOCATION], sign_in);
        assert!(session_cookie(&expired).is_err());
    }
    finish_mfa((&app, &app), SHARED, &sign_in, "pl", &codes[0], destination).await?;
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_parallel_staff_password_posts_keep_each_forms_destination() -> TestResult {
    if !staff_test_child(
        "postgres_parallel_staff_password_posts_keep_each_forms_destination",
        SHARED,
        true,
        true,
    )? {
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (_, codes) = seed_staff(&db.pool).await?;
    let app = shared_host_router(&db.pool)?;
    let arrived = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let server = {
        let arrived = arrived.clone();
        let release = release.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}/verify", listener.local_addr()?);
        let app = Router::new().route(
            "/verify",
            axum::routing::post(move |body: String| {
                let arrived = arrived.clone();
                let release = release.clone();
                async move {
                    if body.contains("response=second") {
                        arrived.notify_one();
                        release.notified().await;
                    }
                    axum::Json(serde_json::json!({"success":true, "hostname":"localhost"}))
                }
            }),
        );
        (
            endpoint,
            tokio::spawn(async move { axum::serve(listener, app).await }),
        )
    };
    let verifier = oteryn_identity::abuse::turnstile::Verifier::from_lookup(|key| match key {
        "OTERYN_TURNSTILE_ENABLED" => Some("true".to_owned()),
        "OTERYN_TURNSTILE_SITE_KEY" => Some("fixture-site-key".to_owned()),
        "OTERYN_TURNSTILE_SECRET_KEY" => Some("fixture-verifier-key".to_owned()),
        "OTERYN_TURNSTILE_VERIFY_URL" => Some(server.0.clone()),
        "OTERYN_PUBLIC_ORIGIN" => Some(format!("https://{SHARED}")),
        _ => None,
    })?
    .ok_or("missing verifier")?;
    let app = app.layer(axum::Extension(verifier)).layer(axum::Extension(
        oteryn_web::ratelimit::RateLimiter::new(db.pool.clone()),
    ));
    let en = "/en/admin/roles/confirm?view=active";
    let pl = "/pl/admin/roles/confirm?view=pending";
    let first = open_login(&app, SHARED, &login_url("en", en)?, None).await?;
    let second = open_login(&app, SHARED, &login_url("pl", pl)?, Some(&first.0)).await?;
    let rejected = app
        .clone()
        .oneshot(password_post(SHARED, &second, "test password", "")?)
        .await?;
    assert_eq!(rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let html = String::from_utf8(to_bytes(rejected.into_body(), 128 * 1024).await?.to_vec())?;
    let rejected_action = login_action(&html)?.to_owned();

    // Both requests pass the real CSRF middleware. The verifier delays the second
    // request until the first password POST has deleted the original session.
    let second_post = password_post(SHARED, &second, "test password", "second")?;
    let second = tokio::spawn(app.clone().oneshot(second_post));
    tokio::time::timeout(std::time::Duration::from_secs(3), arrived.notified()).await?;
    let first = app
        .clone()
        .oneshot(password_post(SHARED, &first, "test password", "first")?)
        .await?;
    release.notify_one();
    let second = second.await??;
    server.1.abort();

    let complete = shared_host_router(&db.pool)?;
    for (login, locale, code, target) in [
        (&second, "pl", &codes[0], pl),
        (&first, "en", &codes[1], en),
    ] {
        let path = format!("/{locale}/mfa/challenge");
        assert_eq!(login.status(), StatusCode::FOUND);
        assert_eq!(login.headers()[header::LOCATION], path);
        let cookie = session_cookie(login)?;
        let csrf = challenge_csrf(&complete, &path, &cookie).await?;
        let success = complete
            .clone()
            .oneshot(post_form(
                SHARED,
                &path,
                &cookie,
                &[("_csrf", &csrf), ("code", code)],
            )?)
            .await?;
        assert_eq!(success.status(), StatusCode::FOUND);
        assert_eq!(success.headers()[header::LOCATION], target);
    }
    assert_eq!(rejected_action, login_url("pl", pl)?);
    let alias = login_url("pl", pl)?.replacen("/pl/login", "/pl/mfa/login", 1);
    let redirect = app
        .oneshot(browser_request(&alias, SHARED).body(Body::empty())?)
        .await?;
    assert_eq!(redirect.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(redirect.headers()[header::LOCATION], login_url("pl", pl)?);
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_shared_staff_guards_restore_panel_and_invitation_queries() -> TestResult {
    const TEST: &str = "postgres_shared_staff_guards_restore_panel_and_invitation_queries";
    if std::env::var("STAFF_DESTINATION_TEST_CHILD").as_deref() != Ok(TEST) {
        staff_test_child(TEST, SHARED, true, true)?;
        staff_test_child(TEST, SHARED, false, true)?;
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (account, codes) = seed_staff(&db.pool).await?;
    let app = shared_host_router(&db.pool)?;
    let enabled = PanelConfig::configured()?.admin_panel;

    let inviter: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('inviter@example.test','fixture','active','en',now()) RETURNING id",
    )
    .fetch_one(&db.pool)
    .await?;
    let approval = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO staff_invites
           (id,email,role_ids,invited_by,token_hash,locale,created_at,expires_at,requires_approval)
         SELECT $1,'candidate@example.test',ARRAY[id],$2,$3,'pl',now(),now()+interval '1 day',true
         FROM roles WHERE key='platform_admin'",
    )
    .bind(approval)
    .bind(inviter)
    .bind(&[5u8; 32][..])
    .execute(&db.pool)
    .await?;
    let targets = [
        ("/admin".to_owned(), "en"),
        (format!("/admin/roles?lang=pl&after={account}"), "pl"),
        ("/admin/roles/invitations?result=created".to_owned(), "en"),
        (
            format!("/admin/staff-invites?approval={approval}&lang=pl"),
            "pl",
        ),
    ];

    let stale = finish_mfa((&app, &app), SHARED, "/en/login", "en", &codes[0], "/en/").await?;
    sqlx::query("UPDATE web_sessions SET idle_expires_at=clock_timestamp() WHERE id_hash=$1")
        .bind(cookie_hash(&stale)?.as_slice())
        .execute(&db.pool)
        .await?;
    if !enabled {
        assert!(oteryn_admin::web::configured_dashboard_link(db.pool.clone())?.is_none());
    }
    for ((target, locale), code) in targets.iter().zip(&codes[1..]) {
        let response = app
            .clone()
            .oneshot(
                browser_request_with_language(target, SHARED, locale)
                    .header(header::COOKIE, &stale)
                    .body(Body::empty())?,
            )
            .await?;
        let login = if enabled {
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            let location = response.headers()[header::LOCATION].to_str()?.to_owned();
            let query = serde_urlencoded::to_string([("next", target)])?;
            assert_eq!(location, format!("/login?{query}"));
            location
        } else {
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            login_url(locale, target)?
        };
        let home = format!("/{locale}/");
        let cookie = finish_mfa(
            (&app, &app),
            SHARED,
            &login,
            locale,
            code,
            if enabled { target } else { &home },
        )
        .await?;
        let landing = app
            .clone()
            .oneshot(
                browser_request_with_language(target, SHARED, locale)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        if enabled {
            assert_eq!(landing.status(), StatusCode::OK, "{target}");
            if target.starts_with("/admin/staff-invites") {
                let html =
                    String::from_utf8(to_bytes(landing.into_body(), 128 * 1024).await?.to_vec())?;
                assert!(html.contains("candidate@example.test"));
                let wrong = format!("/admin/staff-invites?approval={}", uuid::Uuid::now_v7());
                let refused = app
                    .clone()
                    .oneshot(
                        browser_request(&wrong, SHARED)
                            .header(header::COOKIE, &cookie)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(refused.status(), StatusCode::FORBIDDEN);
                sqlx::query(
                    "UPDATE account_roles SET role_id=(SELECT id FROM roles WHERE key='support')
                     WHERE account_id=$1",
                )
                .bind(account)
                .execute(&db.pool)
                .await?;
                let dashboard = app
                    .clone()
                    .oneshot(
                        browser_request("/admin", SHARED)
                            .header(header::COOKIE, &cookie)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(dashboard.status(), StatusCode::OK);
                let refused = app
                    .clone()
                    .oneshot(
                        browser_request(target, SHARED)
                            .header(header::COOKIE, &cookie)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(refused.status(), StatusCode::FORBIDDEN);
            }
        } else {
            assert_eq!(landing.status(), StatusCode::NOT_FOUND, "{target}");
        }
    }
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_dedicated_password_retries_keep_the_forms_destination_without_mfa() -> TestResult
{
    if !staff_test_child(
        "postgres_dedicated_password_retries_keep_the_forms_destination_without_mfa",
        STAFF,
        true,
        false,
    )? {
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let account = seed_operator(&db.pool).await?;
    let app = shared_host_router(&db.pool)?;
    let en = "/admin/roles?lang=en";
    let pl = "/admin/roles?lang=pl";
    let sign_in = login_url("en", en)?;
    let form = open_login(&app, STAFF, &sign_in, None).await?;
    open_login(&app, STAFF, &login_url("pl", pl)?, Some(&form.0)).await?;
    let invalid = app
        .clone()
        .oneshot(password_post(STAFF, &form, "wrong password", "")?)
        .await?;
    assert_eq!(invalid.status(), StatusCode::FOUND);
    let retry_path = invalid.headers()[header::LOCATION].to_str()?;
    let retry = open_login(&app, STAFF, retry_path, Some(&form.0)).await?;
    let success = app
        .clone()
        .oneshot(password_post(STAFF, &retry, "test password", "")?)
        .await?;
    assert_eq!(success.status(), StatusCode::SEE_OTHER);
    assert_eq!(success.headers()[header::LOCATION], en);
    assert_eq!(retry_path, sign_in);
    let cookie = session_cookie(&success)?;
    let signed_in: uuid::Uuid =
        sqlx::query_scalar("SELECT account_id FROM web_sessions WHERE id_hash=$1")
            .bind(cookie_hash(&cookie)?.as_slice())
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(signed_in, account);
    let refused = app
        .oneshot(
            browser_request(en, STAFF)
                .header(header::COOKIE, cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_trusted_staff_sign_in_uses_the_submitted_destination() -> TestResult {
    if !staff_test_child(
        "postgres_trusted_staff_sign_in_uses_the_submitted_destination",
        SHARED,
        true,
        true,
    )? {
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (account, codes) = seed_staff(&db.pool).await?;
    let app = shared_host_router(&db.pool)?;
    let first = open_login(&app, SHARED, "/en/login", None).await?;
    let pending = app
        .clone()
        .oneshot(password_post(SHARED, &first, "test password", "")?)
        .await?;
    let path = "/en/mfa/challenge";
    assert_eq!(pending.headers()[header::LOCATION], path);
    let cookie = session_cookie(&pending)?;
    let csrf = challenge_csrf(&app, path, &cookie).await?;
    let login = app
        .clone()
        .oneshot(post_form(
            SHARED,
            path,
            &cookie,
            &[("_csrf", &csrf), ("code", &codes[0]), ("remember", "yes")],
        )?)
        .await?;
    assert_eq!(login.status(), StatusCode::FOUND);
    let trusted = login
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.split_once(';'))
        .map(|(pair, _)| pair)
        .find(|pair| pair.starts_with("__Host-oteryn_mfa_device="))
        .ok_or("missing trusted cookie")?;

    let en = "/en/admin/roles/confirm?view=active";
    let pl = "/pl/admin/roles/confirm?view=pending";
    let form = open_login(&app, SHARED, &login_url("en", en)?, None).await?;
    open_login(&app, SHARED, &login_url("pl", pl)?, Some(&form.0)).await?;
    let mut invalid_device = form.clone();
    invalid_device
        .0
        .push_str("; __Host-oteryn_mfa_device=invalid");
    let pending = app
        .clone()
        .oneshot(password_post(SHARED, &invalid_device, "test password", "")?)
        .await?;
    assert_eq!(pending.headers()[header::LOCATION], "/en/mfa/challenge");
    let mut form = open_login(&app, SHARED, &login_url("en", en)?, None).await?;
    open_login(&app, SHARED, &login_url("pl", pl)?, Some(&form.0)).await?;
    form.0.push_str("; ");
    form.0.push_str(trusted);
    let success = app
        .clone()
        .oneshot(password_post(SHARED, &form, "test password", "")?)
        .await?;
    assert_eq!(success.status(), StatusCode::FOUND);
    assert_eq!(success.headers()[header::LOCATION], en);
    let signed_in: uuid::Uuid =
        sqlx::query_scalar("SELECT account_id FROM web_sessions WHERE id_hash=$1")
            .bind(cookie_hash(&session_cookie(&success)?)?.as_slice())
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(signed_in, account);
    let guarded = app
        .oneshot(
            browser_request(en, SHARED)
                .header(header::COOKIE, session_cookie(&success)?)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(guarded.status(), StatusCode::OK);
    db.close().await?;
    Ok(())
}
