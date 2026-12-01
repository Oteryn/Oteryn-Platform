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

fn login_form_action(html: &str) -> TestResult<&str> {
    Ok(html
        .split_once("method=\"post\" action=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .ok_or("missing login form action")?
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
    resumed: &Router,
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

    let action = login_form_action(&html)?;
    if host == STAFF {
        // A different tab can read another target with the same browser cookie
        // after this form has been rendered.
        let other = app
            .clone()
            .oneshot(
                browser_request("/en/login?next=%2Fadmin%2Fother-tab", host)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(other.status(), StatusCode::OK);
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
    let response = resumed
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
    let response = resumed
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

fn staff_login_app(pool: &PgPool) -> TestResult<Router> {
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
    configured(oteryn_web::register::configured(app))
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

    let app = staff_login_app(pool)?;
    let resumed = staff_login_app(pool)?;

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
        &resumed,
        STAFF,
        "/en/login",
        codes.next().ok_or("code")?,
        "/admin",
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
        &resumed,
        STAFF,
        location,
        codes.next().ok_or("code")?,
        path,
    )
    .await?;
    for rejected in ["/en/news", "https://outside.example.test/admin"] {
        let query = serde_urlencoded::to_string([("next", rejected)])?;
        finish_mfa(
            &app,
            &resumed,
            STAFF,
            &format!("/en/login?{query}"),
            codes.next().ok_or("code")?,
            "/admin",
        )
        .await?;
    }
    finish_mfa(
        &app,
        &resumed,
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

pub(crate) fn staff_case(name: &str, features: &[(&str, &str)]) -> TestResult<bool> {
    const CHILD: &str = "HV102_STAFF_TEST_CHILD";
    if std::env::var(CHILD).as_deref() == Ok(name) {
        return Ok(true);
    }
    let result = std::process::Command::new(std::env::current_exe()?)
        .args([name, "--nocapture"])
        .env(CHILD, name)
        .env("OTERYN_ADMIN_PANEL", "true")
        .env("OTERYN_ADMIN_HOST", STAFF)
        .env("OTERYN_PUBLIC_ORIGIN", format!("https://{PUBLIC}"))
        .env("OTERYN_MFA_KEY", "07".repeat(32))
        .envs(features.iter().copied())
        .status()?;
    assert!(result.success(), "{name} failed");
    Ok(false)
}

pub(crate) struct TestStaff {
    pub account: uuid::Uuid,
    pub cookie: String,
    pub csrf: String,
}

impl TestStaff {
    pub(crate) async fn create(pool: &PgPool, role: &str) -> TestResult<Self> {
        let account: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES($1,$2,'active','en',now()) RETURNING id",
        )
        .bind(format!("{}@example.test", uuid::Uuid::now_v7()))
        .bind(oteryn_identity::password::hash("test password")?)
        .fetch_one(pool)
        .await?;
        sqlx::query(
            "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2",
        )
        .bind(account)
        .bind(role)
        .execute(pool)
        .await?;
        Self::session(pool, account).await
    }

    pub(crate) async fn session(pool: &PgPool, account: uuid::Uuid) -> TestResult<Self> {
        use sha2::{Digest, Sha256};
        let token = uuid::Uuid::now_v7().simple().to_string().repeat(2);
        let grant = uuid::Uuid::now_v7().simple().to_string().repeat(2);
        let csrf = "a7".repeat(32);
        sqlx::query(
            "INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,decode('00','hex'),true)
             ON CONFLICT(account_id) DO NOTHING",
        )
        .bind(account)
        .execute(pool).await?;
        sqlx::query(
            "INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
             SELECT sha256(convert_to($2,'UTF8')),a.id,m.generation,
                    sha256(convert_to(a.password_hash,'UTF8')),'grant',now()+interval '1 hour'
             FROM accounts a JOIN account_mfa_totp m ON m.account_id=a.id WHERE a.id=$1",
        )
        .bind(account).bind(&grant).execute(pool).await?;
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
             idle_expires_at,absolute_expires_at,data,authorization_generation)
             SELECT $2,id,$3,'staff test',now()+interval '1 hour',now()+interval '1 day',
                    jsonb_build_object('mfa_grant',$4::text),native_security_generation
             FROM accounts WHERE id=$1",
        )
        .bind(account)
        .bind(Sha256::digest(token.as_bytes()).to_vec())
        .bind(&csrf)
        .bind(grant)
        .execute(pool)
        .await?;
        Ok(Self {
            account,
            cookie: format!("{COOKIE_NAME}={token}"),
            csrf,
        })
    }

    pub(crate) fn get(&self, path: &str, host: &str) -> TestResult<Request<Body>> {
        Ok(browser_request(path, host)
            .header(header::COOKIE, &self.cookie)
            .body(Body::empty())?)
    }

    pub(crate) fn post(&self, path: &str, host: &str, body: String) -> TestResult<Request<Body>> {
        Ok(browser_request(path, host)
            .method(Method::POST)
            .header(header::COOKIE, &self.cookie)
            .header(header::ORIGIN, format!("https://{host}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))?)
    }
}

async fn response_html(response: Response, expected: StatusCode) -> TestResult<String> {
    assert_eq!(response.status(), expected);
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 256 * 1024).await?.to_vec(),
    )?)
}

fn pass_app(pool: &PgPool) -> TestResult<Router> {
    let app = mount_pass(
        oteryn_admin::web::configured_router(pool.clone())?,
        pool.clone(),
    );
    configured(oteryn_web::register::configured(app))
}

#[tokio::test]
async fn postgres_staff_host_publishes_and_lists_pass_seasons_from_panel() -> TestResult {
    let name = "postgres_staff_host_publishes_and_lists_pass_seasons_from_panel";
    if std::env::var("HV102_STAFF_TEST_CHILD").as_deref() != Ok(name) {
        for flag in ["false", "true"] {
            staff_case(name, &[("OTERYN_SEASON_PASS_ENABLED", flag)])?;
        }
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let publisher = TestStaff::create(&db.pool, "platform_admin").await?;
    let nonpublisher = TestStaff::create(&db.pool, "security_admin").await?;
    let app = pass_app(&db.pool)?;
    let enabled = std::env::var("OTERYN_SEASON_PASS_ENABLED").as_deref() == Ok("true");
    let existing: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO pass_seasons(id,starts_at,ends_at,price)
         VALUES(uuidv7(),now()-interval '1 day',now()+interval '41 days',10) RETURNING id",
    )
    .fetch_one(&db.pool)
    .await?;
    use time::format_description::well_known::Rfc3339;
    let mut start = time::OffsetDateTime::now_utc() + time::Duration::days(45);
    for lang in ["en", "pl"] {
        let path = format!("/admin/pass/{lang}/operator");
        let panel = app
            .clone()
            .oneshot(publisher.get(&format!("/admin?lang={lang}"), STAFF)?)
            .await?;
        let html = response_html(panel, StatusCode::OK).await?;
        assert_eq!(html.contains(&format!("href=\"{path}\"")), enabled);
        let get = |host| publisher.get(&path, host);
        assert_eq!(
            app.clone().oneshot(get(PUBLIC)?).await?.status(),
            StatusCode::NOT_FOUND
        );
        let player_path = format!("/{lang}/pass");
        let player = app
            .clone()
            .oneshot(publisher.get(&player_path, PUBLIC)?)
            .await?;
        let expected = if enabled {
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        };
        assert!(!response_html(player, expected).await?.contains(&path));
        assert_eq!(
            app.clone()
                .oneshot(publisher.get(&player_path, STAFF)?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        if !enabled {
            assert_eq!(
                app.clone().oneshot(get(STAFF)?).await?.status(),
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                app.clone()
                    .oneshot(publisher.post(&path, STAFF, String::new())?)
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );
            continue;
        }
        assert_eq!(
            app.clone()
                .oneshot(nonpublisher.get(&path, STAFF)?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        let html = response_html(app.clone().oneshot(get(STAFF)?).await?, StatusCode::OK).await?;
        assert!(html.contains(&format!("<html lang=\"{lang}\">")));
        assert!(html.contains(&format!("action=\"{path}\"")));
        let id = uuid::Uuid::now_v7();
        let definition = serde_json::json!({
            "id": id, "starts_at": start.format(&Rfc3339)?, "ends_at": (start + time::Duration::days(42)).format(&Rfc3339)?, "price": 50,
            "challenges": [{"id": uuid::Uuid::now_v7(), "source": "portal", "metric": "daily_puzzles.solved", "target": 1, "xp": 5}],
            "rewards": [{"id": uuid::Uuid::now_v7(), "paid": false, "xp": 5, "grant_key": "test.frame", "grant_revision": "1"}],
        });
        let post = |host, csrf: &str, definition: &str| {
            let data = serde_urlencoded::to_string([("_csrf", csrf), ("definition", definition)])?;
            publisher.post(&path, host, data)
        };
        assert_eq!(
            app.clone()
                .oneshot(post(STAFF, "invalid", "{}")?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone()
                .oneshot(post(STAFF, csrf_token(&html)?, "{}")?)
                .await?
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let mut wrong_origin = post(STAFF, csrf_token(&html)?, "{}")?;
        wrong_origin
            .headers_mut()
            .insert(header::ORIGIN, format!("https://{PUBLIC}").parse()?);
        assert_eq!(
            app.clone().oneshot(wrong_origin).await?.status(),
            StatusCode::FORBIDDEN
        );
        let definition = definition.to_string();
        if lang == "en" {
            sqlx::query("ALTER TABLE audit_log ADD CONSTRAINT reject_pass_publication CHECK (action <> 'pass.season.published')")
                .execute(&db.pool).await?;
            let failed = app
                .clone()
                .oneshot(post(STAFF, csrf_token(&html)?, &definition)?)
                .await?;
            assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
            let persisted: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT FROM pass_seasons WHERE id=$1)")
                    .bind(id)
                    .fetch_one(&db.pool)
                    .await?;
            assert!(!persisted);
            sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT reject_pass_publication")
                .execute(&db.pool)
                .await?;
        }
        let published = app
            .clone()
            .oneshot(post(STAFF, csrf_token(&html)?, &definition)?)
            .await?;
        assert_eq!(published.status(), StatusCode::SEE_OTHER);
        assert_eq!(published.headers()[header::LOCATION], path);
        let restarted = pass_app(&db.pool)?;
        assert_eq!(
            restarted
                .clone()
                .oneshot(post(STAFF, &publisher.csrf, &definition)?)
                .await?
                .status(),
            StatusCode::CONFLICT
        );
        let schedule = response_html(restarted.oneshot(get(STAFF)?).await?, StatusCode::OK).await?;
        assert!(schedule.contains(&id.to_string()));
        assert!(schedule.contains(&existing.to_string()));
        let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE actor=$1 AND action='pass.season.published' AND target=$2")
            .bind(publisher.account).bind(id.to_string()).fetch_one(&db.pool).await?;
        assert_eq!(audits, 1);
        start += time::Duration::days(45);
    }
    if enabled {
        sqlx::query(
            "UPDATE account_mfa_tokens SET expires_at=clock_timestamp() WHERE account_id=$1",
        )
        .bind(publisher.account)
        .execute(&db.pool)
        .await?;
        assert_eq!(
            app.oneshot(publisher.get("/admin/pass/en/operator", STAFF)?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    db.close().await
}

#[tokio::test]
async fn postgres_configured_fixed_set_publication_reaches_player_catalogue() -> TestResult {
    use serde_json::json;
    use uuid::Uuid;

    if !staff_case(
        "postgres_configured_fixed_set_publication_reaches_player_catalogue",
        &[
            ("OTERYN_COLLECTION_SETS_ENABLED", "true"),
            ("OTERYN_COLLECTION_ENABLED", "true"),
            ("OTERYN_WORLD_ENABLED", "true"),
        ],
    )? {
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let publisher = TestStaff::create(pool, "platform_admin").await?;
    let denied = TestStaff::create(pool, "security_admin").await?;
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
            std::env::var(key).ok()
        })?;
        configured(oteryn_web::register::configured(app))
    };
    let post = |staff: &TestStaff, host, csrf: &str, body: serde_json::Value| {
        browser_request("/admin/collection/fixed-sets", host)
            .method(Method::POST)
            .header(header::COOKIE, &staff.cookie)
            .header(header::ORIGIN, format!("https://{host}"))
            .header("x-csrf-token", csrf)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
    };
    let id = Uuid::now_v7();
    let offer = json!({"id":id,"version":1,"price":10,"cards":[{"card_id":card,"quantity":2}]});
    for flag in [
        "OTERYN_COLLECTION_SETS_ENABLED",
        "OTERYN_WORLD_ENABLED",
        "OTERYN_ADMIN_PANEL",
    ] {
        assert_eq!(
            compose(Some(flag))?
                .oneshot(post(&publisher, STAFF, &publisher.csrf, offer.clone())?)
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
            &publisher.csrf,
            offer.clone(),
            StatusCode::NOT_FOUND,
        ),
        (
            &denied,
            STAFF,
            &denied.csrf,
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
            &publisher.csrf,
            json!({"id":id,"version":1,"price":0,"cards":[]}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            &publisher,
            STAFF,
            &publisher.csrf,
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
            .oneshot(post(&publisher, STAFF, &publisher.csrf, offer.clone())?)
            .await?
            .status(),
        StatusCode::NO_CONTENT
    );
    let mut conflicting = offer.clone();
    conflicting["price"] = json!(11);
    assert_eq!(
        restarted
            .clone()
            .oneshot(post(&publisher, STAFF, &publisher.csrf, conflicting)?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    for (lang, name) in [("en", "Rat"), ("pl", "Szczur")] {
        let html = response_html(
            restarted
                .clone()
                .oneshot(publisher.get(&format!("/{lang}/collection-pvp"), PUBLIC)?)
                .await?,
            StatusCode::OK,
        )
        .await?;
        assert!(html.contains(&id.to_string()));
        assert!(html.contains(name));
    }
    sqlx::query("UPDATE collection_pvp_sets SET published=false WHERE id=$1")
        .bind(id)
        .execute(pool)
        .await?;
    assert_eq!(
        restarted
            .oneshot(post(&publisher, STAFF, &publisher.csrf, offer)?)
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

#[tokio::test]
async fn postgres_staff_sanction_confirmation_returns_to_scoped_list_and_detail() -> TestResult {
    use uuid::Uuid;

    let name = "postgres_staff_sanction_confirmation_returns_to_scoped_list_and_detail";
    if std::env::var("HV102_STAFF_TEST_CHILD").as_deref() != Ok(name) {
        for flag in ["false", "true"] {
            staff_case(
                name,
                &[
                    ("OTERYN_ADMIN_CONSOLE", flag),
                    ("OTERYN_ACCOUNT_CREDENTIALS", "false"),
                ],
            )?;
        }
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let mut staff = TestStaff::create(pool, "game_master_senior").await?;
    let denied = TestStaff::create(pool, "security_admin").await?;
    let app = configured(oteryn_web::register::configured(
        crate::credentials_http::configured_staff_router(pool.clone())?.merge(
            oteryn_admin::console::access::configured_router(pool.clone())?,
        ),
    ))?;
    let list = "/admin/console/sanctions";
    let confirmation = "/admin/console/sanctions/confirm";
    if std::env::var("OTERYN_ADMIN_CONSOLE").as_deref() != Ok("true") {
        for path in [list, confirmation] {
            assert_eq!(
                app.clone().oneshot(staff.get(path, STAFF)?).await?.status(),
                StatusCode::NOT_FOUND
            );
        }
        return db.close().await;
    }

    let target: Uuid = sqlx::query_scalar(
        "WITH w AS (INSERT INTO world_status(id,name) VALUES(uuidv7(),'Review world') RETURNING id)
         INSERT INTO admin_sanction_review_targets(world_id,account_id,character_id)
         SELECT id,$1,uuidv7() FROM w RETURNING admin_sanction_review_targets.id",
    )
    .bind(denied.account)
    .fetch_one(pool)
    .await?;
    let report: Uuid = sqlx::query_scalar(
        "INSERT INTO player_reports(reporter_account_id,request_key,report_type,category,target_reference)
         VALUES($1,uuidv7(),'player','conduct',($1::uuid)::text) RETURNING id",
    ).bind(denied.account).fetch_one(pool).await?;
    sqlx::query("INSERT INTO admin_sanction_review_grants(staff_id,target_id) VALUES($1,$2)")
        .bind(staff.account)
        .bind(target)
        .execute(pool)
        .await?;

    let public = TestStaff::session(pool, staff.account).await?;
    let mut review = None;
    for lang in ["en", "pl"] {
        let query = review.map_or_else(
            || format!("lang={lang}"),
            |id| format!("lang={lang}&id={id}"),
        );
        let path = format!("{list}?{query}");
        let confirm = format!("{confirmation}?{query}");
        let html = response_html(
            app.clone().oneshot(staff.get(&path, STAFF)?).await?,
            StatusCode::OK,
        )
        .await?;
        assert!(
            html.contains(&format!("href=\"{}\"", confirm.replace('&', "&#38;")))
                || html.contains(&format!("href=\"{}\"", confirm.replace('&', "&amp;")))
        );
        assert_eq!(
            app.clone()
                .oneshot(public.get(&confirm, PUBLIC)?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            app.clone()
                .oneshot(denied.get(&confirm, STAFF)?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone()
                .oneshot(staff.get(&format!("{confirm}&return_to=https://invalid.test"), STAFF)?)
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );

        let html = response_html(
            app.clone().oneshot(staff.get(&confirm, STAFF)?).await?,
            StatusCode::OK,
        )
        .await?;
        assert!(html.contains(&format!("<html lang=\"{lang}\">")));
        let csrf = csrf_token(&html)?.to_owned();
        let post = |password: &str, csrf: &str| {
            let data =
                serde_urlencoded::to_string([("_csrf", csrf), ("current_password", password)])?;
            staff.post(&confirm, STAFF, data)
        };
        assert_eq!(
            app.clone()
                .oneshot(post("test password", "bad")?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        if lang == "en" {
            let refused = app.clone().oneshot(post("wrong password", &csrf)?).await?;
            assert_eq!(refused.status(), StatusCode::FOUND);
            assert_eq!(refused.headers()[header::LOCATION], confirm);
            let events: i64 = sqlx::query_scalar("SELECT count(*) FROM credential_security_events WHERE account_id=$1 AND kind='sudo_confirmed'")
                .bind(staff.account).fetch_one(pool).await?;
            assert_eq!(events, 0);
        }
        let previous = post("test password", &csrf)?;
        let success = app.clone().oneshot(post("test password", &csrf)?).await?;
        assert_eq!(success.status(), StatusCode::FOUND);
        assert_eq!(success.headers()[header::LOCATION], path);
        let rotated = session_cookie(&success)?;
        assert_ne!(rotated, staff.cookie);
        assert_eq!(
            app.clone().oneshot(previous).await?.status(),
            StatusCode::FORBIDDEN
        );
        staff.cookie = rotated;
        let html = response_html(
            app.clone().oneshot(staff.get(&path, STAFF)?).await?,
            StatusCode::OK,
        )
        .await?;
        assert!(!html.contains(confirmation));
        if review.is_none() {
            staff.csrf = csrf_token(&html)?.to_owned();
            let data = format!(
                "_csrf={}&lang={lang}&target={target}&report={report}&kind=ban&reason=conduct&expires=",
                staff.csrf
            );
            let proposed = app.clone().oneshot(staff.post(list, STAFF, data)?).await?;
            assert_eq!(proposed.status(), StatusCode::SEE_OTHER);
            let id: Uuid = sqlx::query_scalar(
                "SELECT id FROM admin_sanction_reviews WHERE requested_by=$1 AND report_id=$2",
            )
            .bind(staff.account)
            .bind(report)
            .fetch_one(pool)
            .await?;
            assert!(
                proposed.headers()[header::LOCATION]
                    .to_str()?
                    .ends_with(&id.to_string())
            );
            review = Some(id);
            // Ten minutes remaining is already outside the review's five-minute window.
            sqlx::query("UPDATE web_sessions SET sudo_until=clock_timestamp()+interval '10 minutes' WHERE account_id=$1 AND sudo_until IS NOT NULL")
                .bind(staff.account).execute(pool).await?;
        }
    }
    let (staff_sudo, public_sudo, events): (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE sudo_until>clock_timestamp()+interval '10 minutes'),
                count(*) FILTER (WHERE sudo_until IS NULL),
                (SELECT count(*) FROM credential_security_events WHERE account_id=$1 AND kind='sudo_confirmed')
         FROM web_sessions WHERE account_id=$1",
    ).bind(staff.account).fetch_one(pool).await?;
    assert_eq!((staff_sudo, public_sudo, events), (1, 1, 2));
    db.close().await
}

#[tokio::test]
async fn postgres_staff_password_only_tabs_keep_form_target_on_retry() -> TestResult {
    if !staff_case(
        "postgres_staff_password_only_tabs_keep_form_target_on_retry",
        &[
            ("OTERYN_ACCOUNT_LOGIN", "true"),
            ("OTERYN_ACCOUNT_MFA", "false"),
        ],
    )? {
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
    let action = login_form_action(&html)?.to_owned();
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
    let refusal = app
        .clone()
        .oneshot(post(&action, "wrong+password")?)
        .await?;
    assert_eq!(refusal.status(), StatusCode::FOUND);
    assert_eq!(refusal.headers()[header::LOCATION], sign_in);
    let signed_in = app.clone().oneshot(post(&action, "test+password")?).await?;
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
    let replay = app.clone().oneshot(post(&action, "test+password")?).await?;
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
