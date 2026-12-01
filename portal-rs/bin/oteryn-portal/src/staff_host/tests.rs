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

#[test]
fn equivalent_default_ports_share_the_public_host() {
    for (host, origin) in [
        ("portal.example", "https://portal.example:443"),
        ("Portal.Example:443", "https://portal.example/"),
        ("portal.example", "http://portal.example:80"),
        ("portal.example", "HTTPS://portal.example:0443/"),
        ("[::1]", "https://[::1]:443"),
    ] {
        assert!(shares_public_host(host, Some(origin)), "{host} {origin}");
    }
}

#[test]
fn different_or_invalid_authorities_keep_the_staff_boundary() {
    for (host, origin) in [
        ("portal.example", "https://portal.example:8443"),
        ("portal.example:8443", "https://portal.example:443"),
        ("portal.example", "http://portal.example:443"),
        ("portal.example", "https://portal.example:80"),
        ("staff.example", "https://portal.example:443"),
        ("portal.example", "ftp://portal.example:443"),
        ("portal.example", "https://staff@portal.example:443"),
        ("portal.example", "https://portal.example:443/path"),
        ("portal.example", "https://portal.example:443/?query"),
        ("portal.example", "https://portal.example:443/#fragment"),
        ("portal.example", "https://portal.example:+443"),
        ("portal.example", "https://portal.example:"),
        ("portal.example:65536", "https://portal.example:65536"),
        ("staff@portal.example", "https://portal.example:443"),
    ] {
        assert!(!shares_public_host(host, Some(origin)), "{host} {origin}");
    }
}

