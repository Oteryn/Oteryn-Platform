use super::*;
use crate::mfa_http::test_db as database;
use axum::{
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, header, request::Builder},
};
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
    let pending_cookie = start_mfa(app, host, sign_in).await?;
    complete_mfa(app, host, &pending_cookie, recovery_code, destination).await
}

async fn start_mfa(app: &Router, host: &str, sign_in: &str) -> TestResult<String> {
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

    let action = html
        .split_once("method=\"post\" action=\"")
        .and_then(|(_, action)| action.split_once('"'))
        .map(|(action, _)| action)
        .ok_or("missing login form action")?;
    if host == STAFF {
        let other_tab = app
            .clone()
            .oneshot(
                browser_request("/en/login?next=%2Fadmin%2Fclient-build", host)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(other_tab.status(), StatusCode::OK);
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
            action,
            &cookie,
            format!("_csrf={csrf}&email=operator%40example.test&password=test+password"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], "/en/mfa/challenge");
    let pending_cookie = session_cookie(&response)?;
    assert_ne!(pending_cookie, cookie);
    Ok(pending_cookie)
}

async fn complete_mfa(
    app: &Router,
    host: &str,
    pending_cookie: &str,
    recovery_code: &str,
    destination: &str,
) -> TestResult<String> {
    let response = app
        .clone()
        .oneshot(
            browser_request("/en/mfa/challenge", host)
                .header(header::COOKIE, pending_cookie)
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
    let challenge = |csrf| -> TestResult<Request<Body>> {
        let data = serde_urlencoded::to_string([("_csrf", csrf), ("code", recovery_code)])?;
        Ok(browser_request("/en/mfa/challenge", host)
            .method(Method::POST)
            .header(header::COOKIE, pending_cookie)
            .header(header::ORIGIN, format!("https://{host}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(data))?)
    };
    if host == STAFF {
        let invalid = app.clone().oneshot(challenge("bad-token")?).await?;
        assert_eq!(invalid.status(), StatusCode::FORBIDDEN);
    }
    let response = app.clone().oneshot(challenge(csrf)?).await?;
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
    if host == STAFF {
        let replay = app.clone().oneshot(challenge(csrf)?).await?;
        assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    }
    Ok(authenticated_cookie)
}

const CHILD: &str = "STAFF_HOST_BROWSER_TEST_CHILD";

fn run_browser_child(test: &str, console: bool) -> TestResult {
    let result = std::process::Command::new(std::env::current_exe()?)
        .args([test, "--nocapture"])
        .env(CHILD, "1")
        .env("OTERYN_ADMIN_PANEL", "true")
        .env("OTERYN_ADMIN_HOST", STAFF)
        .env("OTERYN_ADMIN_CONSOLE", console.to_string())
        .env("PORTAL_ADMIN_CONTROL_ENABLED", "false")
        .env("OTERYN_PUBLIC_ORIGIN", format!("https://{PUBLIC}"))
        .env("OTERYN_ACCOUNT_LOGIN", "true")
        .env("OTERYN_ACCOUNT_MFA", "true")
        .env("OTERYN_MFA_KEY", "07".repeat(32))
        .status()?;
    assert!(result.success());
    Ok(())
}

async fn seed_operator(pool: &PgPool) -> TestResult<(uuid::Uuid, Vec<String>)> {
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

async fn staff_browser_app(pool: &PgPool) -> TestResult<Router> {
    let app = public_routes(pool.clone())
        .merge(oteryn_content::news::configured_router(pool.clone())?)
        .merge(oteryn_admin::web::configured_router(pool.clone())?)
        .merge(oteryn_admin::console::configured_router(pool.clone())?)
        .merge(crate::login_http::configured_router(pool.clone()));
    let app = crate::mfa_http::configured(app, pool.clone()).await?;
    let app = app.layer(middleware::from_fn_with_state(
        Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: SessionLayer::new(pool.clone()),
        },
        shell,
    ));
    let app = oteryn_web::register::configured(app);
    configured(crate::registration_delivery::admission(app, true, true))
}

#[tokio::test]
async fn postgres_staff_host_sign_in_completes_mfa_and_restricts_destinations() -> TestResult {
    if std::env::var_os(CHILD).is_none() {
        return run_browser_child(
            "postgres_staff_host_sign_in_completes_mfa_and_restricts_destinations",
            false,
        );
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (_, codes) = seed_operator(&db.pool).await?;
    let app = staff_browser_app(&db.pool).await?;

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
                .header(header::COOKIE, &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(admin.status(), StatusCode::OK);
    let dashboard = String::from_utf8(to_bytes(admin.into_body(), 128 * 1024).await?.to_vec())?;
    let form = dashboard
        .split_once("action=\"/en/logout\"")
        .ok_or("dashboard sign-out form")?
        .1;
    let token = csrf_token(form)?;
    for (csrf, status) in [("bad", StatusCode::FORBIDDEN), (token, StatusCode::FOUND)] {
        let logout = app
            .clone()
            .oneshot(
                browser_request("/en/logout", STAFF)
                    .method(Method::POST)
                    .header(header::COOKIE, &cookie)
                    .header(header::ORIGIN, format!("https://{STAFF}"))
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!("_csrf={csrf}")))?,
            )
            .await?;
        assert_eq!(logout.status(), status);
        if status == StatusCode::FOUND {
            assert_eq!(logout.headers()[header::LOCATION], "/en/login");
            assert!(
                logout.headers()[header::SET_COOKIE]
                    .to_str()?
                    .contains("Max-Age=0")
            );
        }
    }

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

#[tokio::test]
async fn postgres_staff_console_deep_links_survive_mfa() -> TestResult {
    if std::env::var_os(CHILD).is_none() {
        for enabled in [true, false] {
            run_browser_child("postgres_staff_console_deep_links_survive_mfa", enabled)?;
        }
        return Ok(());
    }
    let enabled = std::env::var("OTERYN_ADMIN_CONSOLE")?.parse::<bool>()?;
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (account, codes) = seed_operator(&db.pool).await?;
    let grant = sqlx::query("INSERT INTO account_roles(account_id, role_id) SELECT $1,id FROM roles WHERE key='game_operator'")
        .bind(account)
        .execute(&db.pool)
        .await?;
    assert_eq!(grant.rows_affected(), 1);
    let mut codes = codes.iter();
    let mut app = staff_browser_app(&db.pool).await?;
    let request_id = uuid::Uuid::now_v7();
    let pages = [
        ("/console/dashboard", "en", None),
        ("/console/worlds", "pl", Some("world-1")),
        ("/console/nodes", "en", Some("node-1")),
        ("/console/database", "pl", None),
    ];
    for (path, lang, target) in pages {
        let mut selection = vec![("lang", lang), ("agent", "edge-1")];
        if let Some(target) = target {
            selection.push(("target", target));
        }
        let uri = format!(
            "{path}?{}&request={request_id}",
            serde_urlencoded::to_string(selection)?
        );
        let wrong_host = app
            .clone()
            .oneshot(browser_request(&uri, PUBLIC).body(Body::empty())?)
            .await?;
        assert_eq!(wrong_host.status(), StatusCode::NOT_FOUND, "{path}");
        let response = app
            .clone()
            .oneshot(browser_request(&uri, STAFF).body(Body::empty())?)
            .await?;
        if !enabled {
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
            continue;
        }
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{path}");
        let pending =
            start_mfa(&app, STAFF, response.headers()[header::LOCATION].to_str()?).await?;
        // Rebuild the router between password verification and MFA. The destination
        // must come from the pending session in PostgreSQL.
        app = staff_browser_app(&db.pool).await?;
        let cookie = complete_mfa(&app, STAFF, &pending, codes.next().ok_or("code")?, &uri).await?;
        let response = app
            .clone()
            .oneshot(
                browser_request(&uri, STAFF)
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(response.headers()[header::CONTENT_LANGUAGE], lang);
        let body = to_bytes(response.into_body(), 128 * 1024).await?;
        let html = std::str::from_utf8(&body)?;
        assert!(html.contains(&format!("href=\"{}\"", uri.replace('&', "&#38;"))));
    }

    let rejected = "/console/worlds/%2e%2e/../login";
    let query = serde_urlencoded::to_string([("next", rejected)])?;
    let cookie = finish_mfa(
        &app,
        STAFF,
        &format!("/en/login?{query}"),
        codes.next().ok_or("code")?,
        "/admin",
    )
    .await?;
    let response = app
        .clone()
        .oneshot(
            browser_request("/admin", STAFF)
                .header(header::COOKIE, &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 128 * 1024).await?;
    let html = std::str::from_utf8(&body)?;
    for (path, _, _) in pages {
        assert_eq!(
            html.contains(&format!("href=\"{path}\"")),
            enabled,
            "{path}"
        );
        if !enabled {
            let response = app
                .clone()
                .oneshot(
                    browser_request(path, STAFF)
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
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
