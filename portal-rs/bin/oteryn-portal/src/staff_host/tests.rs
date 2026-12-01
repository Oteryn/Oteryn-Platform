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

fn form_action(html: &str) -> TestResult<&str> {
    Ok(html
        .split_once("method=\"post\" action=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .ok_or("missing form action")?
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
    pool: &PgPool,
    host: &str,
    sign_in: &str,
    recovery_code: &str,
    destination: &str,
) -> TestResult<String> {
    let response = app
        .clone()
        .oneshot(browser_request(sign_in, host).body(Body::empty())?)
        .await?;
    let (cookie, session_csrf, html) = form_page(response).await?;
    if host == STAFF {
        assert_staff_layout(&html, "Admin panel sign-in");
    } else {
        assert!(html.contains("<title>Sign in · Oteryn</title>"));
        assert!(html.contains("id=\"portal-navigation\""));
        assert!(html.contains("<footer"));
        assert!(html.contains("href=\"/en/register\""));
    }

    let action = form_action(&html)?;
    if host == STAFF && sign_in.starts_with("/en/mfa/login?") {
        assert_eq!(
            action, "/en/login",
            "the public target must not be propagated"
        );
    }
    // The second tab reaches the real staff guard with the same anonymous session.
    if host == STAFF {
        let second = app
            .clone()
            .oneshot(
                browser_request("/admin/news/discussions?lang=pl", STAFF)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        let second = app
            .clone()
            .oneshot(
                browser_request(second.headers()[header::LOCATION].to_str()?, STAFF)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(second.status(), StatusCode::OK);
    }
    let special = host == STAFF && destination.contains('?');
    let post = |path: &str, cookie: &str, data: String| {
        let source = if special {
            [127, 0, 0, 2]
        } else {
            [127, 0, 0, 1]
        };
        browser_request(path, host)
            .method(Method::POST)
            .extension(ConnectInfo(SocketAddr::from((source, 1234))))
            .header(header::COOKIE, cookie)
            .header(header::ORIGIN, format!("https://{host}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(data))
    };
    let password =
        format!("_csrf={session_csrf}&email=operator%40example.test&password=test+password");
    let submit = || post(action, &cookie, password.clone());
    if special {
        sqlx::raw_sql(
            "CREATE FUNCTION reject_test_rotation() RETURNS trigger LANGUAGE plpgsql AS
             'BEGIN RAISE EXCEPTION ''test rotation rollback''; END';
             CREATE TRIGGER reject_test_rotation BEFORE UPDATE OF id_hash ON web_sessions
             FOR EACH ROW EXECUTE FUNCTION reject_test_rotation();",
        )
        .execute(pool)
        .await?;
        let refused = app.clone().oneshot(submit()?).await?;
        sqlx::raw_sql(
            "DROP TRIGGER reject_test_rotation ON web_sessions; DROP FUNCTION reject_test_rotation();",
        )
        .execute(pool)
        .await?;
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!refused.headers().contains_key(header::SET_COOKIE));
    }
    let response = if special {
        let (first, second) = tokio::join!(
            app.clone().oneshot(submit()?),
            app.clone().oneshot(submit()?),
        );
        let (first, second) = (first?, second?);
        let (accepted, refused) = if first.status() == StatusCode::FOUND {
            (first, second)
        } else {
            (second, first)
        };
        assert!(matches!(
            refused.status(),
            StatusCode::FORBIDDEN | StatusCode::SERVICE_UNAVAILABLE
        ));
        assert!(!refused.headers().contains_key(header::SET_COOKIE));
        accepted
    } else {
        app.clone().oneshot(submit()?).await?
    };
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], "/en/mfa/challenge");
    let pending_cookie = session_cookie(&response)?;
    assert_ne!(pending_cookie, cookie);
    if sign_in.starts_with("/en/mfa/login?") {
        // Simulate a pre-upgrade pending row. The old return value could belong
        // to a different tab, but the original token format remains readable.
        let hash = oteryn_identity::mfa::digest(pending_cookie.split_once('=').ok_or("cookie")?.1);
        sqlx::query("UPDATE web_sessions SET data=data-'identity.staff_challenge_return'
                   || jsonb_build_object('identity.staff_return','/admin/news/create') WHERE id_hash=$1")
            .bind(hash)
            .execute(pool)
            .await?;
    }
    let challenge_request = |hostname| {
        browser_request("/en/mfa/challenge", hostname)
            .header(header::COOKIE, &pending_cookie)
            .body(Body::empty())
    };
    let resumed;
    let app = if special {
        // Rebuild the MFA router with new middleware state before completion.
        let router = crate::mfa_http::configured(Router::new(), pool.clone(), None)?;
        resumed = configured(oteryn_web::register::configured(router))?;
        let response = resumed.clone().oneshot(challenge_request(PUBLIC)?).await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[header::LOCATION], "/en/login");
        let session_hash =
            oteryn_identity::mfa::digest(pending_cookie.split_once('=').ok_or("cookie")?.1);
        let token_hash: Vec<u8> = sqlx::query_scalar(
            "SELECT sha256(convert_to(data->>'mfa_pending','UTF8')) FROM web_sessions
             WHERE id_hash=$1 AND data->>'identity.staff_challenge_return'=$2",
        )
        .bind(session_hash)
        .bind(destination)
        .fetch_one(pool)
        .await?;
        let expiry: time::OffsetDateTime =
            sqlx::query_scalar("SELECT expires_at FROM account_mfa_tokens WHERE token_hash=$1")
                .bind(&token_hash)
                .fetch_one(pool)
                .await?;
        sqlx::query("UPDATE account_mfa_tokens SET expires_at=now() WHERE token_hash=$1")
            .bind(&token_hash)
            .execute(pool)
            .await?;
        let expired = resumed.clone().oneshot(challenge_request(STAFF)?).await?;
        assert_eq!(expired.status(), StatusCode::FOUND);
        assert_eq!(expired.headers()[header::LOCATION], "/en/login");
        sqlx::query("UPDATE account_mfa_tokens SET expires_at=$2 WHERE token_hash=$1")
            .bind(token_hash)
            .bind(expiry)
            .execute(pool)
            .await?;
        &resumed
    } else {
        app
    };
    let response = app.clone().oneshot(challenge_request(host)?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
    if host == STAFF {
        assert_staff_layout(&html, "Admin panel sign-in");
    } else {
        assert!(html.contains("<title>Account security · Oteryn</title>"));
        assert!(html.contains("id=\"portal-navigation\""));
    }
    let csrf = csrf_token(&html)?;
    if special {
        let stale = app
            .clone()
            .oneshot(post(action, &cookie, password)?)
            .await?;
        assert_eq!(stale.status(), StatusCode::FORBIDDEN);
        let refused = app
            .clone()
            .oneshot(post(
                "/en/mfa/challenge",
                &pending_cookie,
                format!("_csrf={csrf}&code=invalid"),
            )?)
            .await?;
        assert_eq!(refused.status(), StatusCode::FOUND);
        assert_eq!(refused.headers()[header::LOCATION], "/en/mfa/challenge");

        // The pending destination can only be supplied by the password step.
        let code = serde_urlencoded::to_string([
            ("_csrf", csrf),
            ("code", recovery_code),
            ("remember", "yes"),
        ])?;
        let response = app
            .clone()
            .oneshot(post(
                "/en/mfa/challenge?next=%2Fadmin",
                &pending_cookie,
                code.clone(),
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], destination);
        let authenticated = session_cookie(&response)?;
        let device = response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .filter_map(|value| value.split_once(';').map(|(pair, _)| pair))
            .find(|pair| pair.starts_with("__Host-oteryn_mfa_device="))
            .ok_or("remembered device cookie")?;
        let replay = app
            .clone()
            .oneshot(post("/en/mfa/challenge", &pending_cookie, code)?)
            .await?;
        assert_eq!(replay.status(), StatusCode::FORBIDDEN);
        let retry = app
            .clone()
            .oneshot(browser_request(sign_in, host).body(Body::empty())?)
            .await?;
        let (cookie, csrf, html) = form_page(retry).await?;
        let trusted = app
            .clone()
            .oneshot(post(
                form_action(&html)?,
                &format!("{cookie}; {device}"),
                format!("_csrf={csrf}&email=operator%40example.test&password=test+password"),
            )?)
            .await?;
        assert_eq!(trusted.status(), StatusCode::SEE_OTHER);
        assert_eq!(trusted.headers()[header::LOCATION], destination);
        assert_ne!(session_cookie(&trusted)?, cookie);
        return Ok(authenticated);
    }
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
            .env("PORTAL_GAME_ENFORCEMENT_ENABLED", "true")
            .env("OTERYN_MFA_KEY", "07".repeat(32))
            .env("OTERYN_ACCOUNT_CREDENTIALS", "true")
            .env("OTERYN_PANEL_NATIVE_DEVICES_ENABLED", "true")
            .env("OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED", "true")
            .env("OTERYN_ENV", "testing")
            .env("APP_ENV", "testing")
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
    let family = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO device_sessions(id,account_id,client_id,enrollment_token_id,game_generation,
         native_generation,absolute_expires_at,idle_expires_at,persistence_class)
         VALUES($1,$2,$3,$4,1,1,9999999999,9999999999,'remembered')",
    )
    .bind(family)
    .bind(account)
    .bind(uuid::Uuid::now_v7())
    .bind(family.to_string())
    .execute(pool)
    .await?;

    let identity = PortalIdentity::configured(pool.clone());
    let mut navigation = oteryn_ui::Registry::default();
    let app = public_routes(pool.clone())
        .merge(oteryn_content::news::configured_router(pool.clone())?)
        .merge(oteryn_content::events::web::configured_router(
            pool.clone(),
        )?)
        .merge(oteryn_forum::router(pool.clone(), &mut navigation)?)
        .merge(oteryn_admin::web::router(
            pool.clone(),
            panel(true),
            identity.clone(),
            identity,
        ))
        .merge(crate::login_http::configured_router(pool.clone()))
        .merge(crate::credentials_http::configured_router(pool.clone(), false).0)
        .merge(oteryn_admin::web::configured_guard(
            crate::credentials_http::staff_confirmation_routes(pool.clone()),
            pool.clone(),
            oteryn_admin::rbac::Permission::GrantRoles,
        )?)
        .merge(
            oteryn_admin::web::configured_enforcement_confirmation_guard(
                crate::credentials_http::enforcement_confirmation_routes(pool.clone()),
                pool.clone(),
            )?,
        );
    let app = crate::mfa_http::configured(app, pool.clone(), None)?;
    let app = app.layer(middleware::from_fn_with_state(
        Shell {
            registry: navigation,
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
        pool,
        STAFF,
        location,
        codes.next().ok_or("code")?,
        "/admin",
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
    check_staff_handoffs(&app, pool, account, &cookie).await?;

    let path = "/admin/roles?view=active";
    let response = app
        .clone()
        .oneshot(browser_request(path, STAFF).body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()[header::LOCATION].to_str()?;
    let tab_cookie = finish_mfa(
        &app,
        pool,
        STAFF,
        location,
        codes.next().ok_or("code")?,
        path,
    )
    .await?;
    let destination = app
        .clone()
        .oneshot(
            browser_request(path, STAFF)
                .header(header::COOKIE, tab_cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(destination.status(), StatusCode::OK);
    for rejected in ["/en/news", "https://outside.example.test/admin"] {
        let query = serde_urlencoded::to_string([("next", rejected)])?;
        let login = if rejected.starts_with("https://") {
            "/en/login"
        } else {
            "/en/mfa/login"
        };
        finish_mfa(
            &app,
            pool,
            STAFF,
            &format!("{login}?{query}"),
            codes.next().ok_or("code")?,
            "/admin",
        )
        .await?;
    }
    let public_cookie = finish_mfa(
        &app,
        pool,
        PUBLIC,
        "/en/login?next=%2Fadmin",
        codes.next().ok_or("code")?,
        "/en/",
    )
    .await?;
    check_native_device_controls(&app, &cookie, &public_cookie, family).await?;
    let revoked: bool =
        sqlx::query_scalar("SELECT revoked_at IS NOT NULL FROM device_sessions WHERE id=$1")
            .bind(family)
            .fetch_one(pool)
            .await?;
    assert!(revoked);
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
    let path = "/en/admin/moderation/enforcement/confirm";
    let get = |path: &str, host| {
        browser_request(path, host)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
    };
    assert_eq!(
        app.clone().oneshot(get(path, STAFF)?).await?.status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(account)
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
                   SELECT $1,id FROM roles WHERE key IN ('moderator','game_master_senior')",
    )
    .bind(account)
    .execute(pool)
    .await?;
    assert_eq!(
        app.clone()
            .oneshot(get("/en/admin/roles/confirm", STAFF)?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.clone().oneshot(get(path, PUBLIC)?).await?.status(),
        StatusCode::NOT_FOUND
    );
    let page = app.clone().oneshot(get(path, STAFF)?).await?;
    assert_eq!(page.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(page.into_body(), 128 * 1024).await?.to_vec())?;
    let csrf = csrf_token(&html)?;
    for (token, password, status, destination) in [
        ("invalid", "test+password", StatusCode::FORBIDDEN, None),
        (csrf, "wrong", StatusCode::FOUND, Some(path)),
        (
            csrf,
            "test+password",
            StatusCode::FOUND,
            Some("/admin/moderation/enforcement/create"),
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                browser_request(path, STAFF)
                    .method(Method::POST)
                    .header(header::COOKIE, &cookie)
                    .header(header::ORIGIN, format!("https://{STAFF}"))
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "_csrf={token}&current_password={password}"
                    )))?,
            )
            .await?;
        assert_eq!(response.status(), status);
        assert_eq!(
            response
                .headers()
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok()),
            destination
        );
        if password == "test+password" && token == csrf {
            let rotated = session_cookie(&response)?;
            assert_ne!(rotated, cookie);
            let raw = rotated.split_once('=').ok_or("invalid session cookie")?.1;
            assert!(
                sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (SELECT 1 FROM web_sessions
                 WHERE id_hash=$1 AND account_id=$2 AND sudo_until>clock_timestamp())"
                )
                .bind(oteryn_identity::mfa::digest(raw))
                .bind(account)
                .fetch_one(pool)
                .await?
            );
        }
    }
    db.close().await?;
    Ok(())
}

async fn check_native_device_controls(
    app: &Router,
    staff_cookie: &str,
    public_cookie: &str,
    family: uuid::Uuid,
) -> TestResult {
    let revoke = "/en/mfa/native-devices";
    let sudo = "/en/account/sudo";
    for (host, cookie) in [(STAFF, staff_cookie), (PUBLIC, public_cookie)] {
        let get = |path, cookie: &str| {
            browser_request(path, host)
                .header(header::COOKIE, cookie)
                .body(Body::empty())
        };
        let post = |path: &str, cookie: &str, data: String| {
            browser_request(path, host)
                .method(Method::POST)
                .header(header::COOKIE, cookie)
                .header(header::ORIGIN, format!("https://{host}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(data))
        };
        let settings = app.clone().oneshot(get("/en/mfa", cookie)?).await?;
        assert_eq!(settings.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(settings.into_body(), 128 * 1024).await?.to_vec())?;
        assert!(html.contains("id=\"remembered-devices\""));
        assert_eq!(
            html.contains("Remembered game clients"),
            host == PUBLIC,
            "{host} native device section"
        );
        assert_eq!(html.contains(revoke), host == PUBLIC, "{host} revoke form");
        assert_eq!(html.contains(sudo), host == PUBLIC, "{host} sudo link");
        assert_eq!(html.contains(&family.to_string()), host == PUBLIC);

        let confirmation = app.clone().oneshot(get(sudo, cookie)?).await?;
        let refused = app
            .clone()
            .oneshot(post(
                revoke,
                cookie,
                format!("_csrf={}&family={family}", csrf_token(&html)?),
            )?)
            .await?;
        if host == STAFF {
            assert_eq!(confirmation.status(), StatusCode::NOT_FOUND);
            assert_eq!(refused.status(), StatusCode::NOT_FOUND);
            continue;
        }
        assert_eq!(confirmation.status(), StatusCode::OK);
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);

        let confirmation_html = String::from_utf8(
            to_bytes(confirmation.into_body(), 128 * 1024)
                .await?
                .to_vec(),
        )?;
        let confirmed = app
            .clone()
            .oneshot(post(
                sudo,
                cookie,
                format!(
                    "_csrf={}&current_password=test+password",
                    csrf_token(&confirmation_html)?
                ),
            )?)
            .await?;
        assert_eq!(confirmed.status(), StatusCode::FOUND);
        let cookie = session_cookie(&confirmed)?;
        let settings = app.clone().oneshot(get("/en/mfa", &cookie)?).await?;
        assert_eq!(settings.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(settings.into_body(), 128 * 1024).await?.to_vec())?;
        let revoked = app
            .clone()
            .oneshot(post(
                revoke,
                &cookie,
                format!("_csrf={}&family={family}", csrf_token(&html)?),
            )?)
            .await?;
        assert_eq!(revoked.status(), StatusCode::FOUND);
        assert_eq!(revoked.headers()[header::LOCATION], "/en/mfa");
    }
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

#[tokio::test]
async fn postgres_staff_game_enforcement_confirmation_and_issuance() -> TestResult {
    use oteryn_identity::mfa::{digest, random_token};
    use oteryn_support::sanctions::enforcement::Profiles;
    use uuid::Uuid;

    const CHILD: &str = "STAFF_ENFORCEMENT_CONFIRMATION_TEST_CHILD";
    const CREATE: &str = "/admin/moderation/enforcement/create";
    const CONFIRM: &str = "/en/admin/moderation/enforcement/confirm";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "staff_host::tests::postgres_staff_game_enforcement_confirmation_and_issuance",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("OTERYN_ADMIN_PANEL", "true")
            .env("OTERYN_ADMIN_HOST", STAFF)
            .env("OTERYN_MFA_KEY", "07".repeat(32))
            .env("OTERYN_NOTIFY_UNSUBSCRIBE_KEY", "07".repeat(32))
            .env(
                "OTERYN_NOTIFY_UNSUBSCRIBE_URL",
                format!("https://{PUBLIC}/unsubscribe"),
            )
            .env("PORTAL_GAME_ENFORCEMENT_ENABLED", "true")
            .env("PORTAL_GAME_ENFORCEMENT_PROFILES", r#"["MUTE"]"#)
            .env("PORTAL_GAME_ENFORCEMENT_POLICY_REVISION", "9")
            .status()?;
        assert!(status.success());
        return Ok(());
    }

    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let account = Uuid::now_v7();
    let owner = Uuid::now_v7();
    let password_hash = oteryn_identity::password::hash("test password")?;
    for id in [account, owner] {
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
                     VALUES($1,$2,$3,'active','en',now())",
        )
        .bind(id)
        .bind(format!("{id}@example.test"))
        .bind(&password_hash)
        .execute(pool)
        .await?;
    }
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
                 SELECT $1,id FROM roles WHERE key IN ('moderator','game_support')",
    )
    .bind(account)
    .execute(pool)
    .await?;
    let grant = random_token()?;
    let generation: Uuid = sqlx::query_scalar(
        "INSERT INTO account_mfa_totp(account_id,secret,confirmed)
         VALUES($1,decode('01','hex'),true) RETURNING generation",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;
    sqlx::query("INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
                 VALUES($1,$2,$3,$4,'grant',now()+interval '1 hour')")
        .bind(digest(&grant)).bind(account).bind(generation).bind(digest(&password_hash))
        .execute(pool).await?;
    let token = random_token()?;
    let csrf = "a".repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,
                 user_agent_summary,csrf_token,data,authorization_generation)
                 VALUES($1,$2,now()+interval '1 hour',now()+interval '1 hour','test',$3,$4,
                        (SELECT native_security_generation FROM accounts WHERE id=$2))",
    )
    .bind(digest(&token))
    .bind(account)
    .bind(&csrf)
    .bind(serde_json::json!({"mfa_grant":grant}))
    .execute(pool)
    .await?;
    let cookie = format!("{COOKIE_NAME}={token}");
    let get = |path: &str, cookie: &str| {
        browser_request(path, STAFF)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
    };
    let post = |path: &str, cookie: &str, data: String| {
        browser_request(path, STAFF)
            .method(Method::POST)
            .header(header::COOKIE, cookie)
            .header(header::ORIGIN, format!("https://{STAFF}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(data))
    };
    let make_app = |profiles| -> TestResult<Router> {
        let origin = format!("https://{PUBLIC}");
        let routes = crate::support_routes(pool.clone(), &origin, profiles)?.merge(
            oteryn_admin::web::configured_guard(
                crate::credentials_http::staff_confirmation_routes(pool.clone()),
                pool.clone(),
                oteryn_admin::rbac::Permission::GrantRoles,
            )?,
        );
        let routes = oteryn_admin::support::web::with_browser_deadline(routes);
        Ok(layer(
            oteryn_web::register::configured(routes),
            panel(true),
            Some(&origin),
        ))
    };

    let disabled = make_app(Profiles::default())?;
    let response = disabled.clone().oneshot(get(CREATE, &cookie)?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
    assert!(!html.contains("issue_game_sanction"));
    assert!(!html.contains(CONFIRM));
    let response = disabled.clone().oneshot(get(CONFIRM, &cookie)?).await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let correct = format!("_csrf={csrf}&current_password=test+password");
    let response = disabled
        .oneshot(post(CONFIRM, &cookie, correct.clone())?)
        .await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let app = make_app(Profiles::parse(Some(r#"["MUTE"]"#))?)?;
    let response = app.clone().oneshot(get(CONFIRM, &cookie)?).await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    for path in [CONFIRM, "/en/admin/roles/confirm"] {
        let response = app
            .clone()
            .oneshot(post(path, &cookie, correct.clone())?)
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
    }
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
                 SELECT $1,id FROM roles WHERE key='game_master_senior'",
    )
    .bind(account)
    .execute(pool)
    .await?;
    let response = app
        .clone()
        .oneshot(get("/en/admin/roles/confirm", &cookie)?)
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let response = app.clone().oneshot(get(CREATE, &cookie)?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
    assert!(html.contains(&format!("href=\"{CONFIRM}\"")));
    let (before, _) = html
        .split_once("<input type=\"hidden\" name=\"action\" value=\"issue_game_sanction\">")
        .ok_or("missing game form")?;
    let (_, action) = before
        .rsplit_once("<form method=\"post\" action=\"")
        .ok_or("missing action")?;
    let (action, _) = action.split_once('"').ok_or("malformed action")?;

    let confirm = format!("{CONFIRM}?return_to=https%3A%2F%2Foutside.example");
    for (lang, path) in [
        ("en", confirm.as_str()),
        ("pl", "/pl/admin/moderation/enforcement/confirm"),
    ] {
        let response = app.clone().oneshot(get(path, &cookie)?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
        assert!(html.contains(&format!("<html lang=\"{lang}\">")));
        assert!(html.contains(&format!("href=\"{CREATE}\"")));
    }
    let response = app
        .clone()
        .oneshot(post(
            CONFIRM,
            &cookie,
            "current_password=test+password".into(),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = app
        .clone()
        .oneshot(post(
            &confirm,
            &cookie,
            format!("_csrf={csrf}&current_password=wrong"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], CONFIRM);
    assert!(response.headers().get(header::SET_COOKIE).is_none());
    let events = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM credential_security_events
                                     WHERE account_id=$1 AND kind='sudo_confirmed'",
        )
        .bind(account)
        .fetch_one(pool)
    };
    assert_eq!(events().await?, 0);

    let character = Uuid::now_v7();
    let world = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,
                 projection_revision,source_observed_at,content_digest)
                 VALUES($1,'test-lcfa','1','1',0,decode(repeat('00',32),'hex'))",
    )
    .bind(owner)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
                 VALUES($1,$2,$3,'Test Character','AVAILABLE')",
    )
    .bind(owner)
    .bind(character)
    .bind(world)
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,
                 from_projection_revision,to_projection_revision,projection_epoch,recovery_generation)
                 VALUES($1,$2,$3,1,1,1,1,1)")
        .bind(character).bind(owner).bind(world).execute(pool).await?;
    let now: i64 = sqlx::query_scalar("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',
                 source_authority='test-lcfa',complete_through=floor(extract(epoch FROM now()))::bigint,
                 observed_at=floor(extract(epoch FROM now()))::bigint
                 WHERE id=1 RETURNING complete_through")
        .fetch_one(pool).await?;
    let issue = |csrf| {
        format!(
            "_csrf={csrf}&lock_version=1&action=issue_game_sanction&profile=MUTE&target={owner}&character={character}&effective_at={now}&expires_at={}&reason_code=42&public_reason=Test+sanction&moderator_notes=",
            now + 3600,
        )
    };
    let response = app
        .clone()
        .oneshot(post(action, &cookie, issue(&csrf))?)
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let response = app
        .clone()
        .oneshot(post(&confirm, &cookie, correct)?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], CREATE);
    let rotated = session_cookie(&response)?;
    assert_ne!(rotated, cookie);
    assert_eq!(events().await?, 1);
    let old_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM web_sessions WHERE id_hash=$1)")
            .bind(digest(&token))
            .fetch_one(pool)
            .await?;
    assert!(!old_exists);
    let response = app.clone().oneshot(get(CREATE, &rotated)?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
    let new_csrf = csrf_token(&html)?.to_owned();
    assert_ne!(new_csrf, csrf);
    let response = app
        .oneshot(post(action, &rotated, issue(&new_csrf))?)
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM support_enforcement_commands WHERE account_id=$1 AND character_id=$2 AND profile='MUTE'")
        .bind(owner).bind(character).fetch_one(pool).await?;
    assert_eq!(count, 1);
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn staff_stylesheets_are_read_only() -> TestResult {
    let pool = oteryn_db::lazy_pool("postgres://localhost/unreachable")?;
    let app = layer(
        public_routes(pool.clone())
            .merge(oteryn_content::events::web::public_router(pool.clone()))
            .merge(oteryn_forum::router(
                pool,
                &mut oteryn_ui::Registry::default(),
            )?),
        panel(true),
        Some("https://public.example.test"),
    );
    for host in [STAFF, PUBLIC] {
        for path in ["/forum-assets/forum.css", "/events/calendar.css"] {
            for method in [Method::GET, Method::HEAD, Method::POST] {
                let response = app
                    .clone()
                    .oneshot(
                        browser_request(path, host)
                            .method(method.clone())
                            .body(Body::empty())?,
                    )
                    .await?;
                if method == Method::POST {
                    let expected = if host == STAFF {
                        StatusCode::NOT_FOUND
                    } else {
                        StatusCode::METHOD_NOT_ALLOWED
                    };
                    assert_eq!(response.status(), expected, "{host}{path}");
                } else {
                    assert_eq!(response.status(), StatusCode::OK, "{host}{path}");
                    assert_eq!(
                        response.headers()[header::CONTENT_TYPE],
                        "text/css; charset=utf-8"
                    );
                }
            }
        }
    }
    let unrelated = app
        .oneshot(browser_request("/forum-assets/forum.js", STAFF).body(Body::empty())?)
        .await?;
    assert_eq!(unrelated.status(), StatusCode::NOT_FOUND);
    Ok(())
}

async fn check_staff_handoffs(
    app: &Router,
    pool: &PgPool,
    account: uuid::Uuid,
    cookie: &str,
) -> TestResult {
    let news: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO news(slug,title,body,published_at)
         VALUES('staff-handoff','Discussion title','Discussion body',now()) RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    let reply: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO news_discussion_replies(news_id,author_id,body)
         VALUES($1,$2,'Discussion reply') RETURNING id",
    )
    .bind(news)
    .bind(account)
    .fetch_one(pool)
    .await?;
    sqlx::query("INSERT INTO forum_profiles(account_id,public_handle) VALUES($1,'StaffAuthor')")
        .bind(account)
        .execute(pool)
        .await?;
    let thread: uuid::Uuid = sqlx::query_scalar(
        "WITH board AS (
           INSERT INTO forum_boards(name_pl,name_en,position,visibility)
           VALUES('Zespół','Staff',100,'staff') RETURNING id
         )
         INSERT INTO forum_threads(board_id,author_id,title,last_position)
           SELECT id,$1,'Staff-only thread',1 FROM board RETURNING id",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO forum_posts(thread_id,author_id,position,body)
         VALUES($1,$2,1,'Staff-only text')",
    )
    .bind(thread)
    .bind(account)
    .execute(pool)
    .await?;
    let event: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO events(starts_at,ends_at,created_by,updated_by)
         VALUES(now(),now()+interval '1 hour',$1,$1) RETURNING id",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO event_translations(event_id,locale,slug,title,summary,body)
         VALUES($1,'pl','staff-draft','Polski szkic','Summary','Draft body'),
               ($1,'en','staff-draft','English draft','Summary','Draft body')",
    )
    .bind(event)
    .execute(pool)
    .await?;

    let get = |path: &str, host, cookie| {
        browser_request(path, host)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
    };
    for locale in ["en", "pl"] {
        let profile = format!("/{locale}/forum/profiles/StaffAuthor");
        let discussion = "/en/news/staff-handoff/discussion";
        let preview = format!("/admin/events/{event}/preview/{locale}/1");
        let forum = format!("/admin/forum/threads/{thread}?lang={locale}");
        for (path, href) in [
            (
                format!("/admin/news/discussions/{reply}?lang={locale}"),
                format!("https://{PUBLIC}{discussion}"),
            ),
            (forum.clone(), format!("https://{PUBLIC}{profile}")),
            (forum, "/forum-assets/forum.css".into()),
            (preview.clone(), "/events/calendar.css".into()),
        ] {
            let response = app.clone().oneshot(get(&path, STAFF, cookie)?).await?;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let html =
                String::from_utf8(to_bytes(response.into_body(), 256 * 1024).await?.to_vec())?;
            assert!(
                html.contains(&format!("href=\"{href}\"")),
                "{path} missing {href}"
            );
            if path == preview {
                assert!(html.contains(&format!("<html lang=\"{locale}\"")));
                assert!(!html.contains("/event.ics"));
                assert!(!html.contains("/events/calendar/month"));
            }
        }
        for path in [discussion, &profile] {
            let refused = app.clone().oneshot(get(path, STAFF, cookie)?).await?;
            assert_eq!(refused.status(), StatusCode::NOT_FOUND, "{path}");
            let response = app.clone().oneshot(get(path, PUBLIC, "")?).await?;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let html =
                String::from_utf8(to_bytes(response.into_body(), 256 * 1024).await?.to_vec())?;
            assert!(!html.contains("Staff-only thread"));
            assert!(!html.contains("Discussion reply"));
        }
        for (path, host) in [
            (format!("/{locale}/events/staff-draft"), PUBLIC),
            (preview, PUBLIC),
            (format!("/{locale}/forum/threads/{thread}"), PUBLIC),
        ] {
            let response = app.clone().oneshot(get(&path, host, "")?).await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn postgres_staff_password_form_keeps_its_destination_through_retries() -> TestResult {
    const CHILD: &str = "STAFF_PASSWORD_ATTEMPTS_TEST_CHILD";
    const TEST: &str =
        "staff_host::tests::postgres_staff_password_form_keeps_its_destination_through_retries";
    if std::env::var_os(CHILD).is_none() {
        for (login, mfa) in [("false", "true"), ("true", "false"), ("true", "true")] {
            let status = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("OTERYN_ADMIN_PANEL", "true")
                .env("OTERYN_ADMIN_HOST", STAFF)
                .env("OTERYN_PUBLIC_ORIGIN", format!("https://{PUBLIC}"))
                .env("OTERYN_ACCOUNT_LOGIN", login)
                .env("OTERYN_ACCOUNT_MFA", mfa)
                .env("OTERYN_MFA_KEY", "07".repeat(32))
                .env("OTERYN_TURNSTILE_ENABLED", "true")
                .env("OTERYN_TURNSTILE_SITE_KEY", "site-key-test")
                .env("OTERYN_TURNSTILE_SECRET_KEY", "secret-key-test")
                .status()?;
            assert!(status.success());
        }
        return Ok(());
    }

    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let app = oteryn_content::news::configured_router(pool.clone())?
        .merge(crate::login_http::configured_router(pool.clone()));
    let app = crate::mfa_http::configured(app, pool.clone(), None)?;
    let app = app.layer(middleware::from_fn_with_state(
        Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: SessionLayer::new(pool.clone()),
        },
        shell,
    ));
    let app = crate::with_proxy_policy(app, pool.clone(), Default::default());
    let app = configured(oteryn_web::register::configured(app))?;
    let get = |path: &str, cookie| {
        Request::builder()
            .uri(path)
            .header(header::HOST, STAFF)
            .header(header::COOKIE, cookie)
            .header(header::ACCEPT, "text/html")
            .header(header::ACCEPT_LANGUAGE, "pl")
            .body(Body::empty())
    };
    let response = app.clone().oneshot(get("/pl/login", "")?).await?;
    if std::env::var("OTERYN_ACCOUNT_LOGIN").as_deref() != Ok("true") {
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            app.oneshot(get("/pl/mfa/login", "")?).await?.status(),
            StatusCode::NOT_FOUND
        );
        return db.close().await;
    }

    let account: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('player@example.test',$1,'active','pl',now()) RETURNING id",
    )
    .bind(oteryn_identity::password::hash("test password")?)
    .fetch_one(pool)
    .await?;
    let first_path = "/admin/news/discussions?lang=pl";
    let first = app.clone().oneshot(get(first_path, "")?).await?;
    assert_eq!(first.status(), StatusCode::SEE_OTHER);
    let first = app
        .clone()
        .oneshot(get(first.headers()[header::LOCATION].to_str()?, "")?)
        .await?;
    let (cookie, csrf, html) = form_page(first).await?;
    assert_staff_layout(&html, "Logowanie do panelu administracyjnego");
    let action = form_action(&html)?;
    let second = app
        .clone()
        .oneshot(get("/admin/news/create", &cookie)?)
        .await?;
    let second = app
        .clone()
        .oneshot(get(second.headers()[header::LOCATION].to_str()?, &cookie)?)
        .await?;
    assert_eq!(second.status(), StatusCode::OK);

    let post = |path: &str, token, password| {
        browser_request(path, STAFF)
            .method(Method::POST)
            .header(header::COOKIE, &cookie)
            .header(header::ORIGIN, format!("https://{STAFF}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={token}&email=player%40example.test&password={password}"
            )))
    };
    let invalid = app
        .clone()
        .oneshot(post(action, "invalid", "test+password")?)
        .await?;
    assert_eq!(invalid.status(), StatusCode::FORBIDDEN);

    let refused = app.clone().oneshot(post(action, &csrf, "wrong")?).await?;
    assert_eq!(refused.status(), StatusCode::FOUND);
    assert_eq!(refused.headers()[header::LOCATION], action);

    let verifier = oteryn_identity::abuse::turnstile::Verifier::from_env()?.ok_or("verifier")?;
    let mut request = post(action, &csrf, "test+password")?;
    request.extensions_mut().insert(verifier);
    let refused = app.clone().oneshot(request).await?;
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let refused = String::from_utf8(to_bytes(refused.into_body(), 128 * 1024).await?.to_vec())?;
    assert_eq!(form_action(&refused)?, action);

    let response = app
        .clone()
        .oneshot(post(action, &csrf, "test+password")?)
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], first_path);
    let rotated = session_cookie(&response)?;
    let hash = oteryn_identity::mfa::digest(rotated.split_once('=').ok_or("cookie")?.1);
    let owner: uuid::Uuid =
        sqlx::query_scalar("SELECT account_id FROM web_sessions WHERE id_hash=$1")
            .bind(hash)
            .fetch_one(pool)
            .await?;
    assert_eq!(owner, account);
    assert_eq!(
        app.oneshot(get(first_path, &rotated)?).await?.status(),
        StatusCode::FORBIDDEN
    );
    db.close().await
}
