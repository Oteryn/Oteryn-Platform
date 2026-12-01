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

pub(crate) fn with_test_boundary(app: Router, pool: &PgPool) -> TestResult<Router> {
    let mut registry = oteryn_ui::Registry::default();
    registry.account = true;
    registry.login = std::env::var("OTERYN_ACCOUNT_LOGIN").as_deref() == Ok("true");
    let app = app.layer(middleware::from_fn_with_state(
        Shell {
            registry,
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

async fn enroll_operator(pool: &PgPool) -> TestResult<(uuid::Uuid, Vec<String>)> {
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
    Ok((account, codes))
}

async fn grant_admin(pool: &PgPool, account: uuid::Uuid) -> TestResult {
    let grant = sqlx::query("INSERT INTO account_roles(account_id, role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(account).execute(pool).await?;
    assert_eq!(grant.rows_affected(), 1);
    Ok(())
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
    let (account, codes) = enroll_operator(pool).await?;
    grant_admin(pool, account).await?;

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
    let app = with_test_boundary(app, pool)?;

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
    let html = String::from_utf8(to_bytes(admin.into_body(), 128 * 1024).await?.to_vec())?;
    let csrf = csrf_token(&html)?;
    let body = serde_urlencoded::to_string([("_csrf", csrf)])?;
    for (origin, expected) in [
        (format!("https://{PUBLIC}"), StatusCode::FORBIDDEN),
        (format!("https://{STAFF}"), StatusCode::FOUND),
    ] {
        let response = app
            .clone()
            .oneshot(
                browser_request("/en/logout", STAFF)
                    .method(Method::POST)
                    .header(header::COOKIE, &cookie)
                    .header(header::ORIGIN, origin)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body.clone()))?,
            )
            .await?;
        assert_eq!(response.status(), expected);
    }
    assert_eq!(session_state(pool, &cookie).await?, None);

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
async fn postgres_public_http_auth_uses_the_boundary_origin() -> TestResult {
    const CHILD: &str = "PUBLIC_HTTP_AUTH_TEST_HOST";
    let Ok(host) = std::env::var(CHILD) else {
        for (host, enabled) in [
            ("localhost:443", "true"),
            ("localhost", "true"),
            ("localhost", "false"),
        ] {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "postgres_public_http_auth_uses_the_boundary_origin",
                    "--nocapture",
                ])
                .env(CHILD, host)
                .env("OTERYN_ADMIN_PANEL", enabled)
                .env("OTERYN_ADMIN_HOST", "localhost")
                .env("OTERYN_PUBLIC_ORIGIN", format!("http://{host}"))
                .env("OTERYN_ACCOUNT_LOGIN", "true")
                .env("OTERYN_ACCOUNT_MFA", "true")
                .env("OTERYN_ACCOUNT_CREDENTIALS", "true")
                .env("OTERYN_MFA_KEY", "07".repeat(32))
                .status()?;
            assert!(result.success(), "public HTTP host {host}, panel {enabled}");
        }
        return Ok(());
    };

    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let (account, codes) = enroll_operator(pool).await?;
    grant_admin(pool, account).await?;
    let config = PanelConfig::configured()?;
    let identity = PortalIdentity::configured(pool.clone());
    let app = public_routes(pool.clone())
        .merge(oteryn_admin::web::router(
            pool.clone(),
            config.clone(),
            identity.clone(),
            identity,
        ))
        .merge(crate::login_http::configured_router(pool.clone()))
        .merge(crate::credentials_http::configured_router(pool.clone()));
    let app = crate::mfa_http::configured(app, pool.clone(), None)?;
    let app = with_test_boundary(app, pool)?;

    for (lang, code) in ["en", "pl"].into_iter().zip(codes.iter()) {
        let browser = PublicHttpBrowser {
            app: &app,
            host: &host,
            lang,
        };
        let response = browser.get("/login", None).await?;
        let (anonymous, csrf, html) = form_page(response).await?;
        assert!(html.contains(&format!("<html lang=\"{lang}\"")));
        assert!(html.contains("id=\"portal-navigation\""));
        assert!(!html.contains("href=\"/admin"));
        let response = browser
            .submit(
                "/login",
                &anonymous,
                &csrf,
                &[
                    ("email", "operator@example.test"),
                    ("password", "test password"),
                ],
            )
            .await?;
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("/{lang}/mfa/challenge")
        );
        let pending = session_cookie(&response)?;
        assert_ne!(pending, anonymous);
        assert_eq!(session_state(pool, &anonymous).await?, None);
        assert_eq!(session_state(pool, &pending).await?, Some((None, false)));

        let html = browser.html("/mfa/challenge", &pending).await?;
        let response = browser
            .submit(
                "/mfa/challenge",
                &pending,
                csrf_token(&html)?,
                &[("code", code)],
            )
            .await?;
        assert_eq!(response.headers()[header::LOCATION], format!("/{lang}/"));
        let authenticated = session_cookie(&response)?;
        assert_eq!(session_state(pool, &pending).await?, None);
        assert_eq!(
            session_state(pool, &authenticated).await?,
            Some((Some(account), false))
        );

        let html = browser.html("/", &authenticated).await?;
        assert_eq!(html.contains("data-staff-dashboard"), config.admin_panel);
        if !config.admin_panel {
            let admin = app
                .clone()
                .oneshot(
                    browser_request("/admin", &host)
                        .header(header::COOKIE, &authenticated)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(admin.status(), StatusCode::NOT_FOUND);
        }

        let html = browser.html("/account/sudo", &authenticated).await?;
        let response = browser
            .submit(
                "/account/sudo",
                &authenticated,
                csrf_token(&html)?,
                &[("current_password", "test password")],
            )
            .await?;
        let sudo = session_cookie(&response)?;
        assert_eq!(session_state(pool, &authenticated).await?, None);
        assert_eq!(
            session_state(pool, &sudo).await?,
            Some((Some(account), true))
        );

        let html = browser.html("/", &sudo).await?;
        let (_, logout) = html
            .split_once(&format!("action=\"/{lang}/logout\""))
            .ok_or("missing public logout form")?;
        let response = browser
            .submit("/logout", &sudo, csrf_token(logout)?, &[])
            .await?;
        assert_eq!(response.headers()[header::LOCATION], format!("/{lang}/"));
        assert_eq!(session_state(pool, &sudo).await?, None);
    }
    db.close().await
}

struct PublicHttpBrowser<'a> {
    app: &'a Router,
    host: &'a str,
    lang: &'a str,
}

impl PublicHttpBrowser<'_> {
    async fn get(&self, path: &str, cookie: Option<&str>) -> TestResult<Response> {
        let mut request = browser_request(&format!("/{}{path}", self.lang), self.host);
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        Ok(self
            .app
            .clone()
            .oneshot(request.body(Body::empty())?)
            .await?)
    }

    async fn html(&self, path: &str, cookie: &str) -> TestResult<String> {
        let response = self.get(path, Some(cookie)).await?;
        assert_eq!(response.status(), StatusCode::OK, "GET {path}");
        Ok(String::from_utf8(
            to_bytes(response.into_body(), 128 * 1024).await?.to_vec(),
        )?)
    }

    async fn submit(
        &self,
        path: &str,
        cookie: &str,
        csrf: &str,
        fields: &[(&str, &str)],
    ) -> TestResult<Response> {
        let origin = format!("http://{}", self.host);
        let post = |origin: &str, csrf: &str| {
            let mut form = fields.to_vec();
            form.push(("_csrf", csrf));
            let body = serde_urlencoded::to_string(form)?;
            Ok::<_, Box<dyn std::error::Error>>(
                browser_request(&format!("/{}{path}", self.lang), self.host)
                    .method(Method::POST)
                    .header(header::COOKIE, cookie)
                    .header(header::ORIGIN, origin)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body))?,
            )
        };
        for (origin, token) in [("https://localhost", csrf), (origin.as_str(), "wrong")] {
            let refused = self.app.clone().oneshot(post(origin, token)?).await?;
            assert_eq!(
                refused.status(),
                StatusCode::FORBIDDEN,
                "{path} from {origin}"
            );
        }
        let accepted = self.app.clone().oneshot(post(&origin, csrf)?).await?;
        assert_eq!(accepted.status(), StatusCode::FOUND, "{path} from {origin}");
        let replay = self.app.clone().oneshot(post(&origin, csrf)?).await?;
        assert_eq!(replay.status(), StatusCode::FORBIDDEN, "replay of {path}");
        Ok(accepted)
    }
}

async fn session_state(
    pool: &PgPool,
    cookie: &str,
) -> TestResult<Option<(Option<uuid::Uuid>, bool)>> {
    use sha2::{Digest, Sha256};

    let (_, token) = cookie.split_once('=').ok_or("missing session token")?;
    Ok(sqlx::query_as(
        "SELECT account_id, COALESCE(sudo_until > now(), false) FROM web_sessions WHERE id_hash=$1",
    )
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .fetch_optional(pool)
    .await?)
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
