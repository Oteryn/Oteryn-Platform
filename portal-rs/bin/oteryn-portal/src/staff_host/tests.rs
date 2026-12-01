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

async fn enrolled_admin(pool: &PgPool) -> TestResult<(uuid::Uuid, Vec<String>)> {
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

async fn browser_app(pool: &PgPool, enabled: bool) -> TestResult<Router> {
    let identity = PortalIdentity::configured(pool.clone());
    let app = public_routes(pool.clone())
        .merge(oteryn_content::news::configured_router(pool.clone())?)
        .merge(oteryn_admin::web::router(
            pool.clone(),
            panel(enabled),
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
    // The production registration adapter supplies this startup decision.
    let app = oteryn_web::register::configured(app)
        .layer(axum::Extension(oteryn_web::register::SignupAvailable(true)));
    if enabled {
        configured(app)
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
    let (_, codes) = enrolled_admin(pool).await?;
    let app = browser_app(pool, true).await?;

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
async fn postgres_staff_host_reauth_replaces_expired_and_legacy_proof() -> TestResult {
    const CHILD: &str = "STAFF_HOST_REAUTH_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "staff_host::tests::postgres_staff_host_reauth_replaces_expired_and_legacy_proof",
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
    let (account, codes) = enrolled_admin(pool).await?;
    let mut app = browser_app(pool, true).await?;
    let target = "/admin/roles";
    let mut cookie = finish_mfa(&app, STAFF, "/en/login", &codes[0], "/admin").await?;
    let mut remembered_device: Option<String> = None;
    let get = async |app: &Router, path: &str, host: &str, cookie: &str| -> TestResult<Response> {
        Ok(app
            .clone()
            .oneshot(
                browser_request(path, host)
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())?,
            )
            .await?)
    };
    let post =
        async |app: &Router, path: &str, cookie: &str, data: String| -> TestResult<Response> {
            Ok(app
                .clone()
                .oneshot(
                    browser_request(path, STAFF)
                        .method(Method::POST)
                        .header(header::COOKIE, cookie)
                        .header(header::ORIGIN, format!("https://{STAFF}"))
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(Body::from(data))?,
                )
                .await?)
        };
    let proof = || {
        sqlx::query_as::<_, (Vec<u8>, Vec<u8>, Option<i64>)>(
            "SELECT id_hash, sha256(convert_to(data->>'mfa_grant', 'UTF8')), authorization_generation
             FROM web_sessions WHERE account_id=$1 AND idle_expires_at>clock_timestamp()
             AND absolute_expires_at>clock_timestamp()",
        )
        .bind(account)
        .fetch_one(pool)
    };

    for (lang, title, code, invalidate) in [
        (
            "pl",
            "Logowanie do panelu administracyjnego",
            &codes[1],
            "UPDATE account_mfa_tokens SET expires_at=clock_timestamp() WHERE token_hash=$1",
        ),
        (
            "en",
            "Admin panel sign-in",
            &codes[2],
            "UPDATE web_sessions SET authorization_generation=NULL WHERE id_hash=$1",
        ),
    ] {
        let sign_in = format!("/{lang}/login?next=%2Fadmin%2Froles");
        let key = format!("reauth_{lang}");
        let role_form =
            |csrf: &str| format!("_csrf={csrf}&action=create&key={key}&permissions=admin.access");
        let role_count = || {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM roles WHERE key=$1")
                .bind(&key)
                .fetch_one(pool)
        };
        let old = proof().await?;
        let response = get(&app, &sign_in, STAFF, &cookie).await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], target);
        let panel = get(&app, target, STAFF, &cookie).await?;
        assert_eq!(panel.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(panel.into_body(), 128 * 1024).await?.to_vec())?;
        let old_csrf = csrf_token(&html)?;
        let invalidated = sqlx::query(sqlx::AssertSqlSafe(invalidate))
            .bind(if lang == "pl" { &old.1 } else { &old.0 })
            .execute(pool)
            .await?;
        assert_eq!(invalidated.rows_affected(), 1);
        assert_eq!(proof().await?.0, old.0, "the browser session stays live");
        let refused = post(&app, target, &cookie, role_form(old_csrf)).await?;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert_eq!(role_count().await?, 0);
        if lang == "pl" {
            let refused = get(&app, target, STAFF, &cookie).await?;
            assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        }

        let response = get(&app, &sign_in, STAFF, &cookie).await?;
        let credentials = |csrf, password| {
            format!("_csrf={csrf}&email=operator%40example.test&password={password}")
        };
        let refused = post(
            &app,
            &sign_in,
            &cookie,
            credentials(old_csrf, "wrong+password"),
        )
        .await?;
        assert_eq!(
            (response.status(), refused.status()),
            (StatusCode::OK, StatusCode::FOUND)
        );
        assert_eq!(refused.headers()[header::LOCATION], sign_in);
        assert!(refused.headers().get(header::SET_COOKIE).is_none());
        assert_eq!(proof().await?.0, old.0);
        let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
        assert_staff_layout(&html, title);
        let csrf = csrf_token(&html)?;
        let action = format!("method=\"post\" action=\"{sign_in}\"");
        assert!(html.contains(&action));
        let invalid = post(
            &app,
            &sign_in,
            &cookie,
            credentials("invalid", "test+password"),
        )
        .await?;
        assert_eq!(invalid.status(), StatusCode::FORBIDDEN);
        let cookies = remembered_device
            .as_ref()
            .map_or_else(|| cookie.clone(), |device| format!("{cookie}; {device}"));
        let response = post(&app, &sign_in, &cookies, credentials(csrf, "test+password")).await?;
        let challenge = format!("/{lang}/mfa/challenge");
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[header::LOCATION], challenge);
        let pending = session_cookie(&response)?;
        assert_ne!(cookie, pending);
        let response = get(&app, &challenge, STAFF, &pending).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
        let csrf = csrf_token(&html)?;
        let code_form = |code: &str| serde_urlencoded::to_string([("_csrf", csrf), ("code", code)]);
        let refused = post(&app, &challenge, &pending, code_form(&codes[0])?).await?;
        assert_eq!(refused.status(), StatusCode::FOUND);
        assert_eq!(refused.headers()[header::LOCATION], challenge);
        assert_eq!(role_count().await?, 0);
        let completed_form = format!("{}&remember=yes", code_form(code)?);
        let response = post(&app, &challenge, &pending, completed_form.clone()).await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], target);
        let fresh = session_cookie(&response)?;
        assert_ne!(fresh, pending);
        assert_ne!(fresh, cookie);
        remembered_device = Some(
            response
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .filter_map(|value| value.to_str().ok())
                .filter_map(|value| value.split_once(';').map(|(pair, _)| pair))
                .find(|pair| pair.starts_with("__Host-oteryn_mfa_device="))
                .ok_or("missing remembered device cookie")?
                .to_owned(),
        );
        let new = proof().await?;
        assert_ne!(new.1, old.1);
        let generation: i64 =
            sqlx::query_scalar("SELECT native_security_generation FROM accounts WHERE id=$1")
                .bind(account)
                .fetch_one(pool)
                .await?;
        assert_eq!(new.2, Some(generation));

        // Rebuild the HTTP app against the same durable state before retrying work.
        app = browser_app(pool, true).await?;
        let replay = post(&app, target, &cookie, role_form(old_csrf)).await?;
        assert_eq!(replay.status(), StatusCode::FORBIDDEN);
        let replay = post(&app, &challenge, &pending, completed_form).await?;
        assert_eq!(replay.status(), StatusCode::FORBIDDEN);
        assert_eq!(role_count().await?, 0);
        let panel = get(&app, target, STAFF, &fresh).await?;
        assert_eq!(panel.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(panel.into_body(), 128 * 1024).await?.to_vec())?;
        let response = post(&app, target, &fresh, role_form(csrf_token(&html)?)).await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], target);
        let created: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM roles r JOIN role_permissions p ON p.role_id=r.id
             JOIN audit_log a ON a.target=r.id::text WHERE r.key=$1 AND p.permission='admin.access'
             AND a.actor=$2 AND a.action='rbac.role.created'",
        )
        .bind(&key)
        .bind(account)
        .fetch_one(pool)
        .await?;
        assert_eq!(created, 1);
        let panel = get(&app, target, STAFF, &fresh).await?;
        assert_eq!(panel.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(panel.into_body(), 128 * 1024).await?.to_vec())?;
        assert!(html.contains(&key));
        cookie = fresh;
    }

    let disabled = browser_app(pool, false).await?;
    for lang in ["pl", "en"] {
        let response = get(&disabled, target, STAFF, &cookie).await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let path = format!("/{lang}/login?next=%2Fadmin%2Froles");
        let response = get(&disabled, &path, STAFF, &cookie).await?;
        assert_eq!(response.headers()[header::LOCATION], format!("/{lang}/"));
        let response = get(&disabled, &path, PUBLIC, "").await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
        assert!(!html.contains(&format!("https://{STAFF}")));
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
