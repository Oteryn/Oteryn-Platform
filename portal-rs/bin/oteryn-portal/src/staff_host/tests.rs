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
async fn postgres_expired_ticket_links_respect_available_sign_in() -> TestResult {
    const CHILD: &str = "TICKET_SIGN_IN_TEST_MODE";
    let Ok(mode) = std::env::var(CHILD) else {
        for mode in ["passkey", "password", "unavailable", "tickets-off"] {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "staff_host::tests::postgres_expired_ticket_links_respect_available_sign_in",
                    "--nocapture",
                ])
                .env(CHILD, mode)
                .env("OTERYN_ADMIN_PANEL", "true")
                .env("OTERYN_ADMIN_HOST", STAFF)
                .env("OTERYN_PUBLIC_ORIGIN", format!("https://{PUBLIC}"))
                .env("OTERYN_WEBAUTHN_RP_ID", PUBLIC)
                .env(
                    "OTERYN_SUPPORT_TICKETS",
                    (mode != "tickets-off").to_string(),
                )
                .env("OTERYN_ACCOUNT_LOGIN", (mode == "password").to_string())
                .env("OTERYN_ACCOUNT_PASSKEYS", (mode == "passkey").to_string())
                .env("OTERYN_NOTIFY_UNSUBSCRIBE_KEY", "07".repeat(32))
                .env(
                    "OTERYN_NOTIFY_UNSUBSCRIBE_URL",
                    format!("https://{PUBLIC}/unsubscribe"),
                )
                .status()?;
            assert!(result.success(), "ticket sign-in mode {mode}");
        }
        return Ok(());
    };
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let owner: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES ('ticket-owner@example.test','test','active','en',now()) RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    let ticket: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO tickets(account_id,request_key,category,subject)
         VALUES ($1,uuidv7(),'account','A private ticket') RETURNING id",
    )
    .bind(owner)
    .fetch_one(pool)
    .await?;
    let raw = uuid::Uuid::now_v7().simple().to_string().repeat(2);
    let session: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
                                  idle_expires_at,absolute_expires_at,authorization_generation)
         SELECT $1,id,$2,'test',now()+interval '1 hour',now()+interval '1 day',
                native_security_generation
         FROM accounts WHERE id=$3 RETURNING session_id",
    )
    .bind(oteryn_identity::mfa::digest(&raw))
    .bind("a".repeat(64))
    .bind(owner)
    .fetch_one(pool)
    .await?;
    let cookie = format!("{COOKIE_NAME}={raw}");

    let mut registry = oteryn_ui::Registry::default();
    registry.login = oteryn_identity::login::enabled();
    registry.account = true;
    oteryn_identity::navigation::register(&mut registry);
    oteryn_support::navigation::register(&mut registry);
    let app = configured(oteryn_web::register::configured(
        public_routes(pool.clone())
            .merge(oteryn_support::tickets::configured_router(pool.clone())?)
            .merge(crate::login_http::configured_router(pool.clone()))
            .merge(crate::passkeys_http::configured_router(pool.clone())?)
            .layer(middleware::from_fn_with_state(
                Shell {
                    registry,
                    sessions: SessionLayer::new(pool.clone()),
                },
                shell,
            )),
    ))?;
    let get = async |path: &str, host: &str| -> TestResult<Response> {
        Ok(app
            .clone()
            .oneshot(
                browser_request(path, host)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?)
    };

    if mode != "tickets-off" {
        for lang in ["pl", "en"] {
            let detail = format!("/{lang}/support/tickets/{ticket}");
            let response = get(&detail, PUBLIC).await?;
            assert_eq!(response.status(), StatusCode::OK, "{mode} {detail}");
            let html = String::from_utf8(to_bytes(response.into_body(), 250_000).await?.to_vec())?;
            assert!(html.contains("A private ticket"));
        }
    }
    sqlx::query(
        "UPDATE web_sessions SET idle_expires_at=now()-interval '1 second' WHERE session_id=$1",
    )
    .bind(session)
    .execute(pool)
    .await?;

    for lang in ["pl", "en"] {
        let list = format!("/{lang}/support/tickets");
        for path in [
            list.clone(),
            format!("{list}/create"),
            format!("{list}/{ticket}"),
            list.clone(), // Replay the same expired bookmark.
        ] {
            let response = get(&path, PUBLIC).await?;
            let case = format!("{mode} {path}");
            if mode == "tickets-off" {
                assert_eq!(response.status(), StatusCode::NOT_FOUND, "{case}");
                assert!(!response.headers().contains_key(header::LOCATION), "{case}");
            } else if mode == "unavailable" {
                assert_eq!(response.status(), StatusCode::FORBIDDEN, "{case}");
                assert!(!response.headers().contains_key(header::LOCATION), "{case}");
                assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
                let html =
                    String::from_utf8(to_bytes(response.into_body(), 250_000).await?.to_vec())?;
                assert!(html.contains(if lang == "en" {
                    "Sign-in is currently unavailable."
                } else {
                    "Logowanie jest obecnie niedostępne."
                }));
                assert!(!html.contains("A private ticket"));
            } else {
                assert_eq!(response.status(), StatusCode::SEE_OTHER, "{case}");
                assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
                let location = response.headers()[header::LOCATION].to_str()?.to_owned();
                let target = if mode == "passkey" {
                    "account/passkeys"
                } else {
                    "login"
                };
                assert_eq!(location, format!("/{lang}/{target}"), "{case}");
                let sign_in = get(&location, PUBLIC).await?;
                assert_eq!(sign_in.status(), StatusCode::OK, "{case}");
                let html =
                    String::from_utf8(to_bytes(sign_in.into_body(), 250_000).await?.to_vec())?;
                assert!(html.contains(&format!("lang=\"{lang}\"")), "{case}");
                assert!(
                    html.contains(if mode == "passkey" {
                        "data-passkey=\"authenticate\""
                    } else {
                        "name=\"password\""
                    }),
                    "{case}"
                );
            }
        }
        let staff = get(&list, STAFF).await?;
        assert_eq!(staff.status(), StatusCode::NOT_FOUND, "{mode} staff {list}");
        if mode == "passkey" {
            let wrong_host = get(&list, "other.example.test").await?;
            assert_eq!(wrong_host.status(), StatusCode::FORBIDDEN);
            assert!(!wrong_host.headers().contains_key(header::LOCATION));
        }
    }
    let tickets: Vec<(uuid::Uuid, i64, bool)> =
        sqlx::query_as("SELECT id,lock_version,unread_reply FROM tickets")
            .fetch_all(pool)
            .await?;
    assert_eq!(tickets, [(ticket, 1, false)]);
    db.close().await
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
    for path in [
        "/favicon.ico",
        "/static/css/tokens.css",
        "/static/css/forum.css",
        "/static/css/events-calendar.css",
    ] {
        let response = app
            .clone()
            .oneshot(browser_request(path, STAFF).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
    }
    Ok(())
}

#[tokio::test]
async fn staff_host_admits_the_season_pass_operator_page() -> TestResult {
    let routes = Router::new().route(
        "/{lang}/admin/pass/operator",
        axum::routing::get(|| async { StatusCode::OK }),
    );
    let app = layer(routes, panel(true), None);
    for (path, status) in [
        ("/en/admin/pass/operator", StatusCode::OK),
        ("/en/pass/operator", StatusCode::NOT_FOUND),
        ("/pl/admin/pass/operator", StatusCode::OK),
        ("/pl/pass/operator", StatusCode::NOT_FOUND),
        ("/pass/operator", StatusCode::NOT_FOUND),
        ("/en/pass/operator/extra", StatusCode::NOT_FOUND),
        ("/en/pass", StatusCode::NOT_FOUND),
    ] {
        let response = app
            .clone()
            .oneshot(browser_request(path, STAFF).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), status, "{path}");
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
        ("http://staff.example.test:80", "/en/", StatusCode::OK),
        ("http://staff.example.test", "/en/", StatusCode::OK),
        (
            "http://staff.example.test:443",
            "/admin",
            StatusCode::NOT_FOUND,
        ),
        (
            "http://user@staff.example.test:80",
            "/admin",
            StatusCode::NOT_FOUND,
        ),
        ("ftp://staff.example.test", "/admin", StatusCode::NOT_FOUND),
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

#[tokio::test]
async fn postgres_public_password_login_accepts_default_port_origins() -> TestResult {
    const CHILD: &str = "PUBLIC_LOGIN_ORIGIN_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let test = concat!(
            module_path!(),
            "::postgres_public_password_login_accepts_default_port_origins"
        );
        let test = test.split_once("::").ok_or("missing crate name")?.1;
        for (login, panel) in [(false, false), (false, true), (true, false), (true, true)] {
            for origin in ["https://portal.example.test:443", "http://localhost:80"] {
                let result = std::process::Command::new(std::env::current_exe()?)
                    .args(["--exact", test, "--nocapture"])
                    .env(CHILD, "1")
                    .env("OTERYN_ACCOUNT_LOGIN", login.to_string())
                    .env("OTERYN_ACCOUNT_MFA", "false")
                    .env("OTERYN_ADMIN_PANEL", panel.to_string())
                    .env("OTERYN_ADMIN_HOST", STAFF)
                    .env("OTERYN_PUBLIC_ORIGIN", origin)
                    .status()?;
                assert!(
                    result.success(),
                    "login={login}, panel={panel}, origin={origin}"
                );
            }
        }
        return Ok(());
    }

    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let enabled = std::env::var("OTERYN_ACCOUNT_LOGIN")?.as_str() == "true";
    let configured_origin = std::env::var("OTERYN_PUBLIC_ORIGIN")?;
    let (origin, _) = configured_origin
        .rsplit_once(':')
        .ok_or("missing default port")?;
    let (scheme, host) = origin.split_once("://").ok_or("missing scheme")?;
    let build_app = || async {
        let mut registry = oteryn_ui::Registry::default();
        registry.login = enabled;
        let app =
            public_routes(pool.clone()).merge(crate::login_http::configured_router(pool.clone()));
        let app = crate::mfa_http::configured(app, pool.clone(), None).await?;
        let app = app.layer(middleware::from_fn_with_state(
            Shell {
                registry,
                sessions: SessionLayer::new(pool.clone()),
            },
            shell,
        ));
        let app = oteryn_web::register::configured(app);
        configured(oteryn_web::secure_public(app))
    };
    let app = build_app().await?;

    for (lang, title) in [("pl", "Zaloguj się"), ("en", "Sign in")] {
        let home_path = format!("/{lang}/");
        let path = format!("/{lang}/login");
        let home = app
            .clone()
            .oneshot(browser_request(&home_path, host).body(Body::empty())?)
            .await?;
        assert_eq!(home.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(home.into_body(), 128 * 1024).await?.to_vec())?;
        assert_eq!(html.contains(&format!("href=\"{path}\"")), enabled);

        let response = app
            .clone()
            .oneshot(browser_request(&path, host).body(Body::empty())?)
            .await?;
        if !enabled {
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            let response = app
                .clone()
                .oneshot(
                    browser_request(&path, host)
                        .method(Method::POST)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            continue;
        }
        let (guest, token, html) = form_page(response).await?;
        assert!(html.contains(&format!("<h1>{title}</h1>")));

        let email = format!("public-{lang}@example.test");
        let account: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at,created_at) VALUES($1,$2,'active',$3,now(),now()-interval '1 year') RETURNING id",
        )
        .bind(&email)
        .bind(oteryn_identity::password::hash("test password")?)
        .bind(lang)
        .fetch_one(pool)
        .await?;
        let post = |origin: &str, csrf: &str| {
            browser_request(&path, host)
                .method(Method::POST)
                .header(header::COOKIE, &guest)
                .header(header::ORIGIN, origin)
                .header("sec-fetch-site", "same-origin")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={csrf}&email={email}&password=test+password"
                )))
        };
        let other_scheme = if scheme == "https" { "http" } else { "https" };
        for (origin, csrf) in [
            (format!("https://{STAFF}"), token.as_str()),
            (format!("{other_scheme}://{host}"), token.as_str()),
            (format!("{origin}:8443"), token.as_str()),
            (origin.to_owned(), "wrong"),
        ] {
            let response = app.clone().oneshot(post(&origin, csrf)?).await?;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{origin}");
        }

        let session_count = || {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM web_sessions WHERE account_id=$1")
                .bind(account)
                .fetch_one(pool)
        };
        assert_eq!(session_count().await?, 0);
        let response = app.clone().oneshot(post(origin, &token)?).await?;
        assert_eq!(
            response.status(),
            StatusCode::FOUND,
            "{configured_origin}, {lang}"
        );
        assert_eq!(response.headers()[header::LOCATION], home_path);
        let authenticated = session_cookie(&response)?;
        assert_ne!(authenticated, guest);

        let rebuilt = build_app().await?;
        let response = rebuilt.clone().oneshot(post(origin, &token)?).await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = rebuilt
            .oneshot(
                browser_request(&path, host)
                    .header(header::COOKIE, authenticated)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[header::LOCATION], home_path);
        assert_eq!(session_count().await?, 1);
        let events: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM security_events WHERE account_id=$1 AND kind='login_succeeded'",
        )
        .bind(account)
        .fetch_one(pool)
        .await?;
        assert_eq!(events, 1);
    }
    db.close().await
}

