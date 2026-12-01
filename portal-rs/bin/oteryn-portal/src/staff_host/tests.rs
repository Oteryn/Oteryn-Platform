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

fn mfa_post(path: &str, host: &str, cookie: &str, data: String) -> TestResult<Request<Body>> {
    Ok(browser_request(path, host)
        .method(Method::POST)
        .header(header::COOKIE, cookie)
        .header(header::ORIGIN, format!("https://{host}"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(data))?)
}

async fn begin_mfa(
    app: &Router,
    host: &str,
    sign_in: &str,
    language: Language,
) -> TestResult<(String, String)> {
    let staff_title = match language {
        Language::En => "Admin panel sign-in",
        Language::Pl => "Logowanie do panelu administracyjnego",
    };
    let prefix = language.code();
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

    let response = app
        .clone()
        .oneshot(mfa_post(
            &format!("/{prefix}/login"),
            host,
            &cookie,
            format!("_csrf={csrf}&email=operator%40example.test&password=test+password"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let challenge = format!("/{prefix}/mfa/challenge");
    assert_eq!(response.headers()[header::LOCATION], challenge);
    let pending_cookie = session_cookie(&response)?;
    assert_ne!(pending_cookie, cookie);
    let response = app
        .clone()
        .oneshot(
            browser_request(&challenge, host)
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
    Ok((pending_cookie, csrf_token(&html)?.to_owned()))
}

async fn submit_code(
    app: &Router,
    host: &str,
    language: Language,
    pending_cookie: &str,
    csrf: &str,
    code: &str,
) -> TestResult<Response> {
    let data = serde_urlencoded::to_string([("_csrf", csrf), ("code", code)])?;
    let request = mfa_post(
        &format!("/{}/mfa/challenge", language.code()),
        host,
        pending_cookie,
        data,
    )?;
    Ok(app.clone().oneshot(request).await?)
}

fn assert_mfa_destination(
    response: &Response,
    host: &str,
    pending_cookie: &str,
    destination: &str,
) -> TestResult<String> {
    assert_eq!(
        response.status(),
        if host == STAFF {
            StatusCode::SEE_OTHER
        } else {
            StatusCode::FOUND
        }
    );
    assert_eq!(response.headers()[header::LOCATION], destination);
    let authenticated_cookie = session_cookie(response)?;
    assert_ne!(authenticated_cookie, pending_cookie);
    Ok(authenticated_cookie)
}

async fn finish_mfa(
    app: &Router,
    host: &str,
    sign_in: &str,
    recovery_code: &str,
    destination: &str,
) -> TestResult<String> {
    let (cookie, csrf) = begin_mfa(app, host, sign_in, Language::En).await?;
    let response = submit_code(app, host, Language::En, &cookie, &csrf, recovery_code).await?;
    assert_mfa_destination(&response, host, &cookie, destination)
}

async fn staff_app(pool: &PgPool, panel_enabled: bool) -> TestResult<Router> {
    let identity = PortalIdentity::configured(pool.clone());
    let app = public_routes(pool.clone())
        .merge(oteryn_content::news::configured_router(pool.clone())?)
        .merge(oteryn_admin::web::router(
            pool.clone(),
            panel(panel_enabled),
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
    let app = oteryn_web::register::configured(app);
    if panel_enabled {
        Ok(configured(app)?)
    } else {
        Ok(layer(app, panel(false)))
    }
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

    let app = staff_app(pool, true).await?;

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

    let worker = staff_app(pool, true).await?;
    let path = "/admin/roles?view=active";
    for language in [Language::En, Language::Pl] {
        let response = app
            .clone()
            .oneshot(browser_request(path, STAFF).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let redirect = response.headers()[header::LOCATION].to_str()?;
        assert!(redirect.starts_with("/login?"));
        let sign_in = match language {
            Language::En => redirect.to_owned(),
            Language::Pl => format!("/pl{redirect}"),
        };
        let (pending, csrf) = begin_mfa(&app, STAFF, &sign_in, language).await?;

        // The second tab follows its own sign-in redirect using the first tab's
        // pending cookie. A fresh router must still resolve the first target.
        let response = worker
            .clone()
            .oneshot(
                browser_request("/admin", STAFF)
                    .header(header::COOKIE, &pending)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let second_login = response.headers()[header::LOCATION].to_str()?;
        let response = worker
            .clone()
            .oneshot(
                browser_request(second_login, STAFF)
                    .header(header::COOKIE, &pending)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);

        let recovery_code = codes.next().ok_or("code")?;
        let response = submit_code(&worker, STAFF, language, &pending, "", recovery_code).await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = submit_code(&worker, STAFF, language, &pending, &csrf, "invalid").await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("/{}/mfa/challenge", language.code())
        );
        assert!(response.headers().get(header::SET_COOKIE).is_none());

        let restarted = staff_app(pool, true).await?;
        let response =
            submit_code(&restarted, STAFF, language, &pending, &csrf, recovery_code).await?;
        let authenticated = assert_mfa_destination(&response, STAFF, &pending, path)?;
        let roles = restarted
            .clone()
            .oneshot(
                browser_request(path, STAFF)
                    .header(header::COOKIE, authenticated)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(roles.status(), StatusCode::OK);

        let replay =
            submit_code(&restarted, STAFF, language, &pending, &csrf, recovery_code).await?;
        assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    }
    sqlx::query("UPDATE audit_rate_clock SET instant=instant + interval '1 minute'")
        .execute(pool)
        .await?;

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
    // An in-flight session from before the fix has only the mutable login target.
    let (pending, csrf) =
        begin_mfa(&app, STAFF, "/en/login?next=%2Fadmin%2Froles", Language::En).await?;
    let (_, token) = pending.split_once('=').ok_or("invalid session cookie")?;
    let legacy = sqlx::query(
        "UPDATE web_sessions
         SET data=(data - 'identity.staff_challenge_return') || '{\"identity.staff_return\":\"/admin/roles\"}'::jsonb
         WHERE id_hash=$1",
    )
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .execute(pool)
    .await?;
    assert_eq!(legacy.rows_affected(), 1);
    let response = submit_code(
        &worker,
        STAFF,
        Language::En,
        &pending,
        &csrf,
        codes.next().ok_or("code")?,
    )
    .await?;
    assert_mfa_destination(&response, STAFF, &pending, "/admin")?;

    let disabled = staff_app(pool, false).await?;
    for path in ["/admin", "/admin/roles"] {
        let response = disabled
            .clone()
            .oneshot(browser_request(path, STAFF).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    let response = disabled
        .oneshot(browser_request("/en/login?next=%2Fadmin", STAFF).body(Body::empty())?)
        .await?;
    let (_, _, html) = form_page(response).await?;
    assert!(html.contains("<title>Sign in · Oteryn</title>"));
    assert!(!html.contains("href=\"/admin"));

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
