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
    (attempt, recovery_code): (usize, &str),
    destination: &str,
) -> TestResult<String> {
    // Each independent sign-in originates from a distinct fixture address.
    let peer = ConnectInfo(SocketAddr::from((
        [127, 0, 0, u8::try_from(attempt + 1)?],
        1234,
    )));
    let request = |path: &str| browser_request(path, host).extension(peer);
    let response = app
        .clone()
        .oneshot(request(sign_in).body(Body::empty())?)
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
        request(path)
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
            request("/en/mfa/challenge")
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
            .env("OTERYN_ADMIN_CONSOLE", "true")
            .env("OTERYN_SUPPORT_TICKETS", "true")
            .env(
                "OTERYN_NOTIFY_UNSUBSCRIBE_KEY",
                "staff-host-test-notification-00000000",
            )
            .env(
                "OTERYN_NOTIFY_UNSUBSCRIBE_URL",
                format!("https://{PUBLIC}/unsubscribe"),
            )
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

    sqlx::query(
        "INSERT INTO role_permissions(role_id,permission)
         SELECT id,unnest(ARRAY['game.world.read','support.tickets.manage'])
         FROM roles WHERE key='platform_admin' ON CONFLICT DO NOTHING",
    )
    .execute(pool)
    .await?;
    let ticket: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO tickets(account_id,request_key,category,subject)
         VALUES($1,uuidv7(),'account','Existing staff case') RETURNING id",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;

    let identity = PortalIdentity::configured(pool.clone());
    let app = public_routes(pool.clone())
        .merge(oteryn_content::news::configured_router(pool.clone())?)
        .merge(oteryn_admin::web::router(
            pool.clone(),
            panel(true),
            identity.clone(),
            identity,
        ))
        .merge(oteryn_admin::console::configured_router(pool.clone())?)
        .merge(oteryn_support::tickets::configured_router(pool.clone())?)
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
    let mut codes = codes.iter().map(String::as_str).enumerate();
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
    for (path, lang, marker) in [
        ("/console/worlds?lang=pl".to_owned(), "pl", "lang=\"pl\""),
        (
            format!("/en/admin/support/tickets/{ticket}"),
            "en",
            "Existing staff case",
        ),
        (
            format!("/pl/admin/support/tickets/{ticket}"),
            "pl",
            "Existing staff case",
        ),
    ] {
        let response = app
            .clone()
            .oneshot(browser_request(&path, STAFF).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{path}");
        let location = response.headers()[header::LOCATION].to_str()?;
        let cookie = finish_mfa(&app, STAFF, location, codes.next().ok_or("code")?, &path).await?;
        let response = app
            .clone()
            .oneshot(
                browser_request(&path, STAFF)
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
        assert!(html.contains(&format!("lang=\"{lang}\"")), "{path}");
        assert!(html.contains(marker), "{path}");
    }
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

#[tokio::test]
async fn postgres_staff_invitation_panel_gate_preserves_membership_and_sessions() -> TestResult {
    const CHILD: &str = "STAFF_INVITATION_GATE_TEST_CHILD";
    let Ok(enabled) = std::env::var(CHILD) else {
        for panel in ["false", "true"] {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "postgres_staff_invitation_panel_gate_preserves_membership_and_sessions",
                    "--nocapture",
                ])
                .env(CHILD, panel)
                .env("OTERYN_ADMIN_PANEL", panel)
                .env("OTERYN_ADMIN_HOST", STAFF)
                .env("OTERYN_PUBLIC_ORIGIN", format!("https://{PUBLIC}"))
                .status()?;
            assert!(result.success(), "panel={panel}");
        }
        return Ok(());
    };
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let inviter: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('inviter@example.test','test','active','en',now()) RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
         SELECT $1,id FROM roles WHERE key='platform_admin'",
    )
    .bind(inviter)
    .execute(pool)
    .await?;
    let app = configured(
        public_routes(pool.clone())
            .merge(oteryn_admin::web::configured_router(pool.clone())?)
            .layer(axum::Extension(oteryn_web::ratelimit::RateLimiter::new(
                pool.clone(),
            ))),
    )?;
    for (index, lang) in ["pl", "en"].into_iter().enumerate() {
        let email = format!("invitee-{lang}@example.test");
        let account: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES($1,'test','active',$2,now()) RETURNING id",
        )
        .bind(&email)
        .bind(lang)
        .fetch_one(pool)
        .await?;
        sqlx::query("INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true)")
            .bind(account)
            .bind(vec![42_u8; 32])
            .execute(pool)
            .await?;
        let token = char::from(b'a' + u8::try_from(index)?)
            .to_string()
            .repeat(86);
        let invite: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO staff_invitations(inviter,email,role_id,locale,token_hash,expires_at)
             SELECT $1,$2,id,$3,sha256(convert_to($4,'UTF8')),now()+interval '1 day'
             FROM roles WHERE key='support' RETURNING staff_invitations.id",
        )
        .bind(inviter)
        .bind(&email)
        .bind(lang)
        .bind(&token)
        .fetch_one(pool)
        .await?;
        let session = format!("{:064x}", index + 1);
        let csrf = "c".repeat(64);
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
                 idle_expires_at,absolute_expires_at,authorization_generation)
             SELECT sha256(convert_to($2,'UTF8')),id,$3,'fixture',now()+interval '1 hour',
                 now()+interval '1 day',native_security_generation FROM accounts WHERE id=$1",
        )
        .bind(account)
        .bind(&session)
        .bind(&csrf)
        .execute(pool)
        .await?;
        let cookie = format!("{COOKIE_NAME}={session}");
        let path = format!("/{lang}/staff-invitation");
        let confirmation = app
            .clone()
            .oneshot(
                browser_request(&format!("{path}?token={token}"), PUBLIC)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        let post = |token: &str, csrf: &str| {
            browser_request(&path, PUBLIC)
                .method(Method::POST)
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, format!("https://{PUBLIC}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("token={token}&_csrf={csrf}")))
        };
        if enabled == "true" {
            assert_eq!(confirmation.status(), StatusCode::OK);
            let html =
                String::from_utf8(to_bytes(confirmation.into_body(), 32_768).await?.to_vec())?;
            assert!(html.contains(&format!("action=\"{path}\"")));
            assert!(html.contains(&format!("lang=\"{lang}\"")));
            for (input, proof, status) in [
                (token.as_str(), "bad-csrf", StatusCode::FORBIDDEN),
                ("invalid", csrf.as_str(), StatusCode::NOT_FOUND),
            ] {
                assert_eq!(
                    app.clone().oneshot(post(input, proof)?).await?.status(),
                    status
                );
            }
        } else {
            assert_eq!(confirmation.status(), StatusCode::NOT_FOUND);
        }
        let response = app.clone().oneshot(post(&token, &csrf)?).await?;
        let accepted = enabled == "true";
        assert_eq!(
            response.status(),
            if accepted {
                StatusCode::OK
            } else {
                StatusCode::NOT_FOUND
            }
        );
        let html = String::from_utf8(to_bytes(response.into_body(), 32_768).await?.to_vec())?;
        assert_eq!(
            html.contains(&format!("https://{STAFF}/{lang}/login")),
            accepted
        );
        if accepted {
            assert_eq!(
                app.clone().oneshot(post(&token, &csrf)?).await?.status(),
                StatusCode::FORBIDDEN
            );
        }
        let durable: (bool, bool, bool, i64) = sqlx::query_as(
            "SELECT accepted_at IS NOT NULL,
                EXISTS(SELECT FROM account_roles WHERE account_id=$2 AND role_id=i.role_id),
                EXISTS(SELECT FROM web_sessions WHERE account_id=$2),
                (SELECT count(*) FROM audit_log WHERE target=i.id::text AND action='rbac.invitation.accepted')
             FROM staff_invitations i WHERE id=$1",
        ).bind(invite).bind(account).fetch_one(pool).await?;
        assert_eq!(
            durable,
            (accepted, accepted, !accepted, i64::from(accepted))
        );
    }
    assert_eq!(
        app.oneshot(browser_request("/en/", PUBLIC).body(Body::empty())?)
            .await?
            .status(),
        StatusCode::OK
    );
    db.close().await?;
    Ok(())
}
