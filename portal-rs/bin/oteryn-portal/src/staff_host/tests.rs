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

async fn staff_account(pool: &PgPool) -> TestResult<(uuid::Uuid, Vec<String>)> {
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

async fn grant_platform_admin(pool: &PgPool, account: uuid::Uuid) -> TestResult {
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
    let (account, codes) = staff_account(pool).await?;
    grant_platform_admin(pool, account).await?;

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
    let app = crate::mfa_http::configured(app, pool.clone()).await?;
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

async fn pass_publication_app(pool: PgPool) -> TestResult<Router> {
    let (admin, pass) = crate::admin_and_pass_routes(pool.clone())?;
    let app = public_routes(pool.clone())
        .merge(admin)
        .merge(crate::login_http::configured_router(pool.clone()));
    let app = crate::mfa_http::configured(app, pool.clone())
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
    let (account, codes) = staff_account(pool).await?;
    grant_platform_admin(pool, account).await?;
    let cookie = if panel_enabled {
        finish_mfa(&app, STAFF, "/en/login", &codes[0], "/admin").await?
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
                "xp": 5, "grant_key": "test.frame", "grant_revision": "1",
            }],
        })
        .to_string();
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
        sqlx::query(
            "UPDATE pass_seasons SET starts_at=starts_at-interval '46 days',
                 ends_at=ends_at-interval '46 days' WHERE id=$1",
        )
        .bind(published[0])
        .execute(pool)
        .await?;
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
            assert!(page.contains("test.frame"));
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
