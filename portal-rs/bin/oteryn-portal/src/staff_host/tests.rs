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

#[tokio::test]
async fn disabled_staff_panel_has_no_client_build_route_or_link() -> TestResult {
    let pool = oteryn_db::lazy_pool("postgres://localhost/unreachable")?;
    let identity = PortalIdentity::configured(pool.clone());
    let app = layer(
        public_routes(pool.clone()).merge(oteryn_admin::web::router(
            pool,
            panel(false),
            identity.clone(),
            identity,
        )),
        panel(false),
    );
    for path in ["/admin", "/admin/client-build"] {
        let response = app
            .clone()
            .oneshot(browser_request(path, STAFF).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(!response.headers().contains_key(header::LOCATION));
    }
    let response = app
        .oneshot(browser_request("/en/", STAFF).body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
    assert!(!html.contains("/admin/client-build"));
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
    restart: bool,
) -> TestResult<String> {
    let locale = if sign_in.starts_with("/pl/") {
        "pl"
    } else {
        "en"
    };
    let staff_title = if locale == "pl" {
        "Logowanie do panelu administracyjnego"
    } else {
        "Admin panel sign-in"
    };
    let challenge_path = format!("/{locale}/mfa/challenge");
    let response = app
        .clone()
        .oneshot(browser_request(sign_in, host).body(Body::empty())?)
        .await?;
    let (cookie, csrf, html) = form_page(response).await?;
    if host == STAFF {
        assert_staff_layout(&html, staff_title);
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
        let mut request = browser_request(path, host);
        if restart {
            let last_octet = if locale == "pl" { 45 } else { 46 };
            request = request.extension(ConnectInfo(SocketAddr::from((
                [192, 0, 2, last_octet],
                1234,
            ))));
        }
        request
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
    assert_eq!(response.headers()[header::LOCATION], challenge_path);
    let pending_cookie = session_cookie(&response)?;
    assert_ne!(pending_cookie, cookie);
    let pending_cookie = if restart {
        let conflict = app
            .clone()
            .oneshot(
                browser_request(sign_in, host)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        assert!(!conflict.headers().contains_key(header::SET_COOKIE));
        let page = String::from_utf8(to_bytes(conflict.into_body(), 128 * 1024).await?.to_vec())?;
        let query = page
            .split_once("href=\"?")
            .and_then(|(_, link)| link.split_once('"'))
            .ok_or("restart link")?
            .0
            .replace("&amp;", "&");
        let path = sign_in.split('?').next().ok_or("login path")?;
        let restart_path = format!("{path}?{query}");
        for (path, site) in [
            (restart_path.as_str(), "cross-site"),
            (
                "/en/login?restart_session=1&next=https%3A%2F%2Foutside.example.test%2Fadmin",
                "same-origin",
            ),
        ] {
            let refused = app
                .clone()
                .oneshot(
                    browser_request(path, host)
                        .header(header::COOKIE, &cookie)
                        .header("sec-fetch-site", site)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(refused.status(), StatusCode::CONFLICT);
            assert!(!refused.headers().contains_key(header::SET_COOKIE));
        }
        let restarted = app
            .clone()
            .oneshot(
                browser_request(&restart_path, host)
                    .header(header::COOKIE, &cookie)
                    .header("sec-fetch-site", "same-origin")
                    .body(Body::empty())?,
            )
            .await?;
        let (fresh_cookie, fresh_csrf, html) = form_page(restarted).await?;
        assert_ne!(fresh_cookie, cookie);
        assert_ne!(fresh_cookie, pending_cookie);
        assert_ne!(fresh_csrf, csrf);
        let action = html
            .split_once("method=\"post\" action=\"")
            .and_then(|(_, action)| action.split_once('"'))
            .ok_or("restarted login form action")?
            .0;
        let retried = app
            .clone()
            .oneshot(post(
                action,
                &fresh_cookie,
                format!("_csrf={fresh_csrf}&email=operator%40example.test&password=test+password"),
            )?)
            .await?;
        assert_eq!(retried.status(), StatusCode::FOUND);
        assert_eq!(retried.headers()[header::LOCATION], challenge_path);
        session_cookie(&retried)?
    } else {
        pending_cookie
    };
    let response = app
        .clone()
        .oneshot(
            browser_request(&challenge_path, host)
                .header(header::COOKIE, &pending_cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
    if host == STAFF {
        assert_staff_layout(&html, staff_title);
    } else {
        assert!(html.contains("<title>Account security · Oteryn</title>"));
        assert!(html.contains("id=\"portal-navigation\""));
    }
    let csrf = csrf_token(&html)?;
    let data = serde_urlencoded::to_string([("_csrf", csrf), ("code", recovery_code)])?;
    let response = app
        .clone()
        .oneshot(post(&challenge_path, &pending_cookie, data)?)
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
    let app = crate::mfa_http::configured(app, pool.clone()).await?;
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
        &app,
        STAFF,
        location,
        codes.next().ok_or("code")?,
        "/admin",
        false,
    )
    .await?;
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
    finish_mfa(
        &app,
        STAFF,
        location,
        codes.next().ok_or("code")?,
        path,
        false,
    )
    .await?;
    for rejected in ["/en/news", "https://outside.example.test/admin"] {
        let query = serde_urlencoded::to_string([("next", rejected)])?;
        finish_mfa(
            &app,
            STAFF,
            &format!("/en/login?{query}"),
            codes.next().ok_or("code")?,
            "/admin",
            false,
        )
        .await?;
    }
    finish_mfa(
        &app,
        PUBLIC,
        "/en/login?next=%2Fadmin",
        codes.next().ok_or("code")?,
        "/en/",
        false,
    )
    .await?;
    for locale in ["en", "pl"] {
        let path = format!("/admin/client-build?lang={locale}");
        let required = app
            .clone()
            .oneshot(browser_request(&path, STAFF).body(Body::empty())?)
            .await?;
        assert_eq!(required.status(), StatusCode::SEE_OTHER);
        let login = format!(
            "/{locale}{}",
            required.headers()[header::LOCATION].to_str()?
        );
        let cookie = finish_mfa(
            &app,
            STAFF,
            &login,
            codes.next().ok_or("code")?,
            &path,
            true,
        )
        .await?;
        let panel = app
            .clone()
            .oneshot(
                browser_request(&path, STAFF)
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(panel.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(panel.into_body(), 128 * 1024).await?.to_vec())?;
        assert!(html.contains(&format!("<html lang=\"{locale}\"")));
    }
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