async fn finish_mfa(
    app: &Router,
    pool: &PgPool,
    host: &str,
    sign_in: &str,
    email: &str,
    recovery_code: &str,
    destination: &str,
) -> TestResult<String> {
    let response = app
        .clone()
        .oneshot(browser_request(sign_in, host).body(Body::empty())?)
        .await?;
    let (cookie, csrf, html) = form_page(response).await?;
    if host != PUBLIC {
        assert_staff_layout(&html, "Admin panel sign-in");
    } else {
        assert!(html.contains("<title>Sign in · Oteryn</title>"));
        assert!(html.contains("id=\"portal-navigation\""));
        assert!(html.contains("<footer"));
        assert!(html.contains("href=\"/en/register\""));
    }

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
            .header(
                header::ORIGIN,
                format!(
                    "https://{}",
                    host.strip_suffix(":443")
                        .unwrap_or(host)
                        .to_ascii_lowercase()
                ),
            )
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(data))
    };
    let action = html
        .split_once("method=\"post\" action=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .ok_or("missing login form action")?
        .0;
    if host != PUBLIC {
        let other_tab = app
            .clone()
            .oneshot(
                browser_request("/en/login?next=%2Fadmin%2Fsystem", host)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(other_tab.status(), StatusCode::OK);
    }
    let form = serde_urlencoded::to_string([
        ("_csrf", csrf.as_str()),
        ("email", email),
        ("password", "test password"),
    ])?;
    let response = app.clone().oneshot(post(action, &cookie, form)?).await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let challenge = response.headers()[header::LOCATION].to_str()?.to_owned();
    let suffix = action.split_once('?').map_or("", |(_, query)| query);
    let expected = if suffix.starts_with("next=") && (host == PUBLIC || suffix != "next=%2Fadmin") {
        format!("/en/mfa/challenge?{suffix}")
    } else {
        "/en/mfa/challenge".to_owned()
    };
    assert_eq!(challenge, expected);
    let pending_cookie = session_cookie(&response)?;
    assert_ne!(pending_cookie, cookie);
    if host != PUBLIC {
        let raw = pending_cookie
            .split_once('=')
            .ok_or("pending session cookie")?
            .1;
        sqlx::query(
            "UPDATE web_sessions SET data=data||jsonb_build_object('identity.staff_return','/admin/system')
             WHERE id_hash=$1",
        )
        .bind(oteryn_identity::mfa::digest(raw))
        .execute(pool)
        .await?;
    }
    if host == PUBLIC && destination.contains("return_to=staff-invites") {
        assert_expired_confirmation_resumes_login(app, pool, &pending_cookie, destination).await?;
    }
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
    if host != PUBLIC {
        assert_staff_layout(&html, "Admin panel sign-in");
    } else {
        assert!(html.contains("<title>Account security · Oteryn</title>"));
        assert!(html.contains("id=\"portal-navigation\""));
    }
    if host == STAFF && destination == "/admin" {
        let public = app
            .clone()
            .oneshot(
                browser_request("/en/mfa/challenge", PUBLIC)
                    .header(header::COOKIE, &pending_cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(public.status(), StatusCode::FOUND);
        assert_eq!(public.headers()[header::LOCATION], "/en/login");
    }
    let csrf = csrf_token(&html)?;
    let data = serde_urlencoded::to_string([("_csrf", csrf), ("code", recovery_code)])?;
    let response = app
        .clone()
        .oneshot(post(&challenge, &pending_cookie, data)?)
        .await?;
    assert_eq!(
        response.status(),
        if host != PUBLIC {
            StatusCode::SEE_OTHER
        } else {
            StatusCode::FOUND
        }
    );
    assert_eq!(response.headers()[header::LOCATION], destination);
    if host == STAFF {
        let replay = app
            .clone()
            .oneshot(post(
                "/en/mfa/challenge",
                &pending_cookie,
                "_csrf=invalid".into(),
            )?)
            .await?;
        assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    }
    let authenticated_cookie = session_cookie(&response)?;
    assert_ne!(authenticated_cookie, pending_cookie);
    Ok(authenticated_cookie)
}

async fn assert_expired_confirmation_resumes_login(
    app: &Router,
    pool: &PgPool,
    cookie: &str,
    destination: &str,
) -> TestResult {
    let raw = cookie.split_once('=').ok_or("pending session cookie")?.1;
    let session = oteryn_identity::mfa::digest(raw);
    let expiry: time::OffsetDateTime = sqlx::query_scalar(
        "SELECT t.expires_at FROM account_mfa_tokens t JOIN web_sessions s
         ON t.token_hash=sha256(convert_to(s.data->>'mfa_pending','UTF8')) WHERE s.id_hash=$1",
    )
    .bind(&session)
    .fetch_one(pool)
    .await?;
    let update = |expiry| {
        sqlx::query(
            "UPDATE account_mfa_tokens t SET expires_at=$2 FROM web_sessions s
             WHERE t.token_hash=sha256(convert_to(s.data->>'mfa_pending','UTF8')) AND s.id_hash=$1",
        )
        .bind(&session)
        .bind(expiry)
        .execute(pool)
    };
    update(time::OffsetDateTime::now_utc() - time::Duration::seconds(1)).await?;
    let response = app
        .clone()
        .oneshot(
            browser_request("/en/mfa/challenge", PUBLIC)
                .header(header::COOKIE, cookie)
                .body(Body::empty())?,
        )
        .await?;
    update(expiry).await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let query = serde_urlencoded::to_string([("next", destination)])?;
    assert_eq!(
        response.headers()[header::LOCATION],
        format!("/en/login?{query}")
    );
    Ok(())
}

/// The portal browser stack, configured from the process environment.
async fn browser_app(
    pool: &PgPool,
    host: &str,
    include_credentials: bool,
    delivery: bool,
) -> TestResult<Router> {
    let identity = PortalIdentity::configured(pool.clone());
    let app = public_routes(pool.clone())
        .merge(oteryn_content::news::configured_router(pool.clone())?)
        .merge(oteryn_forum::router(
            pool.clone(),
            &mut oteryn_ui::Registry::default(),
        )?)
        .merge(oteryn_admin::web::router(
            pool.clone(),
            PanelConfig {
                admin_panel: true,
                host: host.to_owned(),
            },
            identity.clone(),
            identity,
        ))
        .merge(crate::login_http::configured_router(pool.clone()))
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
        )
        .merge(oteryn_admin::console::access::configured_router(
            pool.clone(),
        )?);
    let app = if include_credentials {
        app.merge(crate::credentials_http::configured_router(pool.clone(), false).0)
    } else {
        app
    };
    let app = app.merge(crate::credentials_http::configured_sanction_routes(
        pool.clone(),
    )?);
    let (pass_routes, _) = oteryn_minigames::pass::web::configured_router(pool.clone());
    let app = app.merge(pass_routes);
    let app = crate::mfa_http::configured(app, pool.clone(), None).await?;
    let mut registry = oteryn_ui::Registry::default();
    registry.login = oteryn_identity::login::enabled();
    registry.registration = delivery && registry.login;
    let login = registry.login;
    let app = app.layer(middleware::from_fn_with_state(
        Shell {
            registry,
            sessions: SessionLayer::new(pool.clone()),
        },
        shell,
    ));
    let app = oteryn_web::register::configured(app);
    let app = configured(crate::registration_delivery::admission(
        app, delivery, login,
    ))?;
    Ok(app)
}

#[tokio::test]
async fn postgres_shared_host_sign_in_returns_to_admin_destinations() -> TestResult {
    const CHILD: &str = "SHARED_HOST_BROWSER_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new(std::env::current_exe()?)
            .args([
                "postgres_shared_host_sign_in_returns_to_admin_destinations",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("OTERYN_ADMIN_PANEL", "true")
            .env("OTERYN_ADMIN_HOST", PUBLIC)
            .env("OTERYN_PUBLIC_ORIGIN", format!("https://{PUBLIC}"))
            .env("OTERYN_ACCOUNT_LOGIN", "true")
            .env("OTERYN_ACCOUNT_CREDENTIALS", "true")
            .env("OTERYN_ADMIN_CONSOLE", "true")
            .env("OTERYN_ACCOUNT_MFA", "true")
            .env("OTERYN_MFA_KEY", "07".repeat(32))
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
    let email = "shared-operator@example.test";
    let (_, _, codes) = enrolled_staff_operator(pool, email).await?;
    let mut codes = codes.iter();
    let app = browser_app(pool, PUBLIC, true, true).await?;

    let path = "/admin/roles?view=active";
    let response = app
        .clone()
        .oneshot(browser_request(path, PUBLIC).body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()[header::LOCATION].to_str()?;
    let query = location.strip_prefix("/login?").ok_or("admin sign-in")?;
    let sign_in = format!("/en/login?{query}");
    let code = codes.next().ok_or("code")?;
    finish_mfa(&app, pool, PUBLIC, &sign_in, email, code, path).await?;

    for rejected in [
        "/en/forum",
        "//outside.example.test/admin",
        "https://outside.example.test/admin",
        "/admin/../en/forum",
    ] {
        let query = serde_urlencoded::to_string([("next", rejected)])?;
        let sign_in = format!("/en/login?{query}");
        let code = codes.next().ok_or("code")?;
        finish_mfa(&app, pool, PUBLIC, &sign_in, email, code, "/en/").await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_staff_mfa_restart_preserves_only_admin_destinations() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = db.pool.clone();
    let app = layer(
        crate::mfa_http::compose(
            public_routes(pool.clone()),
            pool.clone(),
            Mfa::new(pool.clone(), [7; 32]),
            SessionLayer::new(pool),
            false,
        ),
        panel(true),
        None,
    );
    for (target, expected) in [
        (
            "%2Fen%2Fadmin%2Froles%2Fconfirm",
            "/en/login?next=%2Fen%2Fadmin%2Froles%2Fconfirm",
        ),
        ("%2F%2Fexternal.example", "/en/login"),
    ] {
        let path = format!("/en/mfa/challenge?next={target}");
        let response = app
            .clone()
            .oneshot(browser_request(&path, STAFF).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[header::LOCATION], expected);
        let rejected = app
            .clone()
            .oneshot(
                browser_request(&path, STAFF)
                    .method(Method::POST)
                    .header(header::ORIGIN, format!("https://{STAFF}"))
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("_csrf=expired&code=invalid"))?,
            )
            .await?;
        assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
        let html = String::from_utf8(to_bytes(rejected.into_body(), 64 * 1024).await?.to_vec())?;
        if expected.contains('?') {
            assert!(html.contains(&format!("href=\"{expected}\"")));
        } else {
            assert!(!html.contains("external.example"));
        }
    }
    db.close().await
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
            .env("OTERYN_ACCOUNT_CREDENTIALS", "true")
            .env("OTERYN_ADMIN_CONSOLE", "true")
            .env("OTERYN_SEASON_PASS_ENABLED", "true")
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
    let email = "operator@example.test";
    let (account, totp, codes) = enrolled_staff_operator(pool, email).await?;

    let app = browser_app(pool, STAFF, true, true).await?;
    let signup_off = browser_app(pool, STAFF, true, false).await?;
    for (router, delivery) in [(&app, true), (&signup_off, false)] {
        for host in [PUBLIC, STAFF] {
            for (path, lang) in [
                ("/login", "en"),
                ("/en/login", "en"),
                ("/pl/login", "pl"),
                ("/mfa/login", "en"),
                ("/en/mfa/login", "en"),
                ("/pl/mfa/login", "pl"),
            ] {
                let response = router
                    .clone()
                    .oneshot(browser_request(path, host).body(Body::empty())?)
                    .await?;
                let (_, _, html) = form_page(response).await?;
                assert!(
                    html.contains(&format!("action=\"/{lang}/login\"")),
                    "{host}{path}"
                );
                let link = format!("href=\"/{lang}/register\"");
                if host == PUBLIC && delivery {
                    assert!(
                        html.contains(&format!("class=\"op-button\" {link}")),
                        "{host}{path}"
                    );
                } else {
                    assert!(!html.contains(&link), "{host}{path}");
                }
            }
            if host == STAFF || !delivery {
                let status = if host == STAFF {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                };
                for path in ["/en/register", "/pl/register"] {
                    let response = router
                        .clone()
                        .oneshot(browser_request(path, host).body(Body::empty())?)
                        .await?;
                    assert_eq!(response.status(), status, "{host}{path}");
                }
            }
        }
    }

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
        email,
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
    let dashboard = String::from_utf8(to_bytes(admin.into_body(), 128 * 1024).await?.to_vec())?;
    // The configured navigation renders the publication link; see
    // `postgres_staff_pass_publication_from_dashboard`. The retired route stays unlinked.
    assert!(!dashboard.contains("href=\"/en/pass/operator\""));
    let pass = app
        .clone()
        .oneshot(
            browser_request("/en/admin/pass/operator", STAFF)
                .header(header::COOKIE, &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(pass.status(), StatusCode::OK);
    let pass_html = String::from_utf8(to_bytes(pass.into_body(), 128 * 1024).await?.to_vec())?;
    assert!(pass_html.contains("href=\"/admin?lang=en\""));
    staff_links_use_public_origin(&app, pool, account, &cookie).await?;
    let staff_only = browser_app(pool, STAFF, false, true).await?;
    let cookie =
        postgres_staff_sanction_confirmation(&staff_only, &app, pool, account, cookie, &totp)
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

    // Device revocation and enforcement exercise a separate operator's proof
    // sequence. The two locales above still test replay on the same account.
    let email = "device-operator@example.test";
    let (account, totp, codes) = enrolled_staff_operator(pool, email).await?;
    let mut codes = codes.iter();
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

    let path = "/admin/roles?view=active";
    let response = app
        .clone()
        .oneshot(browser_request(path, STAFF).body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()[header::LOCATION].to_str()?;
    let cookie = finish_mfa(
        &app,
        pool,
        "STAFF.example.test:443",
        location,
        email,
        codes.next().ok_or("code")?,
        path,
    )
    .await?;
    for rejected in ["/en/news", "https://outside.example.test/admin"] {
        let query = serde_urlencoded::to_string([("next", rejected)])?;
        finish_mfa(
            &app,
            pool,
            STAFF,
            &format!("/en/login?{query}"),
            email,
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
        email,
        codes.next().ok_or("code")?,
        "/en/",
    )
    .await?;
    let code = fresh_confirmation_code(pool, account, &totp).await?;
    check_native_device_controls(&app, &cookie, &public_cookie, family, &code).await?;
    let revoked: bool =
        sqlx::query_scalar("SELECT revoked_at IS NOT NULL FROM device_sessions WHERE id=$1")
            .bind(family)
            .fetch_one(pool)
            .await?;
    assert!(revoked);
    for (host, admin, news) in [
        (STAFF, StatusCode::SEE_OTHER, StatusCode::NOT_FOUND),
        (
            "staff.example.test:443",
            StatusCode::SEE_OTHER,
            StatusCode::NOT_FOUND,
        ),
        (
            "staff.example.test:444",
            StatusCode::NOT_FOUND,
            StatusCode::OK,
        ),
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
    let removed = sqlx::query(
        "DELETE FROM account_roles WHERE account_id=$1
         AND role_id=(SELECT id FROM roles WHERE key='game_master_senior')",
    )
    .bind(account)
    .execute(pool)
    .await?;
    assert_eq!(removed.rows_affected(), 1);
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
    let code = fresh_confirmation_code(pool, account, &totp).await?;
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
                        "_csrf={token}&current_password={password}&totp={code}"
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

async fn staff_links_use_public_origin(
    app: &Router,
    pool: &PgPool,
    account: uuid::Uuid,
    cookie: &str,
) -> TestResult {
    let (reply, article): (uuid::Uuid, uuid::Uuid) = sqlx::query_as(
        "WITH article AS (
            INSERT INTO news(slug,title,body,published_at)
            VALUES('staff-link-example','Publication','Body',now()) RETURNING id
         )
         INSERT INTO news_discussion_replies(news_id,author_id,body)
         SELECT id,$1,'Discussion reply' FROM article RETURNING id,news_id",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;
    sqlx::query("INSERT INTO forum_profiles(account_id,public_handle) VALUES($1,'ExampleAuthor')")
        .bind(account)
        .execute(pool)
        .await?;
    let thread: uuid::Uuid = sqlx::query_scalar(
        "WITH board AS (
            INSERT INTO forum_boards(name_pl,name_en,position,visibility)
            VALUES('Ogólne','General',1,'public') RETURNING id
         )
         INSERT INTO forum_threads(board_id,author_id,title,last_position)
         SELECT id,$1,'Example thread',1 FROM board RETURNING id",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO forum_posts(thread_id,author_id,position,body) VALUES($1,$2,1,'Example post')",
    )
    .bind(thread)
    .bind(account)
    .execute(pool)
    .await?;
    for (staff_url, public_path) in [
        (
            format!("/admin/news/discussions/{reply}"),
            format!("/en/news/staff-link-example/discussion?article_id={article}"),
        ),
        (
            format!("/admin/forum/threads/{thread}?lang=en"),
            "/en/forum/profiles/ExampleAuthor".to_owned(),
        ),
    ] {
        let page = app
            .clone()
            .oneshot(
                browser_request(&staff_url, STAFF)
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(page.status(), StatusCode::OK, "{staff_url}");
        let html = String::from_utf8(to_bytes(page.into_body(), 128 * 1024).await?.to_vec())?;
        assert!(
            html.contains(&format!("href=\"https://{PUBLIC}{public_path}\"")),
            "{staff_url}"
        );
        let visitor = app
            .clone()
            .oneshot(browser_request(&public_path, PUBLIC).body(Body::empty())?)
            .await?;
        assert_eq!(visitor.status(), StatusCode::OK);
        let blocked = app
            .clone()
            .oneshot(browser_request(&public_path, STAFF).body(Body::empty())?)
            .await?;
        assert_eq!(blocked.status(), StatusCode::NOT_FOUND);
    }
    Ok(())
}

async fn postgres_staff_sanction_confirmation(
    app: &Router,
    credentials_app: &Router,
    pool: &PgPool,
    account: uuid::Uuid,
    mut cookie: String,
    totp: &totp_rs::Totp,
) -> TestResult<String> {
    let (target, report): (uuid::Uuid, uuid::Uuid) = sqlx::query_as(
        "WITH subject AS (
             INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES('subject@example.test','test','active','en',now()) RETURNING id
         ), w AS (INSERT INTO world_status(id,name) VALUES(uuidv7(),'Review world') RETURNING id),
         t AS (INSERT INTO admin_sanction_review_targets(world_id,account_id,character_id)
             SELECT w.id,subject.id,uuidv7() FROM w,subject RETURNING id),
         r AS (INSERT INTO player_reports(reporter_account_id,request_key,report_type,category,target_reference)
             SELECT id,uuidv7(),'player','conduct',id::text FROM subject RETURNING id)
         SELECT t.id,r.id FROM t,r",
    )
    .fetch_one(pool).await?;
    sqlx::query("INSERT INTO admin_sanction_review_grants(staff_id,target_id) VALUES($1,$2)")
        .bind(account)
        .bind(target)
        .execute(pool)
        .await?;
    let get = |path: &str, cookie: &str| {
        browser_request(path, STAFF)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
    };
    let post = |path: &str, cookie: &str, body: String| {
        browser_request(path, STAFF)
            .method(Method::POST)
            .header(header::COOKIE, cookie)
            .header(header::ORIGIN, format!("https://{STAFF}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
    };
    let mut review = None;
    let mut previous_code = None;
    for lang in ["en", "pl"] {
        let path = "/admin/console/sanctions";
        let detail = match review {
            Some(id) => format!("{path}?lang={lang}&id={id}"),
            None => format!("{path}?lang={lang}"),
        };
        let confirmation = oteryn_identity::navigation::sanction_review_path(
            oteryn_identity::navigation::SANCTION_CONFIRMATION_PATH,
            lang,
            review,
            None,
        );
        let before = app.clone().oneshot(get(&detail, &cookie)?).await?;
        assert_eq!(before.status(), StatusCode::OK);
        let before = String::from_utf8(to_bytes(before.into_body(), 128 * 1024).await?.to_vec())?;
        assert!(before.contains(&confirmation.replace('&', "&#38;")));
        let page = app.clone().oneshot(get(&confirmation, &cookie)?).await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(page.into_body(), 128 * 1024).await?.to_vec())?;
        let csrf = csrf_token(&html)?;
        assert!(html.contains("name=\"totp\""));
        let data = |password, code| {
            let mut fields = vec![("_csrf", csrf), ("current_password", password)];
            if let Some(code) = code {
                fields.push(("totp", code));
            }
            serde_urlencoded::to_string(fields)
        };
        for (password, code) in [
            ("wrong", None),
            ("test password", previous_code.as_deref()),
            ("test password", Some("invalid")),
        ] {
            let refused = app
                .clone()
                .oneshot(post(&confirmation, &cookie, data(password, code)?)?)
                .await?;
            assert_eq!(refused.headers()[header::LOCATION], confirmation);
            assert!(refused.headers().get(header::SET_COOKIE).is_none());
        }
        for denied in [
            "/en/account/sudo?return_to=export",
            "/en/account/sudo?return_to=sanction-reviews&review=invalid",
        ] {
            assert_eq!(
                credentials_app
                    .clone()
                    .oneshot(get(denied, &cookie)?)
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );
        }
        for invalid in [
            "/admin/console/sanctions/confirm?lang=en&id=invalid",
            "/admin/console/sanctions/confirm?lang=invalid",
        ] {
            assert_eq!(
                app.clone().oneshot(get(invalid, &cookie)?).await?.status(),
                StatusCode::BAD_REQUEST
            );
        }
        let code = fresh_confirmation_code(pool, account, totp).await?;
        let confirmed = app
            .clone()
            .oneshot(post(
                &confirmation,
                &cookie,
                data("test password", Some(&code))?,
            )?)
            .await?;
        previous_code = Some(code);
        assert_eq!(confirmed.status(), StatusCode::FOUND);
        assert_eq!(confirmed.headers()[header::LOCATION], detail);
        let rotated = session_cookie(&confirmed)?;
        assert_ne!(rotated, cookie);
        cookie = rotated;
        let next = app.clone().oneshot(get(&detail, &cookie)?).await?;
        assert_eq!(next.status(), StatusCode::OK);
        let next = String::from_utf8(to_bytes(next.into_body(), 128 * 1024).await?.to_vec())?;
        assert!(!next.contains("/admin/console/sanctions/confirm"));
        if review.is_none() {
            let form = serde_urlencoded::to_string([
                ("_csrf", csrf_token(&next)?.to_owned()),
                ("lang", lang.to_owned()),
                ("target", target.to_string()),
                ("report", report.to_string()),
                ("kind", "ban".to_owned()),
                ("reason", "conduct".to_owned()),
                ("expires", String::new()),
            ])?;
            let applied = app.clone().oneshot(post(path, &cookie, form)?).await?;
            assert_eq!(applied.status(), StatusCode::SEE_OTHER);
            review = Some(
                applied.headers()[header::LOCATION]
                    .to_str()?
                    .split_once("&id=")
                    .ok_or("missing review id")?
                    .1
                    .parse::<uuid::Uuid>()?,
            );
            // Expire the confirmation on this browser session before repeating in Polish.
            sqlx::query("UPDATE web_sessions SET sudo_until=NULL WHERE account_id=$1")
                .bind(account)
                .execute(pool)
                .await?;
        }
    }
    Ok(cookie)
}

#[tokio::test]
async fn postgres_staff_host_reauth_replaces_a_stale_proof() -> TestResult {
    const CHILD: &str = "STAFF_HOST_REAUTH_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "staff_host::tests::postgres_staff_host_reauth_replaces_a_stale_proof",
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
    let email = "operator@example.test";
    let (account, _, codes) = enrolled_staff_operator(pool, email).await?;
    let identity = PortalIdentity::configured(pool.clone());
    let app = public_routes(pool.clone())
        .merge(oteryn_admin::web::router(
            pool.clone(),
            panel(true),
            identity.clone(),
            identity,
        ))
        .merge(crate::login_http::configured_router(pool.clone()));
    let app = crate::mfa_http::configured(app, pool.clone(), None).await?;
    let app = app.layer(middleware::from_fn_with_state(
        Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: SessionLayer::new(pool.clone()),
        },
        shell,
    ));
    let app = crate::registration_delivery::admission(app, true, true);
    let app = configured(oteryn_web::register::configured(app))?;
    let sign_in = "/en/login?next=%2Fadmin%2Froles";
    let cookie = finish_mfa(&app, pool, STAFF, sign_in, email, &codes[0], "/admin/roles").await?;
    let get = |path: &str, cookie: &str| -> TestResult<Request<Body>> {
        Ok(browser_request(path, STAFF)
            .header(header::COOKIE, cookie)
            .body(Body::empty())?)
    };
    let response = app.clone().oneshot(get(sign_in, &cookie)?).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/admin/roles");

    // The browser session stays live while its staff MFA grant expires.
    let expired = sqlx::query(
        "UPDATE account_mfa_tokens SET expires_at=clock_timestamp() WHERE account_id=$1",
    )
    .bind(account)
    .execute(pool)
    .await?;
    assert!(expired.rows_affected() > 0);
    let refused = app.clone().oneshot(get("/admin/roles", &cookie)?).await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);

    let response = app.clone().oneshot(get(sign_in, &cookie)?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
    assert_staff_layout(&html, "Admin panel sign-in");
    let form = serde_urlencoded::to_string([
        ("_csrf", csrf_token(&html)?),
        ("email", email),
        ("password", "test password"),
    ])?;
    let post = |path: &str, cookie: &str, data: String| {
        browser_request(path, STAFF)
            .method(Method::POST)
            .header(header::COOKIE, cookie)
            .header(header::ORIGIN, format!("https://{STAFF}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(data))
    };
    let response = app
        .clone()
        .oneshot(post(sign_in, &cookie, form.clone())?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let challenge = response.headers()[header::LOCATION].to_str()?.to_owned();
    assert_eq!(challenge, "/en/mfa/challenge?next=%2Fadmin%2Froles");
    let refused = app.clone().oneshot(post(sign_in, &cookie, form)?).await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let html = String::from_utf8(to_bytes(refused.into_body(), 128 * 1024).await?.to_vec())?;
    assert!(html.contains(&format!("href=\"{sign_in}\"")));
    let pending = session_cookie(&response)?;
    assert_ne!(pending, cookie);
    let response = app
        .clone()
        .oneshot(get("/en/mfa/challenge", &pending)?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
    let data = serde_urlencoded::to_string([("_csrf", csrf_token(&html)?), ("code", &codes[1])])?;
    assert!(html.contains(&format!("action=\"{challenge}\"")));
    let response = app
        .clone()
        .oneshot(post(&challenge, &pending, data.clone())?)
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/admin/roles");
    let fresh = session_cookie(&response)?;
    let refused = app
        .clone()
        .oneshot(post(&challenge, &pending, data)?)
        .await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let html = String::from_utf8(to_bytes(refused.into_body(), 128 * 1024).await?.to_vec())?;
    assert!(html.contains(&format!("href=\"{sign_in}\"")));
    let panel = app.clone().oneshot(get("/admin/roles", &fresh)?).await?;
    assert_eq!(panel.status(), StatusCode::OK);
    let stale = app.clone().oneshot(get("/admin/roles", &cookie)?).await?;
    assert_ne!(stale.status(), StatusCode::OK);

    // A session left behind by a security-generation change is replaced, not used as the actor.
    let bumped = sqlx::query(
        "UPDATE web_sessions SET authorization_generation=authorization_generation-1
         WHERE account_id=$1",
    )
    .bind(account)
    .execute(pool)
    .await?;
    assert!(bumped.rows_affected() > 0);
    let response = app.clone().oneshot(get(sign_in, &fresh)?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
    let form = serde_urlencoded::to_string([
        ("_csrf", csrf_token(&html)?),
        ("email", email),
        ("password", "test password"),
    ])?;
    let response = app
        .clone()
        .oneshot(
            browser_request(sign_in, STAFF)
                .method(Method::POST)
                .header(header::COOKIE, &fresh)
                .header(header::ORIGIN, format!("https://{STAFF}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        response.headers()[header::LOCATION],
        "/en/mfa/challenge?next=%2Fadmin%2Froles"
    );
    db.close().await?;
    Ok(())
}

async fn enrolled_staff_operator(
    pool: &PgPool,
    email: &str,
) -> TestResult<(uuid::Uuid, totp_rs::Totp, Vec<String>)> {
    let account = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES($1,$2,'active','en',now()) RETURNING id",
    )
    .bind(email)
    .bind(oteryn_identity::password::hash("test password")?)
    .fetch_one(pool)
    .await?;
    let (totp, codes) = enroll_confirmation_totp(pool, account).await?;
    let grants = sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
         SELECT $1,id FROM roles WHERE key IN ('platform_admin','game_master_senior')",
    )
    .bind(account)
    .execute(pool)
    .await?;
    assert_eq!(grants.rows_affected(), 2);
    Ok((account, totp, codes))
}

async fn enroll_confirmation_totp(
    pool: &PgPool,
    account: uuid::Uuid,
) -> TestResult<(totp_rs::Totp, Vec<String>)> {
    let mfa = Mfa::configured(pool.clone())?;
    let enrollment = mfa
        .enroll(account, "test password")
        .await?
        .ok_or("enrollment")?;
    let secret = totp_rs::Secret::try_from_base32(&enrollment.secret)?;
    let totp = totp_rs::Builder::new().with_secret(secret).build()?;
    let now = oteryn_db::test_support::unix_seconds_early_in_totp_step().await;
    let code = totp.generate(now.saturating_sub(30)).to_string();
    let codes = mfa
        .confirm(account, "test password", &code)
        .await?
        .ok_or("confirmation")?;
    Ok((totp, codes))
}

async fn fresh_confirmation_code(
    pool: &PgPool,
    account: uuid::Uuid,
    totp: &totp_rs::Totp,
) -> TestResult<String> {
    let last_step: i64 =
        sqlx::query_scalar("SELECT last_step FROM account_mfa_totp WHERE account_id=$1")
            .bind(account)
            .fetch_one(pool)
            .await?;
    let period = totp.step();
    let current = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() / period;
    let step = current.max(u64::try_from(last_step + 1)?);
    // Enrollment consumes the previous step. Each operator uses at most two
    // further codes, so the current and forward-skew steps suffice.
    if step > current + 1 {
        return Err("staff fixture exhausted its unused TOTP steps".into());
    }
    Ok(totp.generate(step * period).to_string())
}

#[test]
fn the_public_host_is_not_a_dedicated_staff_host() {
    let shares = shares_public_host;
    assert!(shares("localhost:18443", Some("https://localhost:18443")));
    assert!(shares("Portal.Example", Some("https://portal.example/")));
    assert!(shares("portal.example:443", Some("https://Portal.example")));
    assert!(!shares("staff.example", Some("https://portal.example")));
    assert!(!shares("staff.example", None));
    assert!(!shares("", Some("https://portal.example")));
}

#[tokio::test]
async fn auth_regression_login_recovery_links_follow_locales_hosts_and_flags() -> TestResult {
    use crate::login_http::RecoveryLinks;
    use oteryn_identity::recovery_key::{Enabled, FEATURE, FeatureFlags};
    use oteryn_identity::reset::DeliveryKey;

    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    for mfa in [false, true] {
        for enabled in [false, true] {
            let pool = db.pool.clone();
            let sessions = SessionLayer::new(pool.clone());
            let mut app = public_routes(pool.clone()).merge(crate::login_http::router(
                pool.clone(),
                true,
                sessions.clone(),
            ));
            if mfa {
                app = crate::mfa_http::compose(
                    app,
                    pool.clone(),
                    Mfa::new(pool.clone(), [7; 32]),
                    sessions.clone(),
                    false,
                );
            }
            if enabled {
                app = app.merge(
                    crate::reset_http::router(
                        pool.clone(),
                        Some(DeliveryKey::parse(&"11".repeat(32)).ok_or("delivery key")?),
                        sessions,
                        Enabled(true),
                        true,
                    )
                    .layer(axum::Extension(oteryn_identity::login::BrowserLogin(true))),
                );
            }
            let flags = if enabled {
                FeatureFlags::from([FEATURE.to_owned()])
            } else {
                FeatureFlags::new()
            };
            let app = layer(
                app.layer(axum::Extension(flags))
                    .layer(axum::Extension(RecoveryLinks {
                        password: enabled,
                        email: enabled,
                        ..RecoveryLinks::default()
                    })),
                panel(true),
                None,
            );
            for (locale, label) in [
                ("en", "Forgot your password?"),
                ("pl", "Nie pamiętasz hasła?"),
            ] {
                for host in [STAFF, PUBLIC] {
                    let page = app
                        .clone()
                        .oneshot(
                            browser_request(&format!("/{locale}/login"), host)
                                .body(Body::empty())?,
                        )
                        .await?;
                    assert_eq!(page.status(), StatusCode::OK);
                    let html =
                        String::from_utf8(to_bytes(page.into_body(), 100_000).await?.to_vec())?;
                    for (path, shown) in [
                        ("forgot-password", enabled),
                        ("recovery-key", enabled),
                        ("mfa/disable", enabled && mfa),
                        ("email-change/recover", enabled && host == PUBLIC),
                    ] {
                        assert_eq!(
                            html.contains(&format!("href=\"/{locale}/{path}\"")),
                            shown,
                            "{locale} {host} {path}"
                        );
                    }
                    assert_eq!(html.contains(label), enabled);
                    if enabled {
                        let forgot = app
                            .clone()
                            .oneshot(
                                browser_request(&format!("/{locale}/forgot-password"), host)
                                    .body(Body::empty())?,
                            )
                            .await?;
                        assert_eq!(forgot.status(), StatusCode::OK);
                    }
                }
            }
        }
    }
    db.close().await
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
    let (totp, _) = enroll_confirmation_totp(pool, account).await?;
    let grant = random_token()?;
    let generation: Uuid =
        sqlx::query_scalar("SELECT generation FROM account_mfa_totp WHERE account_id=$1")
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

    let code = fresh_confirmation_code(pool, account, &totp).await?;
    let response = app
        .clone()
        .oneshot(post(&confirm, &cookie, format!("{correct}&totp={code}"))?)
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

async fn check_native_device_controls(
    app: &Router,
    staff_cookie: &str,
    public_cookie: &str,
    family: uuid::Uuid,
    totp: &str,
) -> TestResult {
    let revoke = "/en/mfa/native-devices";
    let sudo = "/en/account/sudo";
    for (host, cookie) in [(STAFF, staff_cookie), (PUBLIC, public_cookie)] {
        // The public browser has its own source budget.
        let request = |path: &str| {
            let mut request = browser_request(path, host);
            if host == PUBLIC {
                request = request.extension(ConnectInfo(SocketAddr::from(([192, 0, 2, 2], 1234))));
            }
            request
        };
        let get = |path, cookie: &str| {
            request(path)
                .header(header::COOKIE, cookie)
                .body(Body::empty())
        };
        let post = |path: &str, cookie: &str, data: String| {
            request(path)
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
                    "_csrf={}&current_password=test+password&totp={totp}",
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

#[tokio::test]
async fn postgres_shared_host_mfa_returns_to_validated_admin_destinations() -> TestResult {
    const CHILD: &str = "SHARED_STAFF_HOST_BROWSER_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new(std::env::current_exe()?)
            .args([
                "postgres_shared_host_mfa_returns_to_validated_admin_destinations",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("OTERYN_ADMIN_PANEL", "true")
            .env("OTERYN_ADMIN_HOST", PUBLIC)
            .env("OTERYN_PUBLIC_ORIGIN", format!("https://{PUBLIC}"))
            .env("OTERYN_ACCOUNT_LOGIN", "true")
            .env("OTERYN_ACCOUNT_CREDENTIALS", "true")
            .env("OTERYN_ADMIN_CONSOLE", "true")
            .env("OTERYN_ACCOUNT_MFA", "true")
            .env("OTERYN_MFA_KEY", "07".repeat(32))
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
    let email = "shared-operator@example.test";
    let (account, totp, codes) = enrolled_staff_operator(pool, email).await?;
    let config = PanelConfig {
        admin_panel: true,
        host: PUBLIC.to_owned(),
    };
    let identity = PortalIdentity::configured(pool.clone());
    let app = public_routes(pool.clone())
        .merge(oteryn_admin::web::router(
            pool.clone(),
            config,
            identity.clone(),
            identity,
        ))
        .merge(crate::login_http::configured_router(pool.clone()))
        .merge(crate::credentials_http::configured_router(pool.clone(), false).0)
        .merge(oteryn_admin::web::configured_guard(
            crate::credentials_http::staff_confirmation_routes(pool.clone()),
            pool.clone(),
            oteryn_admin::rbac::Permission::GrantRoles,
        )?);
    let app = crate::mfa_http::configured(app, pool.clone(), None).await?;
    let app = app.layer(middleware::from_fn_with_state(
        Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: SessionLayer::new(pool.clone()),
        },
        shell,
    ));
    let app = crate::registration_delivery::admission(app, true, true);
    let app = configured(oteryn_web::register::configured(app))?;
    let mut codes = codes.iter();

    for lang in ["en", "pl"] {
        let approval = uuid::Uuid::now_v7();
        let before = uuid::Uuid::now_v7();
        let confirm = format!(
            "/{lang}/admin/roles/confirm?return_to=staff-invites&approval={approval}&before={before}"
        );
        let response = app
            .clone()
            .oneshot(browser_request(&confirm, PUBLIC).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let location = response.headers()[header::LOCATION].to_str()?.to_owned();
        assert_eq!(
            location,
            format!(
                "/login?{}",
                serde_urlencoded::to_string([("next", confirm.as_str())])?
            )
        );
        let cookie = finish_mfa(
            &app,
            pool,
            PUBLIC,
            &location,
            email,
            codes.next().ok_or("code")?,
            &confirm,
        )
        .await?;
        let page = app
            .clone()
            .oneshot(
                browser_request(&confirm, PUBLIC)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(page.into_body(), 128 * 1024).await?.to_vec())?;
        assert!(html.contains(&format!(
            "href=\"/admin/staff-invites?lang={lang}&#38;approval={approval}&#38;before={before}\""
        )));
        let resumed = app
            .clone()
            .oneshot(
                browser_request(&location, PUBLIC)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(resumed.status(), StatusCode::FOUND);
        assert_eq!(resumed.headers()[header::LOCATION], confirm);
        let csrf = csrf_token(&html)?;
        let code = fresh_confirmation_code(pool, account, &totp).await?;
        for (submitted_csrf, password, status, destination) in [
            ("invalid", "test password", StatusCode::FORBIDDEN, None),
            (csrf, "invalid", StatusCode::FOUND, Some(confirm.clone())),
            (
                csrf,
                "test password",
                StatusCode::FOUND,
                Some(format!(
                    "/admin/staff-invites?lang={lang}&approval={approval}&before={before}"
                )),
            ),
        ] {
            let response = app
                .clone()
                .oneshot(
                    browser_request(&confirm, PUBLIC)
                        .method(Method::POST)
                        .header(header::COOKIE, &cookie)
                        .header(header::ORIGIN, format!("https://{PUBLIC}"))
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(Body::from(serde_urlencoded::to_string([
                            ("_csrf", submitted_csrf),
                            ("current_password", password),
                            ("totp", code.as_str()),
                        ])?))?,
                )
                .await?;
            assert_eq!(response.status(), status);
            assert_eq!(
                response
                    .headers()
                    .get(header::LOCATION)
                    .map(|value| value.to_str())
                    .transpose()?,
                destination.as_deref()
            );
        }
    }

    // Other validated admin destinations also survive; rejected ones fall
    // back to the public sign-in return.
    for (sign_in, destination) in [
        ("/en/login?next=%2Fadmin%2Fsystem", "/admin/system"),
        (
            "/en/login?next=%2Fpl%2Fadmin%2Fconsole%2Fapprovals",
            "/pl/admin/console/approvals",
        ),
        ("/en/login?next=%2Fen%2Fforum", "/en/"),
    ] {
        finish_mfa(
            &app,
            pool,
            PUBLIC,
            sign_in,
            email,
            codes.next().ok_or("code")?,
            destination,
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn staff_host_admits_localized_mfa_code_replacement() -> TestResult {
    let paths = [
        "/en/mfa/manage",
        "/pl/mfa/manage",
        "/en/mfa/replace/confirm",
        "/pl/mfa/replace/confirm",
    ];
    let mut routes = Router::new();
    for path in paths {
        routes = routes.route(
            path,
            axum::routing::post(
                |axum::Extension(staff): axum::Extension<StaffHost>| async move {
                    assert_eq!(staff.origin, format!("https://{STAFF}"));
                    StatusCode::OK
                },
            ),
        );
    }
    let app = layer(routes, panel(true), None);
    for path in paths {
        let response = app
            .clone()
            .oneshot(
                browser_request(path, STAFF)
                    .method(Method::POST)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
    Ok(())
}

/// Runs `test` again in a child process with the shared-host staff flags.
fn shared_staff_child(test: &str) -> TestResult<bool> {
    const CHILD: &str = "SHARED_STAFF_DESTINATION_TEST_CHILD";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        return Ok(true);
    }
    let result = std::process::Command::new(std::env::current_exe()?)
        .arg(format!("staff_host::tests::{test}"))
        .args(["--exact", "--nocapture"])
        .env(CHILD, test)
        .env("OTERYN_ADMIN_PANEL", "true")
        .env("OTERYN_ADMIN_HOST", PUBLIC)
        .env("OTERYN_PUBLIC_ORIGIN", format!("https://{PUBLIC}"))
        .env("OTERYN_ACCOUNT_LOGIN", "true")
        .env("OTERYN_ACCOUNT_CREDENTIALS", "true")
        .env("OTERYN_ADMIN_CONSOLE", "true")
        .env("OTERYN_ACCOUNT_MFA", "true")
        .env("OTERYN_MFA_KEY", "07".repeat(32))
        .env("OTERYN_ENV", "testing")
        .env("APP_ENV", "testing")
        .status()?;
    assert!(result.success(), "{test}");
    Ok(false)
}

fn staff_login_url(locale: &str, destination: &str) -> TestResult<String> {
    let query = serde_urlencoded::to_string([("next", destination)])?;
    Ok(format!("/{locale}/login?{query}"))
}

/// Opens a sign-in page and returns its cookie, CSRF token and form action.
async fn open_staff_login(
    app: &Router,
    path: &str,
    cookie: Option<&str>,
) -> TestResult<(String, String, String)> {
    let mut request = browser_request(path, PUBLIC);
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
    let action = html
        .split_once("method=\"post\" action=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .ok_or("missing login form action")?
        .0
        .to_owned();
    Ok((cookie, csrf_token(&html)?.to_owned(), action))
}

fn staff_form_post(path: &str, cookie: &str, fields: &[(&str, &str)]) -> TestResult<Request<Body>> {
    Ok(browser_request(path, PUBLIC)
        .method(Method::POST)
        .header(header::COOKIE, cookie)
        .header(header::ORIGIN, format!("https://{PUBLIC}"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(serde_urlencoded::to_string(fields)?))?)
}

fn staff_password_post(
    form: &(String, String, String),
    email: &str,
    password: &str,
) -> TestResult<Request<Body>> {
    let (cookie, csrf, action) = form;
    staff_form_post(
        action,
        cookie,
        &[("_csrf", csrf), ("email", email), ("password", password)],
    )
}

async fn staff_challenge_csrf(app: &Router, path: &str, cookie: &str) -> TestResult<String> {
    let response = app
        .clone()
        .oneshot(
            browser_request(path, PUBLIC)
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
    if !shared_staff_child("postgres_pending_staff_mfa_keeps_destination_after_another_login_get")?
    {
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let email = "pending-operator@example.test";
    let (account, _, codes) = enrolled_staff_operator(&db.pool, email).await?;
    let app = browser_app(&db.pool, PUBLIC, true, true).await?;
    let destination = "/en/admin/roles/confirm?view=active";
    let other = "/pl/admin/roles/confirm?view=pending";
    let sign_in = staff_login_url("en", destination)?;
    let form = open_staff_login(&app, &sign_in, None).await?;
    let bad = app
        .clone()
        .oneshot(staff_password_post(&form, email, "wrong password")?)
        .await?;
    assert_eq!(bad.status(), StatusCode::FOUND);
    // The refusal returns to the same form, which still carries the destination.
    let retry_path = bad.headers()[header::LOCATION].to_str()?.to_owned();
    assert_eq!(retry_path, sign_in);
    let retry = open_staff_login(&app, &retry_path, Some(&form.0)).await?;
    let response = app
        .clone()
        .oneshot(staff_password_post(&retry, email, "test password")?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let challenge = response.headers()[header::LOCATION].to_str()?.to_owned();
    // The shared host carries the staff destination on the challenge URL.
    assert_eq!(
        challenge,
        format!(
            "/en/mfa/challenge?{}",
            serde_urlencoded::to_string([("next", destination)])?
        )
    );
    let cookie = session_cookie(&response)?;
    // Another tab opens a sign-in page for a different destination meanwhile.
    open_staff_login(&app, &staff_login_url("pl", other)?, Some(&cookie)).await?;

    let csrf = staff_challenge_csrf(&app, &challenge, &cookie).await?;
    let submit = |code: &str, csrf: &str| {
        staff_form_post(&challenge, &cookie, &[("_csrf", csrf), ("code", code)])
    };
    let invalid = app.clone().oneshot(submit("000000", &csrf)?).await?;
    assert_eq!(invalid.status(), StatusCode::FOUND);
    assert_eq!(invalid.headers()[header::LOCATION], challenge.as_str());
    let refused = app.clone().oneshot(submit(&codes[0], "invalid")?).await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let success = app.clone().oneshot(submit(&codes[0], &csrf)?).await?;
    assert_eq!(success.status(), StatusCode::FOUND);
    assert_eq!(success.headers()[header::LOCATION], destination);
    let authenticated = session_cookie(&success)?;
    let stored: (Option<uuid::Uuid>, Option<String>) = sqlx::query_as(
        "SELECT account_id,data->>'identity.staff_return' FROM web_sessions WHERE id_hash=$1",
    )
    .bind(oteryn_identity::mfa::digest(
        authenticated.split_once('=').ok_or("session cookie")?.1,
    ))
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(stored, (Some(account), None));
    let replay = app.clone().oneshot(submit(&codes[0], &csrf)?).await?;
    assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    assert!(session_cookie(&replay).is_err());
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_expired_staff_challenge_restarts_at_the_original_login() -> TestResult {
    if !shared_staff_child("postgres_expired_staff_challenge_restarts_at_the_original_login")? {
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let email = "expired-operator@example.test";
    let (account, _, codes) = enrolled_staff_operator(&db.pool, email).await?;
    let app = browser_app(&db.pool, PUBLIC, true, true).await?;
    let destination = "/pl/admin/roles/confirm?view=active";
    let sign_in = staff_login_url("pl", destination)?;
    let form = open_staff_login(&app, &sign_in, None).await?;
    let response = app
        .clone()
        .oneshot(staff_password_post(&form, email, "test password")?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let cookie = session_cookie(&response)?;
    let challenge = "/pl/mfa/challenge";
    let csrf = staff_challenge_csrf(&app, challenge, &cookie).await?;
    let expired = sqlx::query(
        "UPDATE account_mfa_tokens SET expires_at=clock_timestamp()
         WHERE purpose='challenge' AND account_id=$1",
    )
    .bind(account)
    .execute(&db.pool)
    .await?;
    assert_eq!(expired.rows_affected(), 1);
    for request in [
        browser_request(challenge, PUBLIC)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())?,
        staff_form_post(challenge, &cookie, &[("_csrf", &csrf), ("code", &codes[0])])?,
    ] {
        let expired = app.clone().oneshot(request).await?;
        assert_eq!(expired.status(), StatusCode::FOUND);
        assert_eq!(expired.headers()[header::LOCATION], sign_in.as_str());
        assert!(session_cookie(&expired).is_err());
    }
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_shared_http_host_completes_mfa_from_the_public_origin() -> TestResult {
    const CHILD: &str = "SHARED_HTTP_HOST_MFA_TEST_CHILD";
    const HOST: &str = "localhost";
    if std::env::var_os(CHILD).is_none() {
        for panel in ["true", "false"] {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "postgres_shared_http_host_completes_mfa_from_the_public_origin",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("OTERYN_ADMIN_PANEL", panel)
                .env("OTERYN_ADMIN_HOST", HOST)
                .env("OTERYN_PUBLIC_ORIGIN", format!("http://{HOST}"))
                .env("OTERYN_ACCOUNT_LOGIN", "true")
                .env("OTERYN_ACCOUNT_CREDENTIALS", "true")
                .env("OTERYN_ADMIN_CONSOLE", "true")
                .env("OTERYN_ACCOUNT_MFA", "true")
                .env("OTERYN_MFA_KEY", "07".repeat(32))
                .env("OTERYN_ENV", "testing")
                .env("APP_ENV", "testing")
                .status()?;
            assert!(result.success(), "panel {panel}");
        }
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let email = "shared-http-operator@example.test";
    let (account, totp, codes) = enrolled_staff_operator(pool, email).await?;
    let app = browser_app(pool, HOST, true, true).await?;
    let post = |path: &str, cookie: &str, origin: &str, data: String| {
        browser_request(path, HOST)
            .method(Method::POST)
            .header(header::COOKIE, cookie)
            .header(header::ORIGIN, origin)
            .header("sec-fetch-site", "same-origin")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(data))
    };
    let public_origin = format!("http://{HOST}");
    let response = app
        .clone()
        .oneshot(browser_request("/en/login", HOST).body(Body::empty())?)
        .await?;
    let (cookie, csrf, _) = form_page(response).await?;
    let form = serde_urlencoded::to_string([
        ("_csrf", csrf.as_str()),
        ("email", email),
        ("password", "test password"),
    ])?;
    let response = app
        .clone()
        .oneshot(post("/en/login", &cookie, &public_origin, form)?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], "/en/mfa/challenge");
    let pending_cookie = session_cookie(&response)?;
    let response = app
        .clone()
        .oneshot(
            browser_request("/en/mfa/challenge", HOST)
                .header(header::COOKIE, &pending_cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
    let csrf = csrf_token(&html)?;
    let code = codes.first().ok_or("code")?;
    let data = serde_urlencoded::to_string([("_csrf", csrf), ("code", code.as_str())])?;
    // An HTTPS origin for the same host is a different browser origin.
    let refused = app
        .clone()
        .oneshot(post(
            "/en/mfa/challenge",
            &pending_cookie,
            &format!("https://{HOST}"),
            data.clone(),
        )?)
        .await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let response = app
        .clone()
        .oneshot(post(
            "/en/mfa/challenge",
            &pending_cookie,
            &public_origin,
            data,
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], "/en/");
    let cookie = session_cookie(&response)?;
    assert_ne!(cookie, pending_cookie);

    let page = app
        .clone()
        .oneshot(
            browser_request("/en/account/sudo", HOST)
                .header(header::COOKIE, &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(page.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(page.into_body(), 128 * 1024).await?.to_vec())?;
    let csrf = csrf_token(&html)?;
    let code = fresh_confirmation_code(pool, account, &totp).await?;
    let data = serde_urlencoded::to_string([
        ("_csrf", csrf),
        ("current_password", "test password"),
        ("totp", code.as_str()),
    ])?;
    let response = app
        .clone()
        .oneshot(post("/en/account/sudo", &cookie, &public_origin, data)?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let rotated = session_cookie(&response)?;
    let token: String = sqlx::query_scalar(
        "SELECT csrf_token FROM web_sessions s JOIN accounts a ON a.id=s.account_id
         WHERE a.email=$1 AND s.sudo_until>now()",
    )
    .bind(email)
    .fetch_one(pool)
    .await?;
    let logout = || serde_urlencoded::to_string([("_csrf", token.as_str())]);
    let refused = app
        .clone()
        .oneshot(post(
            "/en/logout",
            &rotated,
            &format!("https://{HOST}"),
            logout()?,
        )?)
        .await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let response = app
        .clone()
        .oneshot(post("/en/logout", &rotated, &public_origin, logout()?)?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], "/en/");
    let sessions: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM web_sessions s JOIN accounts a ON a.id=s.account_id WHERE a.email=$1",
    )
    .bind(email)
    .fetch_one(pool)
    .await?;
    assert_eq!(sessions, 0);
    Ok(())
}

async fn pass_publication_app(pool: PgPool) -> TestResult<Router> {
    let (admin, pass) = crate::admin_and_pass_routes(pool.clone())?;
    let app = public_routes(pool.clone())
        .merge(admin)
        .merge(crate::login_http::configured_router(pool.clone()));
    let app = crate::mfa_http::configured(app, pool.clone(), None)
        .await?
        .merge(pass);
    let app = app.layer(middleware::from_fn_with_state(
        Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: SessionLayer::new(pool),
        },
        shell,
    ));
    let app = oteryn_minigames::with_browser_deadlines(oteryn_web::register::configured(app));
    configured(app)
}

#[tokio::test]
async fn postgres_staff_pass_publication_from_dashboard() -> TestResult {
    const PROFILE: &str = "STAFF_PASS_PUBLICATION_TEST_PROFILE";
    let Ok(profile) = std::env::var(PROFILE) else {
        for (profile, pass, panel) in [
            ("enabled", "true", "true"),
            ("pass-off", "false", "true"),
            ("panel-off", "true", "false"),
        ] {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "staff_host::tests::postgres_staff_pass_publication_from_dashboard",
                    "--nocapture",
                ])
                .env(PROFILE, profile)
                .env("OTERYN_SEASON_PASS_ENABLED", pass)
                .env("OTERYN_SEASON_PASS_REWARDS_ENABLED", "true")
                .env("OTERYN_PREMIUM_ENABLED", "true")
                .env("OTERYN_ENV", "testing")
                .env("APP_ENV", "testing")
                .env("OTERYN_ADMIN_PANEL", panel)
                .env("OTERYN_ADMIN_HOST", STAFF)
                .env("OTERYN_PUBLIC_ORIGIN", format!("https://{PUBLIC}"))
                .env("OTERYN_ACCOUNT_LOGIN", "true")
                .env("OTERYN_ACCOUNT_MFA", "true")
                .env("OTERYN_MFA_KEY", "07".repeat(32))
                .status()?;
            assert!(result.success(), "profile {profile}");
        }
        return Ok(());
    };
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let mut app = pass_publication_app(pool.clone()).await?;
    let enabled = profile == "enabled";
    let panel_enabled = profile != "panel-off";
    let email = "pass-operator@example.test";
    let (account, _, codes) = enrolled_staff_operator(pool, email).await?;
    let cookie = if panel_enabled {
        finish_mfa(&app, pool, STAFF, "/en/login", email, &codes[0], "/admin").await?
    } else {
        String::new()
    };
    let older = if enabled {
        sqlx::query_scalar::<_, uuid::Uuid>(
            "INSERT INTO pass_seasons (id, starts_at, ends_at, price)
             VALUES (uuidv7(), now()+interval '150 days', now()+interval '192 days', 50)
             RETURNING id",
        )
        .fetch_one(pool)
        .await?
        .to_string()
    } else {
        String::new()
    };
    let mut published: Vec<uuid::Uuid> = Vec::new();
    for (lang, days) in [("en", 45), ("pl", 100)] {
        let path = format!("/{lang}/admin/pass/operator");
        let legacy = format!("/{lang}/pass/operator");
        let get_staff = |path: &str| {
            browser_request(path, STAFF)
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
        };
        let dashboard = app
            .clone()
            .oneshot(get_staff(&format!("/admin?lang={lang}"))?)
            .await?;
        if panel_enabled {
            assert_eq!(dashboard.status(), StatusCode::OK);
            let dashboard = to_bytes(dashboard.into_body(), 128 * 1024).await?;
            assert_eq!(
                String::from_utf8(dashboard.to_vec())?.contains(&format!("href=\"{path}\"")),
                enabled,
                "staff dashboard publication link for {lang}",
            );
        } else {
            assert_eq!(dashboard.status(), StatusCode::NOT_FOUND);
        }

        for (host, target) in [(PUBLIC, path.as_str()), (PUBLIC, &legacy), (STAFF, &legacy)] {
            for method in [Method::GET, Method::POST] {
                let response = app
                    .clone()
                    .oneshot(
                        browser_request(target, host)
                            .method(method)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(response.status(), StatusCode::NOT_FOUND, "{host}{target}");
            }
        }
        if panel_enabled {
            let response = app
                .clone()
                .oneshot(get_staff(&format!("/{lang}/pass"))?)
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
        let page = app.clone().oneshot(get_staff(&path)?).await?;
        if !enabled {
            assert_eq!(page.status(), StatusCode::NOT_FOUND);
            let response = app
                .clone()
                .oneshot(
                    browser_request(&path, STAFF)
                        .method(Method::POST)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            // Anonymous GETs redirect to sign-in before route dispatch.
            let response = app
                .clone()
                .oneshot(
                    browser_request(&format!("/{lang}/pass"), PUBLIC)
                        .method(Method::HEAD)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(
                response.status(),
                if panel_enabled {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::UNAUTHORIZED
                },
            );
            continue;
        }
        assert_eq!(page.status(), StatusCode::OK);
        let page = String::from_utf8(to_bytes(page.into_body(), 128 * 1024).await?.to_vec())?;
        assert!(page.contains(&format!("<html lang=\"{lang}\"")));
        assert!(page.contains(&format!("action=\"{path}\"")));
        assert!(page.contains(&format!("href=\"/admin?lang={lang}\"")));
        assert!(page.contains(&older));
        for season in &published {
            assert!(page.contains(&season.to_string()));
        }
        let csrf = csrf_token(&page)?;
        let season = uuid::Uuid::now_v7();
        let start = time::OffsetDateTime::now_utc() + time::Duration::days(days);
        let format = &time::format_description::well_known::Rfc3339;
        let definition = serde_json::json!({
            "id": season,
            "starts_at": start.format(format)?,
            "ends_at": (start + time::Duration::days(42)).format(format)?,
            "price": 50,
            "challenges": [{
                "id": uuid::Uuid::now_v7(), "source": "portal",
                "metric": "daily_puzzles.solved", "target": 3, "xp": 5,
            }],
            "rewards": [{
                "id": uuid::Uuid::now_v7(), "paid": false,
                "xp": 5, "kind": "PREMIUM_TIME", "premium_days": 7,
            }],
        });
        let mut cosmetic = definition.clone();
        cosmetic["rewards"][0] = serde_json::json!({
            "id": uuid::Uuid::now_v7(), "paid": false,
            "xp": 5, "grant_key": "test.frame", "grant_revision": "1",
        });
        let (definition, cosmetic) = (definition.to_string(), cosmetic.to_string());
        let staff_origin = format!("https://{STAFF}");
        let public_origin = format!("https://{PUBLIC}");
        let post = |origin: &str, token: &str, definition: &str| -> TestResult<_> {
            let body = serde_urlencoded::to_string([("_csrf", token), ("definition", definition)])?;
            Ok(browser_request(&path, STAFF)
                .method(Method::POST)
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, origin)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))?)
        };
        for (origin, token, input, expected) in [
            (
                public_origin.as_str(),
                csrf,
                definition.as_str(),
                StatusCode::FORBIDDEN,
            ),
            (
                &staff_origin,
                "bad-token",
                &definition,
                StatusCode::FORBIDDEN,
            ),
            (&staff_origin, csrf, "{}", StatusCode::UNPROCESSABLE_ENTITY),
            // A cosmetic reward has no delivery yet.
            (&staff_origin, csrf, &cosmetic, StatusCode::CONFLICT),
        ] {
            let response = app.clone().oneshot(post(origin, token, input)?).await?;
            assert_eq!(response.status(), expected, "{path}");
        }
        let response = app
            .clone()
            .oneshot(post(&staff_origin, csrf, &definition)?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let location = response.headers()[header::LOCATION].to_str()?;
        assert_eq!(location, path);

        // Rebuild the application against the same database before following the redirect and retrying.
        app = pass_publication_app(pool.clone()).await?;
        let response = app.clone().oneshot(get_staff(location)?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let schedule =
            String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
        let season_text = season.to_string();
        assert!(schedule.contains(&season_text));
        let replay = app
            .clone()
            .oneshot(post(&staff_origin, csrf, &definition)?)
            .await?;
        assert_eq!(replay.status(), StatusCode::CONFLICT);
        let counts: (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM pass_seasons WHERE id=$1),
                    (SELECT count(*) FROM pass_challenges WHERE season_id=$1),
                    (SELECT count(*) FROM pass_rewards WHERE season_id=$1),
                    (SELECT count(*) FROM audit_log WHERE actor=$2
                         AND action='pass.season.published' AND target=CAST($1 AS uuid)::text)",
        )
        .bind(season)
        .bind(account)
        .fetch_one(pool)
        .await?;
        assert_eq!(counts, (1, 1, 1, 1));
        published.push(season);
    }
    if enabled {
        // Move the first season into its active window to exercise the player reader.
        // A published season is immutable, so its guard is off in this transaction.
        let mut tx = pool.begin().await?;
        sqlx::query("ALTER TABLE pass_seasons DISABLE TRIGGER pass_seasons_immutable")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE pass_seasons SET starts_at=starts_at-interval '46 days',
                 ends_at=ends_at-interval '46 days' WHERE id=$1",
        )
        .bind(published[0])
        .execute(&mut *tx)
        .await?;
        sqlx::query("ALTER TABLE pass_seasons ENABLE TRIGGER pass_seasons_immutable")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        for lang in ["en", "pl"] {
            let response = app
                .clone()
                .oneshot(
                    browser_request(&format!("/{lang}/pass"), PUBLIC)
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let page =
                String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
            assert!(page.contains(&format!("/{lang}/pass/{}/progress", published[0])));
            let reward = if lang == "pl" {
                "Dni Premium: 7"
            } else {
                "Premium days: 7"
            };
            assert!(page.contains(reward));
            assert!(!page.contains("/pass/operator"));
        }
        sqlx::query(
            "DELETE FROM role_permissions WHERE permission='events.publish' AND role_id IN
                 (SELECT role_id FROM account_roles WHERE account_id=$1)",
        )
        .bind(account)
        .execute(pool)
        .await?;
        for lang in ["en", "pl"] {
            let path = format!("/{lang}/admin/pass/operator");
            let dashboard = app
                .clone()
                .oneshot(
                    browser_request(&format!("/admin?lang={lang}"), STAFF)
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(dashboard.status(), StatusCode::OK);
            let dashboard =
                String::from_utf8(to_bytes(dashboard.into_body(), 128 * 1024).await?.to_vec())?;
            assert!(!dashboard.contains(&path));
            let response = app
                .clone()
                .oneshot(
                    browser_request(&path, STAFF)
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
    }
    let totals: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM pass_seasons),
                (SELECT count(*) FROM audit_log WHERE action='pass.season.published')",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(totals, if enabled { (3, 2) } else { (0, 0) });
    db.close().await
}

#[tokio::test]
async fn postgres_staff_password_only_tabs_keep_form_target_on_retry() -> TestResult {
    const CHILD: &str = "STAFF_PASSWORD_TABS_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "staff_host::tests::postgres_staff_password_only_tabs_keep_form_target_on_retry",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("OTERYN_ADMIN_PANEL", "true")
            .env("OTERYN_ADMIN_HOST", STAFF)
            .env("OTERYN_PUBLIC_ORIGIN", format!("https://{PUBLIC}"))
            .env("OTERYN_ACCOUNT_LOGIN", "true")
            .env("OTERYN_ACCOUNT_MFA", "false")
            .status()?;
        assert!(result.success());
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('operator@example.test',$1,'active','pl',now()) RETURNING id",
    )
    .bind(oteryn_identity::password::hash("test password")?)
    .fetch_one(&db.pool)
    .await?;
    let app =
        public_routes(db.pool.clone()).merge(crate::login_http::configured_router(db.pool.clone()));
    let app = app.layer(middleware::from_fn_with_state(
        Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: SessionLayer::new(db.pool.clone()),
        },
        shell,
    ));
    let app = configured(oteryn_web::register::configured(app))?;
    let sign_in = "/pl/login?next=%2Fadmin%2Froles%3Fview%3Dactive";
    let (cookie, csrf, html) = form_page(
        app.clone()
            .oneshot(browser_request(sign_in, STAFF).body(Body::empty())?)
            .await?,
    )
    .await?;
    assert_staff_layout(&html, "Logowanie do panelu administracyjnego");
    let action = html
        .split_once("method=\"post\" action=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .ok_or("missing login form action")?
        .0;
    assert_eq!(action, sign_in);
    let (cookie_name, token) = cookie.split_once('=').ok_or("invalid test cookie")?;
    assert_eq!(cookie_name, COOKIE_NAME);
    sqlx::query(
        "UPDATE web_sessions SET data=jsonb_build_object('identity.staff_return','/admin/abandoned')
         WHERE id_hash=sha256(convert_to($1,'UTF8'))",
    ).bind(token).execute(&db.pool).await?;
    let another_tab = app
        .clone()
        .oneshot(
            browser_request("/pl/login?next=%2Fadmin%2Fother-tab", STAFF)
                .header(header::COOKIE, &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(another_tab.status(), StatusCode::OK);
    let post = |path: &str, password: &str| {
        browser_request(path, STAFF)
            .method(Method::POST)
            .header(header::ORIGIN, format!("https://{STAFF}"))
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={csrf}&email=operator%40example.test&password={password}"
            )))
    };
    let refusal = app.clone().oneshot(post(action, "wrong+password")?).await?;
    assert_eq!(refusal.status(), StatusCode::FOUND);
    assert_eq!(refusal.headers()[header::LOCATION], sign_in);
    let signed_in = app.clone().oneshot(post(action, "test+password")?).await?;
    assert_eq!(signed_in.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        signed_in.headers()[header::LOCATION],
        "/admin/roles?view=active"
    );
    let new_cookie = session_cookie(&signed_in)?;
    assert_ne!(new_cookie, cookie);
    let session_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(session_count, 1);
    let replay = app.clone().oneshot(post(action, "test+password")?).await?;
    assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    let plain = app
        .oneshot(
            browser_request("/pl/login", STAFF)
                .header(header::COOKIE, new_cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(plain.status(), StatusCode::SEE_OTHER);
    assert_eq!(plain.headers()[header::LOCATION], "/admin");
    db.close().await
}

#[tokio::test]
async fn postgres_configured_fixed_set_publication_reaches_player_catalogue() -> TestResult {
    use serde_json::json;
    use uuid::Uuid;

    const CHILD: &str = "STAFF_FIXED_SET_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "staff_host::tests::postgres_configured_fixed_set_publication_reaches_player_catalogue",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("OTERYN_ADMIN_PANEL", "true")
            .env("OTERYN_ADMIN_HOST", STAFF)
            .env("OTERYN_PUBLIC_ORIGIN", format!("https://{PUBLIC}"))
            .env("OTERYN_ACCOUNT_LOGIN", "true")
            .env("OTERYN_ACCOUNT_MFA", "true")
            .env("OTERYN_MFA_KEY", "07".repeat(32))
            .env("OTERYN_COLLECTION_SETS_ENABLED", "true")
            .env("OTERYN_COLLECTION_ENABLED", "true")
            .env("OTERYN_WORLD_ENABLED", "true")
            .env("PORTAL_WORLD_ENABLED", "1")
            .status()?;
        assert!(result.success());
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let email = "set-publisher@example.test";
    let (_, _, codes) = enrolled_staff_operator(pool, email).await?;
    let reader = "set-reader@example.test";
    let (reader_id, _, reader_codes) = enrolled_staff_operator(pool, reader).await?;
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(reader_id)
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
         SELECT $1,id FROM roles WHERE key='security_admin'",
    )
    .bind(reader_id)
    .execute(pool)
    .await?;
    let login_app = browser_app(pool, STAFF, false, false).await?;
    let publisher = finish_mfa(
        &login_app,
        pool,
        STAFF,
        "/en/login",
        email,
        &codes[0],
        "/admin",
    )
    .await?;
    let denied = finish_mfa(
        &login_app,
        pool,
        STAFF,
        "/en/login",
        reader,
        &reader_codes[0],
        "/admin",
    )
    .await?;
    let world = Uuid::now_v7();
    let card = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO world_versions(id,source_commit,status) VALUES($1,repeat('a',40),'ready')",
    )
    .bind(world)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE world_active_version SET version_id=$1 WHERE singleton")
        .bind(world)
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO world_entities(version_id,kind,key,data,publishable) VALUES($1,'Creature','rat',$2,true)")
        .bind(world).bind(json!({
            "definition":{"identity":{"family":"Creature","key":"rat"},"client_projection":"ClientSafe"},
            "authoring":{"profile":{"details":{"display_name":"Rat","bestiary":{}}}}
        })).execute(pool).await?;
    sqlx::query("INSERT INTO world_visibility(kind,key,allowed) VALUES('Creature','rat',true)")
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO collection_cards(id,definition,sprite) VALUES($1,$2,decode('01','hex'))")
        .bind(card).bind(json!({
            "id":card,"world_version":world,"kind":"Creature","key":"rat","race_key":"rat",
            "race_revision":"1","final_kill_threshold":1,"name":{"en":"Rat","pl":"Szczur"},"appearance_id":1
        })).execute(pool).await?;

    let compose = |off: Option<&str>| {
        let app = oteryn_minigames::collection_pvp::http::configured_router(pool.clone());
        let app = crate::operator_routes::mount_configured(app, pool.clone(), &|key| {
            if Some(key) == off
                || (off == Some("OTERYN_WORLD_ENABLED") && key == "PORTAL_WORLD_ENABLED")
            {
                return Some("false".into());
            }
            std::env::var_os(key)
        })?;
        configured(oteryn_web::register::configured(app))
    };
    let post = |cookie: &str, host, csrf: &str, body: serde_json::Value| {
        browser_request("/admin/collection/fixed-sets", host)
            .method(Method::POST)
            .header(header::COOKIE, cookie)
            .header(header::ORIGIN, format!("https://{host}"))
            .header("x-csrf-token", csrf)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
    };
    let catalogue = |lang, cookie: &str| {
        browser_request(&format!("/{lang}/collection-pvp"), PUBLIC)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
    };
    let dashboard_csrf = |cookie: &str| {
        browser_request("/admin/roles", STAFF)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
    };
    let response = login_app
        .clone()
        .oneshot(dashboard_csrf(&publisher)?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
    let publisher_csrf = csrf_token(&html)?;
    let response = login_app.oneshot(dashboard_csrf(&denied)?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
    let denied_csrf = csrf_token(&html)?;
    let id = Uuid::now_v7();
    let offer = json!({"id":id,"version":1,"price":10,"cards":[{"card_id":card,"quantity":2}]});
    for flag in [
        "OTERYN_COLLECTION_SETS_ENABLED",
        "OTERYN_WORLD_ENABLED",
        "OTERYN_ADMIN_PANEL",
    ] {
        assert_eq!(
            compose(Some(flag))?
                .oneshot(post(&publisher, STAFF, publisher_csrf, offer.clone())?)
                .await?
                .status(),
            StatusCode::NOT_FOUND,
            "{flag}"
        );
    }
    let app = compose(None)?;
    let invalid_csrf = "bad".to_owned();
    for (staff, host, csrf, body, expected) in [
        (
            &publisher,
            PUBLIC,
            publisher_csrf,
            offer.clone(),
            StatusCode::NOT_FOUND,
        ),
        (
            &denied,
            STAFF,
            denied_csrf,
            offer.clone(),
            StatusCode::FORBIDDEN,
        ),
        (
            &publisher,
            STAFF,
            &invalid_csrf,
            offer.clone(),
            StatusCode::FORBIDDEN,
        ),
        (
            &publisher,
            STAFF,
            publisher_csrf,
            json!({"id":id,"version":1,"price":0,"cards":[]}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            &publisher,
            STAFF,
            publisher_csrf,
            offer.clone(),
            StatusCode::NO_CONTENT,
        ),
    ] {
        let response = app.clone().oneshot(post(staff, host, csrf, body)?).await?;
        assert_eq!(response.status(), expected);
    }
    let restarted = compose(None)?;
    assert_eq!(
        restarted
            .clone()
            .oneshot(post(&publisher, STAFF, publisher_csrf, offer.clone())?)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    let mut conflicting = offer.clone();
    conflicting["price"] = json!(11);
    assert_eq!(
        restarted
            .clone()
            .oneshot(post(&publisher, STAFF, publisher_csrf, conflicting)?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    for (lang, name) in [("en", "Rat"), ("pl", "Szczur")] {
        let response = restarted
            .clone()
            .oneshot(catalogue(lang, &publisher)?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
        assert!(html.contains(&id.to_string()));
        assert!(html.contains(name));
    }
    sqlx::query("UPDATE collection_pvp_sets SET published=false WHERE id=$1")
        .bind(id)
        .execute(pool)
        .await?;
    assert_eq!(
        restarted
            .oneshot(post(&publisher, STAFF, publisher_csrf, offer)?)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    let (published, audits): (bool, i64) = sqlx::query_as(
        "SELECT published,(SELECT count(*) FROM audit_log WHERE action='collection.set.published' AND request_id=$1)
         FROM collection_pvp_sets WHERE id=$1",
    )
    .bind(id).fetch_one(pool).await?;
    assert_eq!((published, audits), (false, 1));
    db.close().await
}