#[tokio::test]
async fn postgres_review_link_uses_public_host_with_explicit_default_port() -> TestResult {
    const CHILD: &str = "STAFF_HOST_REVIEW_LINK_TEST_CHILD";
    const HOST: &str = "portal.example.test";
    const ORIGIN: &str = "https://portal.example.test:443";
    const REPLY: &str = "Published before startup";
    if std::env::var_os(CHILD).is_none() {
        for enabled in ["true", "false"] {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "staff_host::tests::postgres_review_link_uses_public_host_with_explicit_default_port",
                    "--exact",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("OTERYN_ADMIN_PANEL", enabled)
                .env("OTERYN_ADMIN_HOST", HOST)
                .env("OTERYN_PUBLIC_ORIGIN", ORIGIN)
                .env("OTERYN_MFA_KEY", "07".repeat(32))
                .status()?;
            assert!(result.success(), "OTERYN_ADMIN_PANEL={enabled}");
        }
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let reviewer: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('reviewer@example.test','test-only','active','en',now()) RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='content_editor'",
    )
    .bind(reviewer)
    .execute(pool)
    .await?;
    let bearer = oteryn_identity::mfa::random_token()?;
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token)
         VALUES($1,now()+interval '1 hour',now()+interval '1 day','discussion-review',$2)",
    )
    .bind(oteryn_identity::mfa::digest(&bearer))
    .bind("a".repeat(64))
    .execute(pool)
    .await?;
    let cookie = format!("{COOKIE_NAME}={bearer}");
    crate::test_staff::browser(pool, reviewer, &cookie).await?;
    let id: uuid::Uuid = sqlx::query_scalar(
        "WITH article AS (
             INSERT INTO news(slug,title,body,published_at,title_pl,body_pl,
                              translation_published_at,translation_source_updated_at,updated_at)
             VALUES('publication','Publication','Body',now()-interval '1 day','Publikacja','Treść',
                    now()-interval '1 day',now()-interval '1 day',now()-interval '1 day') RETURNING id
         )
         INSERT INTO news_discussion_replies(news_id,author_id,body,status,created_at)
         SELECT id,$1,$2,'published',now()-interval '1 day' FROM article RETURNING id",
    )
    .bind(reviewer)
    .bind(REPLY)
    .fetch_one(pool)
    .await?;

    let app = configured(
        public_routes(pool.clone()).merge(oteryn_content::news::configured_router(pool.clone())?),
    )?;
    let request = async |path: &str, host: &str, cookie: &str| -> TestResult<Response> {
        Ok(app
            .clone()
            .oneshot(
                browser_request(path, host)
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())?,
            )
            .await?)
    };

    let enabled = PanelConfig::configured()?.admin_panel;
    for lang in ["en", "pl"] {
        let review_path = format!("/admin/news/discussions/{id}?lang={lang}");
        let review = request(&review_path, HOST, &cookie).await?;
        let queue_path = format!("/admin/news/discussions?lang={lang}&status=published");
        let queue = request(&queue_path, HOST, &cookie).await?;
        let index = request(&format!("/admin/news?lang={lang}"), HOST, &cookie).await?;
        if enabled {
            assert_eq!(index.status(), StatusCode::OK);
            let html = to_bytes(index.into_body(), 128 * 1024).await?;
            assert!(
                String::from_utf8_lossy(&html)
                    .contains(&format!("href=\"/admin/news/discussions?lang={lang}\""))
            );
            assert_eq!(queue.status(), StatusCode::OK);
            let html = to_bytes(queue.into_body(), 128 * 1024).await?;
            assert!(String::from_utf8_lossy(&html).contains(&format!("href=\"{review_path}\"")));
            assert_eq!(review.status(), StatusCode::OK);
            let html = to_bytes(review.into_body(), 128 * 1024).await?;
            let html = std::str::from_utf8(&html)?;
            assert!(html.contains(&format!("<html lang=\"{lang}\">")));
            let (_, link) = html
                .split_once("href=\"https://")
                .ok_or("review link missing")?;
            let (link, _) = link.split_once('"').ok_or("review link is unterminated")?;
            let href: axum::http::Uri = format!("https://{link}").parse()?;
            assert_eq!(
                href.to_string(),
                format!("{ORIGIN}/en/news/publication/discussion")
            );
            // The browser omits the scheme's default port from Host.
            let host = href.host().ok_or("review link host missing")?;
            let response = request(href.path(), host, &cookie).await?;
            assert_eq!(response.status(), StatusCode::OK, "followed {href}");
            let html = to_bytes(response.into_body(), 128 * 1024).await?;
            assert!(String::from_utf8_lossy(&html).contains(REPLY));
            assert_eq!(
                request(&review_path, HOST, "").await?.status(),
                StatusCode::SEE_OTHER
            );
            assert_eq!(
                request(&review_path, STAFF, &cookie).await?.status(),
                StatusCode::NOT_FOUND
            );
        } else {
            for response in [index, queue, review] {
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
            }
        }
        let article = format!("/{lang}/news/publication");
        let discussion = format!("{article}/discussion");
        let list = request(&format!("/{lang}/news"), HOST, "").await?;
        assert_eq!(list.status(), StatusCode::OK);
        let html = to_bytes(list.into_body(), 128 * 1024).await?;
        assert!(String::from_utf8_lossy(&html).contains(&format!("href=\"{article}\"")));
        let feed = request(&format!("/{lang}/news/rss.xml"), HOST, "").await?;
        assert_eq!(feed.status(), StatusCode::OK);
        let xml = to_bytes(feed.into_body(), 128 * 1024).await?;
        assert!(String::from_utf8_lossy(&xml).contains(&format!("<link>{ORIGIN}{article}</link>")));
        let response = request(&article, HOST, "").await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = to_bytes(response.into_body(), 128 * 1024).await?;
        let html = String::from_utf8_lossy(&html);
        assert!(html.contains(&format!("href=\"{discussion}\"")));
        assert!(!html.contains("/admin/news"));
        let response = request(&discussion, HOST, "").await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = to_bytes(response.into_body(), 128 * 1024).await?;
        assert!(String::from_utf8_lossy(&html).contains(REPLY));
    }
    db.close().await?;
    Ok(())
}
