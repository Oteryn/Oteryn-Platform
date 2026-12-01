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
    sqlx::query(
        "UPDATE editorial_pages SET published_at=NULL
         WHERE page_id IN (SELECT id FROM pages WHERE slug='support')",
    )
    .execute(pool)
    .await?;
    let (owner, other): (uuid::Uuid, uuid::Uuid) = sqlx::query_as(
        "WITH a AS (INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES ('ticket-owner@example.test','test','active','en',now()),
                ('ticket-other@example.test','test','active','en',now()) RETURNING id,email)
         SELECT owner.id, other.id FROM a owner, a other
         WHERE owner.email='ticket-owner@example.test' AND other.email='ticket-other@example.test'",
    )
    .fetch_one(pool)
    .await?;
    let ticket: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO tickets(account_id,request_key,category,subject,created_at)
         VALUES ($1,uuidv7(),'account','A private ticket',now()-interval '1 year') RETURNING id",
    )
    .bind(owner)
    .fetch_one(pool)
    .await?;
    let screenshot: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO ticket_screenshots(ticket_id,uploader_id,request_key,mime_type,content)
         VALUES ($1,$2,uuidv7(),'image/png',decode('89504e470d0a1a0a','hex')) RETURNING id",
    )
    .bind(ticket)
    .bind(owner)
    .fetch_one(pool)
    .await?;
    let mut cookies = Vec::new();
    for account in [owner, other] {
        let raw = uuid::Uuid::now_v7().simple().to_string().repeat(2);
        let session: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
                                      idle_expires_at,absolute_expires_at,authorization_generation)
             SELECT sha256(convert_to($1,'UTF8')),id,$2,'test',now()+interval '1 hour',now()+interval '1 day',
                    native_security_generation
             FROM accounts WHERE id=$3 RETURNING session_id",
        )
        .bind(&raw)
        .bind("a".repeat(64))
        .bind(account)
        .fetch_one(pool)
        .await?;
        cookies.push((format!("{COOKIE_NAME}={raw}"), session));
    }
    let [(owner_cookie, owner_session), (other_cookie, _)] = &cookies[..] else {
        return Err("expected owner and non-owner sessions".into());
    };

    let mut registry = oteryn_ui::Registry::default();
    registry.login = oteryn_identity::login::enabled();
    registry.account = true;
    oteryn_identity::navigation::register(&mut registry);
    oteryn_support::navigation::register(&mut registry);
    let app = configured(oteryn_web::register::configured(
        oteryn_web::router_with_portal_entry_points(
            oteryn_web::AppState { db: pool.clone() },
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../static"),
        )
        .merge(oteryn_content::pages::router(pool.clone()))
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
    let get = async |path: &str, host: &str, cookie: &str| -> TestResult<Response> {
        Ok(app
            .clone()
            .oneshot(
                browser_request(path, host)
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())?,
            )
            .await?)
    };

    for lang in ["pl", "en"] {
        let list = format!("/{lang}/support/tickets");
        let detail = format!("{list}/{ticket}");
        let help = get(&format!("/{lang}/help"), PUBLIC, owner_cookie).await?;
        assert_eq!(help.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(help.into_body(), 250_000).await?.to_vec())?;
        assert_eq!(
            html.contains(&format!("href=\"{list}/create\"")),
            mode != "tickets-off"
        );
        assert_eq!(
            html.contains(&format!("href=\"{list}\"")),
            mode != "tickets-off"
        );
        if mode != "tickets-off" {
            let response = get(&list, PUBLIC, owner_cookie).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 250_000).await?.to_vec())?;
            assert!(html.contains(&format!("href=\"{detail}\"")));
            let response = get(&detail, PUBLIC, owner_cookie).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 250_000).await?.to_vec())?;
            assert!(html.contains("A private ticket"));
            let download = format!("{detail}/attachments/{screenshot}");
            assert!(html.contains(&format!("href=\"{download}\"")));
            let response = get(&download, PUBLIC, owner_cookie).await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
            let response = get(&detail, PUBLIC, other_cookie).await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            let response = get(&download, PUBLIC, other_cookie).await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            let response = get(&format!("{list}/invalid-id"), PUBLIC, owner_cookie).await?;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
    }
    sqlx::query(
        "UPDATE web_sessions SET idle_expires_at=now()-interval '1 second' WHERE session_id=$1",
    )
    .bind(owner_session)
    .execute(pool)
    .await?;

    for lang in ["pl", "en"] {
        let list = format!("/{lang}/support/tickets");
        for path in [
            list.clone(),
            format!("{list}/create"),
            format!("{list}/{ticket}"),
            format!("{list}/{ticket}/attachments/{screenshot}"),
            list.clone(), // Replay the same expired bookmark.
        ] {
            let response = get(&path, PUBLIC, owner_cookie).await?;
            if mode == "tickets-off" {
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
                assert!(!response.headers().contains_key(header::LOCATION));
            } else if mode == "unavailable" {
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
                assert!(!response.headers().contains_key(header::LOCATION));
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
                assert_eq!(response.status(), StatusCode::SEE_OTHER);
                assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
                let location = response.headers()[header::LOCATION].to_str()?;
                let target = if mode == "passkey" {
                    "account/passkeys"
                } else {
                    "login"
                };
                assert_eq!(location, format!("/{lang}/{target}"));
                let sign_in = get(location, PUBLIC, owner_cookie).await?;
                assert_eq!(sign_in.status(), StatusCode::OK);
                let html =
                    String::from_utf8(to_bytes(sign_in.into_body(), 250_000).await?.to_vec())?;
                assert!(html.contains(&format!("lang=\"{lang}\"")));
                assert!(html.contains(if mode == "passkey" {
                    "data-passkey=\"authenticate\""
                } else {
                    "name=\"password\""
                }));
            }
        }
        let staff = get(&list, STAFF, owner_cookie).await?;
        assert_eq!(staff.status(), StatusCode::NOT_FOUND);
        if mode == "passkey" {
            let wrong_host = get(&list, "other.example.test", owner_cookie).await?;
            assert_eq!(wrong_host.status(), StatusCode::FORBIDDEN);
            assert!(!wrong_host.headers().contains_key(header::LOCATION));
            let mutation = app
                .clone()
                .oneshot(
                    browser_request(&list, PUBLIC)
                        .method(Method::POST)
                        .header(header::COOKIE, owner_cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(mutation.status(), StatusCode::FORBIDDEN);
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
    let app = crate::mfa_http::configured(app, pool.clone())?;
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
