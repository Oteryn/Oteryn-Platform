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
    if host != PUBLIC {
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
        if host != PUBLIC {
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
            .env("OTERYN_ACCOUNT_CREDENTIALS", "true")
            .env("OTERYN_ADMIN_CONSOLE", "true")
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
    let totp = totp_rs::TOTP::new(totp_rs::Algorithm::SHA1, 6, 1, 30, secret)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let code = totp.generate(now.saturating_sub(30));
    let codes = mfa
        .confirm(account, "test password", &code)
        .await?
        .ok_or("confirmation")?;
    let grant = sqlx::query("INSERT INTO account_roles(account_id, role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(account).execute(pool).await?;
    assert_eq!(grant.rows_affected(), 1);
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_master_senior'")
        .bind(account).execute(pool).await?;

    let identity = PortalIdentity::configured(pool.clone());
    let app = public_routes(pool.clone())
        .merge(oteryn_content::news::configured_router(pool.clone())?)
        .merge(oteryn_forum::router(
            pool.clone(),
            &mut oteryn_ui::Registry::default(),
        )?)
        .merge(oteryn_admin::web::router(
            pool.clone(),
            panel(true),
            identity.clone(),
            identity,
        ))
        .merge(crate::login_http::configured_router(pool.clone()))
        .merge(crate::credentials_http::configured_router(
            pool.clone(),
            false,
        ))
        .merge(oteryn_admin::console::access::configured_router(
            pool.clone(),
        )?);
    let app = crate::mfa_http::configured(app, pool.clone()).await?;
    let app = app.layer(middleware::from_fn_with_state(
        Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: SessionLayer::new(pool.clone()),
        },
        shell,
    ));
    let app = crate::registration_delivery::admission(app, true, true);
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
                .header(header::COOKIE, &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(admin.status(), StatusCode::OK);
    staff_links_use_public_origin(&app, pool, account, &cookie).await?;
    let cookie = postgres_staff_sanction_confirmation(&app, pool, account, cookie, &totp).await?;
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
        "STAFF.example.test:443",
        location,
        codes.next().ok_or("code")?,
        path,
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
    db.close().await?;
    Ok(())
}

async fn staff_links_use_public_origin(
    app: &Router,
    pool: &PgPool,
    account: uuid::Uuid,
    cookie: &str,
) -> TestResult {
    let reply: uuid::Uuid = sqlx::query_scalar(
        "WITH article AS (
            INSERT INTO news(slug,title,body,published_at)
            VALUES('staff-link-example','Publication','Body',now()) RETURNING id
         )
         INSERT INTO news_discussion_replies(news_id,author_id,body)
         SELECT id,$1,'Discussion reply' FROM article RETURNING id",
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
            "/en/news/staff-link-example/discussion",
        ),
        (
            format!("/admin/forum/threads/{thread}?lang=en"),
            "/en/forum/profiles/ExampleAuthor",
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
            .oneshot(browser_request(public_path, PUBLIC).body(Body::empty())?)
            .await?;
        assert_eq!(visitor.status(), StatusCode::OK);
        let blocked = app
            .clone()
            .oneshot(browser_request(public_path, STAFF).body(Body::empty())?)
            .await?;
        assert_eq!(blocked.status(), StatusCode::NOT_FOUND);
    }
    Ok(())
}

async fn postgres_staff_sanction_confirmation(
    app: &Router,
    pool: &PgPool,
    account: uuid::Uuid,
    mut cookie: String,
    totp: &totp_rs::TOTP,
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
        let confirmation = match review {
            Some(id) => format!("/{lang}/account/sudo?return_to=sanction-reviews&review={id}"),
            None => format!("/{lang}/account/sudo?return_to=sanction-reviews"),
        };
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
                app.clone().oneshot(get(denied, &cookie)?).await?.status(),
                StatusCode::NOT_FOUND
            );
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let code = totp.generate(now + if previous_code.is_some() { 30 } else { 0 });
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
        assert!(!next.contains("return_to=sanction-reviews"));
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

#[test]
fn the_public_host_is_not_a_dedicated_staff_host() {
    let shares = |host: &str, origin| {
        shares_public_host(
            &PanelConfig {
                host: host.to_owned(),
                ..panel(true)
            },
            origin,
        )
    };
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
