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
    localized_request(path, host, Language::En)
}

fn localized_request(path: &str, host: &str, language: Language) -> Builder {
    let ip = if language == Language::Pl {
        [127, 0, 0, 2]
    } else {
        [127, 0, 0, 1]
    };
    Request::builder()
        .uri(path)
        .header(header::HOST, host)
        .header(header::ACCEPT, "text/html")
        .header(header::ACCEPT_LANGUAGE, language.code())
        .extension(ConnectInfo(SocketAddr::from((ip, 1234))))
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
    let app = layer(routes.clone(), panel(true), None);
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
        (
            layer(routes, panel(false), None),
            browser_request("/", STAFF),
        ),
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
async fn staff_host_boundary_canonicalizes_public_origin() -> TestResult {
    let pool = oteryn_db::lazy_pool("postgres://localhost/unreachable")?;
    let routes = public_routes(pool);
    for (origin, home, health) in [
        ("https://staff.example.test:443/", "/en/", StatusCode::OK),
        ("http://staff.example.test:80", "/en/", StatusCode::OK),
        (
            "http://staff.example.test:443",
            "/admin",
            StatusCode::NOT_FOUND,
        ),
        (
            "https://staff.example.test:8443",
            "/admin",
            StatusCode::NOT_FOUND,
        ),
        (
            "https://user@staff.example.test:443",
            "/admin",
            StatusCode::NOT_FOUND,
        ),
        (
            "https://staff.example.test:443/#fragment",
            "/admin",
            StatusCode::NOT_FOUND,
        ),
        (
            "http://user@staff.example.test:80",
            "/admin",
            StatusCode::NOT_FOUND,
        ),
    ] {
        let app = layer(routes.clone(), panel(true), Some(origin));
        let response = app
            .clone()
            .oneshot(browser_request("/", STAFF).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{origin}");
        assert_eq!(response.headers()[header::LOCATION], home, "{origin}");
        let response = app
            .oneshot(browser_request("/healthz", STAFF).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), health, "{origin}");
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
    language: Language,
    restart_pool: Option<&PgPool>,
) -> TestResult<String> {
    let lang = language.code();
    let (login_title, challenge_title) = match language {
        Language::En => ("Sign in", "Account security"),
        Language::Pl => ("Zaloguj się", "Bezpieczeństwo konta"),
    };
    let request = |path: &str| localized_request(path, host, language);
    let response = app
        .clone()
        .oneshot(request(sign_in).body(Body::empty())?)
        .await?;
    let (cookie, mut csrf, html) = form_page(response).await?;
    if host == STAFF {
        assert_staff_layout(&html, "Admin panel sign-in");
    } else {
        assert!(html.contains(&format!("<title>{login_title} · Oteryn</title>")));
        assert!(html.contains("id=\"portal-navigation\""));
        assert!(html.contains("<footer"));
        assert!(html.contains(&format!("href=\"/{lang}/register\"")));
    }

    let origin =
        if host == "localhost" && std::env::var("OTERYN_ADMIN_PANEL").as_deref() == Ok("false") {
            "http://localhost".to_owned()
        } else {
            format!("https://{host}")
        };
    let post = |path: &str, cookie: &str, data: String| {
        request(path)
            .method(Method::POST)
            .header(header::COOKIE, cookie)
            .header(header::ORIGIN, &origin)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(data))
    };
    let login = format!("/{lang}/login");
    let challenge = format!("/{lang}/mfa/challenge");
    let shared_staff_flow = restart_pool.is_some();
    if shared_staff_flow && language == Language::En {
        let refused = app
            .clone()
            .oneshot(post(
                &login,
                &cookie,
                format!("_csrf={csrf}&email=operator%40example.test&password=wrong+password"),
            )?)
            .await?;
        assert_eq!(refused.status(), StatusCode::FOUND);
        assert_eq!(refused.headers()[header::LOCATION], login);
        let retry = app
            .clone()
            .oneshot(
                request(&login)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(retry.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(retry.into_body(), 128 * 1024).await?.to_vec())?;
        csrf = csrf_token(&html)?.to_owned();
    }
    let response = app
        .clone()
        .oneshot(post(
            &login,
            &cookie,
            format!("_csrf={csrf}&email=operator%40example.test&password=test+password"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], challenge);
    let pending_cookie = session_cookie(&response)?;
    assert_ne!(pending_cookie, cookie);
    let restarted = restart_pool.map(browser_app).transpose()?;
    let app = restarted.as_ref().unwrap_or(app);
    let response = app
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
        assert!(html.contains(&format!("<title>{challenge_title} · Oteryn</title>")));
        assert!(html.contains("id=\"portal-navigation\""));
    }
    let csrf = csrf_token(&html)?;
    if shared_staff_flow {
        let invalid_csrf = app
            .clone()
            .oneshot(post(
                &challenge,
                &pending_cookie,
                "_csrf=invalid".to_owned(),
            )?)
            .await?;
        assert_eq!(invalid_csrf.status(), StatusCode::FORBIDDEN);
        let invalid_code = app
            .clone()
            .oneshot(post(
                &challenge,
                &pending_cookie,
                format!("_csrf={csrf}&code=invalid"),
            )?)
            .await?;
        assert_eq!(invalid_code.status(), StatusCode::FOUND);
        assert_eq!(invalid_code.headers()[header::LOCATION], challenge);
    }
    let data = serde_urlencoded::to_string([("_csrf", csrf), ("code", recovery_code)])?;
    let response = app
        .clone()
        .oneshot(post(&challenge, &pending_cookie, data.clone())?)
        .await?;
    assert_eq!(response.headers()[header::LOCATION], destination);
    assert_eq!(
        response.status(),
        if host == STAFF || shared_staff_flow {
            StatusCode::SEE_OTHER
        } else {
            StatusCode::FOUND
        }
    );
    let authenticated_cookie = session_cookie(&response)?;
    assert_ne!(authenticated_cookie, pending_cookie);
    if shared_staff_flow {
        let replay = app
            .clone()
            .oneshot(post(&challenge, &pending_cookie, data)?)
            .await?;
        assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    }
    Ok(authenticated_cookie)
}

async fn operator_app(pool: &PgPool) -> TestResult<(Router, Vec<String>)> {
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

    Ok((browser_app(pool)?, codes))
}

fn browser_app(pool: &PgPool) -> TestResult<Router> {
    let config = PanelConfig::configured()?;
    let identity = PortalIdentity::configured(pool.clone());
    let app = public_routes(pool.clone())
        .merge(oteryn_content::news::configured_router(pool.clone())?)
        .merge(oteryn_admin::web::router(
            pool.clone(),
            config,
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
    let app = if let Some(dashboard) = oteryn_admin::web::configured_dashboard_link(pool.clone())? {
        app.layer(axum::Extension(dashboard))
    } else {
        app
    };
    let app = configured(oteryn_web::secure_public(oteryn_web::register::configured(
        app,
    )))?;
    Ok(app)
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
    let (app, codes) = operator_app(pool).await?;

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
        Language::En,
        None,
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
        &app,
        STAFF,
        location,
        codes.next().ok_or("code")?,
        path,
        Language::En,
        None,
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
            Language::En,
            None,
        )
        .await?;
    }
    finish_mfa(
        &app,
        PUBLIC,
        "/en/login?next=%2Fadmin",
        codes.next().ok_or("code")?,
        "/en/",
        Language::En,
        None,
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
async fn postgres_shared_staff_host_preserves_valid_return_through_mfa() -> TestResult {
    const CHILD: &str = "SHARED_STAFF_HOST_BROWSER_TEST_CHILD";
    let Ok(enabled) = std::env::var(CHILD) else {
        for enabled in ["true", "false"] {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "staff_host::tests::postgres_shared_staff_host_preserves_valid_return_through_mfa",
                    "--exact",
                    "--nocapture",
                ])
                .env(CHILD, enabled)
                .env("OTERYN_ADMIN_PANEL", enabled)
                .env("OTERYN_ADMIN_HOST", "localhost")
                .env(
                    "OTERYN_PUBLIC_ORIGIN",
                    if enabled == "true" { "http://localhost:80" } else { "http://localhost" },
                )
                .env("OTERYN_ACCOUNT_LOGIN", "true")
                .env("OTERYN_ACCOUNT_MFA", "true")
                .env("OTERYN_MFA_KEY", "07".repeat(32))
                .status()?;
            assert!(result.success(), "panel enabled: {enabled}");
        }
        return Ok(());
    };
    let enabled = enabled == "true";
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (app, codes) = operator_app(&db.pool).await?;
    let mut codes = codes.iter();

    for (language, home) in [(Language::En, "/en/"), (Language::Pl, "/pl/")] {
        let root = app
            .clone()
            .oneshot(localized_request("/", "localhost", language).body(Body::empty())?)
            .await?;
        assert_eq!(root.status(), StatusCode::SEE_OTHER);
        assert_eq!(root.headers()[header::LOCATION], home);

        let roles = "/admin/roles?view=active";
        let response = app
            .clone()
            .oneshot(localized_request(roles, "localhost", language).body(Body::empty())?)
            .await?;
        let lang = language.code();
        let (login, destination) = if enabled {
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            let redirect = response.headers()[header::LOCATION].to_str()?.to_owned();
            assert_eq!(redirect, "/login?next=%2Fadmin%2Froles%3Fview%3Dactive");
            (redirect, roles)
        } else {
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            (format!("/{lang}/login?next=%2Fadmin%2Froles"), home)
        };
        let cookie = finish_mfa(
            &app,
            "localhost",
            &login,
            codes.next().ok_or("code")?,
            destination,
            language,
            enabled.then_some(&db.pool),
        )
        .await?;
        let result = app
            .clone()
            .oneshot(
                localized_request(destination, "localhost", language)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(result.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(result.into_body(), 1024 * 1024).await?.to_vec())?;
        if enabled {
            assert!(html.contains(r#"action="/admin/roles""#));
        } else {
            assert!(!html.contains("data-staff-dashboard"));
        }
        if !enabled || language == Language::En {
            continue;
        }
        let public_login = format!("/{lang}/login");
        finish_mfa(
            &app,
            "localhost",
            &public_login,
            codes.next().ok_or("code")?,
            home,
            language,
            None,
        )
        .await?;
    }

    if enabled {
        for target in [
            "https://outside.example.test/admin",
            "/admin/%2e%2e/private",
        ] {
            let query = serde_urlencoded::to_string([("next", target)])?;
            finish_mfa(
                &app,
                "localhost",
                &format!("/en/login?{query}"),
                codes.next().ok_or("code")?,
                "/en/",
                Language::En,
                None,
            )
            .await?;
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
