use super::*;
use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    http::Request as HttpRequest,
    routing::{get, post},
};
use tower::ServiceExt;
type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn superseded_login_restarts_only_for_explicit_same_origin_get() -> TestResult {
    for (method, path, site, restart) in [
        (
            Method::GET,
            "/en/login?restart_session=1",
            Some("same-origin"),
            true,
        ),
        (
            Method::GET,
            "/pl/mfa/login?restart_session=1",
            Some("same-origin"),
            true,
        ),
        (
            Method::HEAD,
            "/en/login?restart_session=1",
            Some("same-origin"),
            false,
        ),
        (Method::GET, "/en/login?restart_session=1", None, false),
        (
            Method::GET,
            "/en/login?restart_session=1",
            Some("same-site"),
            false,
        ),
        (
            Method::GET,
            "/en/login?restart_session=1&native_login=x",
            Some("same-origin"),
            false,
        ),
    ] {
        let mut builder = HttpRequest::builder().method(method).uri(path);
        if let Some(site) = site {
            builder = builder.header("sec-fetch-site", site);
        }
        let response = superseded_login(&builder.body(Body::empty())?, None);
        assert_eq!(response.is_none(), restart, "{path} ({site:?})");
        if let Some(response) = response {
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert!(!response.headers().contains_key(header::SET_COOKIE));
        }
    }
    assert!(!login_navigation("/en/account/sessions"));
    Ok(())
}

#[test]
fn oauth_restart_requires_same_origin_get_and_keeps_the_original_authorize_query() -> TestResult {
    let target = "/oauth/authorize?state=a%2Bb&client_id=native-test";
    let link = oauth_restart_link(target).ok_or("missing restart link")?;
    for (method, sites, allowed) in [
        (Method::GET, &["same-origin"][..], true),
        (Method::GET, &[][..], false),
        (Method::GET, &["cross-site"][..], false),
        (Method::GET, &["same-origin", "same-origin"][..], false),
        (Method::HEAD, &["same-origin"][..], false),
        (Method::POST, &["same-origin"][..], false),
    ] {
        let mut request = HttpRequest::builder().method(method).uri(&link);
        for site in sites {
            request = request.header("sec-fetch-site", *site);
        }
        let mut request = request.body(Body::empty())?;
        assert_eq!(prepare_oauth_restart(&mut request), allowed);
        if allowed {
            assert_eq!(request.uri(), target);
            assert_eq!(
                request
                    .extensions()
                    .get::<axum::extract::OriginalUri>()
                    .ok_or("original URI")?
                    .0,
                target
            );
        } else {
            assert_eq!(request.uri(), link.as_str());
        }
    }
    for target in [
        "https://elsewhere.test/oauth/authorize?scope=game",
        "/oauth/challenge?state=abc",
        "/oauth/authorize?",
        "/oauth/authorize?state=abc#fragment",
        "/oauth/authorize?state=abc\\xyz",
    ] {
        assert!(oauth_restart_link(target).is_none(), "{target}");
    }
    let native = superseded_login(
        &HttpRequest::get("/en/login?native_login=x").body(Body::empty())?,
        Some(&link),
    )
    .ok_or("missing conflict")?;
    assert_eq!(native.status(), StatusCode::CONFLICT);
    Ok(())
}

pub(crate) struct Database {
    pub(crate) pool: PgPool,
    admin: PgPool,
    schema: String,
}
impl Database {
    pub(crate) async fn new() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED session database test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = oteryn_db::lazy_pool(&url)?;
        let schema = format!(
            "session_test_{}",
            random_token()?.chars().take(32).collect::<String>()
        );
        // The identifier consists solely of a fixed prefix and generated hexadecimal bytes.
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let search_path = schema.clone();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(4)
            .after_connect(move |connection, _| {
                let search_path = search_path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path', $1, false)")
                        .bind(search_path)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        Ok(Some(Self {
            pool,
            admin,
            schema,
        }))
    }
    pub(crate) async fn close(self) -> TestResult {
        self.pool.close().await;
        // The schema name was generated above and never includes external input.
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
}
fn app(pool: PgPool) -> Router {
    let mut layer = SessionLayer::new(pool);
    layer
        .csrf
        .trusted_origins
        .push("https://portal.test".into());
    layer
        .csrf
        .api_allow_list
        .push((axum::http::Method::POST, "/api/exempt".into()));
    Router::new()
        .route(
            "/form",
            get(|Extension(session): Extension<BrowserSession>| async move {
                session
                    .csrf_token()
                    .await
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
            })
            .post(|body: String| async move { body }),
        )
        .route("/api/exempt", post(|| async { StatusCode::NO_CONTENT }))
        .route("/api/protected", post(|| async { StatusCode::NO_CONTENT }))
        .layer(axum::middleware::from_fn_with_state(layer, middleware))
}
async fn credentials(app: &Router) -> Result<(String, String), Box<dyn std::error::Error>> {
    let response = app
        .clone()
        .oneshot(HttpRequest::get("/form").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()[header::SET_COOKIE].to_str()?.to_owned();
    for attribute in ["Secure", "HttpOnly", "SameSite=Lax", "Path=/"] {
        assert!(cookie.contains(attribute));
    }
    assert!(!cookie.contains("Domain="));
    let token = String::from_utf8(to_bytes(response.into_body(), 1024).await?.to_vec())?;
    Ok((
        cookie.split(';').next().ok_or("missing cookie")?.into(),
        token,
    ))
}

#[tokio::test]
async fn database_cookie_csrf_and_api_allow_list() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let pool = db.pool.clone();
    let app = app(pool);
    let (cookie, token) = credentials(&app).await?;
    for (supplied, origin, site, expected) in [
        (None, None, None, StatusCode::FORBIDDEN),
        (Some("wrong"), None, None, StatusCode::FORBIDDEN),
        (
            Some(token.as_str()),
            Some("https://evil.test"),
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            Some(token.as_str()),
            Some("null"),
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            Some(token.as_str()),
            Some("https://portal.test"),
            Some("cross-site"),
            StatusCode::FORBIDDEN,
        ),
        (
            Some(token.as_str()),
            Some("https://portal.test"),
            Some("same-origin"),
            StatusCode::OK,
        ),
        (Some(token.as_str()), None, None, StatusCode::OK),
    ] {
        let mut request = HttpRequest::post("/form").header(header::COOKIE, &cookie);
        if let Some(token) = supplied {
            request = request.header("x-csrf-token", token);
        }
        if let Some(origin) = origin {
            request = request.header(header::ORIGIN, origin);
        }
        if let Some(site) = site {
            request = request.header("sec-fetch-site", site);
        }
        assert_eq!(
            app.clone()
                .oneshot(request.body(Body::empty())?)
                .await?
                .status(),
            expected
        );
    }
    for (body, expected) in [
        (
            format!("_csrf={token}&message=hello%20world"),
            StatusCode::OK,
        ),
        (
            format!("_csrf={token}&_csrf={token}"),
            StatusCode::FORBIDDEN,
        ),
        ("message=missing".into(), StatusCode::FORBIDDEN),
    ] {
        let response = app
            .clone()
            .oneshot(
                HttpRequest::post("/form")
                    .header(header::COOKIE, &cookie)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body.clone()))?,
            )
            .await?;
        assert_eq!(response.status(), expected);
        if expected == StatusCode::OK {
            assert_eq!(to_bytes(response.into_body(), 1024).await?, body);
        }
    }
    for (path, content_type, status) in [
        ("/api/exempt", "application/json", StatusCode::NO_CONTENT),
        (
            "/api/exempt",
            "application/x-www-form-urlencoded",
            StatusCode::FORBIDDEN,
        ),
        ("/api/protected", "application/json", StatusCode::FORBIDDEN),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(
                    HttpRequest::post(path)
                        .header(header::CONTENT_TYPE, content_type)
                        .body(Body::empty())?
                )
                .await?
                .status(),
            status
        );
    }
    db.close().await
}

#[tokio::test]
async fn database_rejects_duplicate_csrf_headers() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let app = app(db.pool.clone());
    let (cookie, token) = credentials(&app).await?;
    let request = || {
        HttpRequest::post("/form")
            .header(header::COOKIE, &cookie)
            .header(header::ORIGIN, "https://portal.test")
            .header("x-csrf-token", &token)
    };
    let single = app.clone().oneshot(request().body(Body::empty())?).await?;
    let mut duplicates = Vec::new();
    for (name, value) in [
        (header::ORIGIN, "https://portal.test"),
        (header::HeaderName::from_static("x-csrf-token"), &token),
    ] {
        let response = app
            .clone()
            .oneshot(request().header(&name, value).body(Body::empty())?)
            .await?;
        duplicates.push((name, response.status()));
    }
    db.close().await?;
    assert_eq!(single.status(), StatusCode::OK);
    for (name, status) in duplicates {
        assert_eq!(status, StatusCode::FORBIDDEN, "duplicate {name}");
    }
    Ok(())
}

#[test]
fn public_router_session_deadlines() -> TestResult {
    const EXPECTED_IDLE: &str = "OTERYN_TEST_EXPECTED_SESSION_IDLE_SECONDS";
    const DEPLOYMENT_IDLE: &str = "OTERYN_SESSION_IDLE_SECONDS";

    if let Ok(expected) = std::env::var(EXPECTED_IDLE) {
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(check_public_router_session_deadlines(expected.parse()?));
    }

    // Run each deployment in its own process so environment changes are isolated.
    for (value, expected) in [
        (None, "2700"),
        (Some("600"), "600"),
        (Some("invalid"), "2700"),
        (Some("0"), "2700"),
        (Some("86401"), "2700"),
    ] {
        let mut child = std::process::Command::new(std::env::current_exe()?);
        child
            .args([
                "--exact",
                "session::tests::public_router_session_deadlines",
                "--nocapture",
            ])
            .env(EXPECTED_IDLE, expected);
        if let Some(value) = value {
            child.env(DEPLOYMENT_IDLE, value);
        } else {
            child.env_remove(DEPLOYMENT_IDLE);
        }
        assert!(
            child.status()?.success(),
            "deployment idle setting {value:?}"
        );
    }
    Ok(())
}

async fn check_public_router_session_deadlines(expected_idle: i32) -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    sqlx::query("UPDATE registration_abuse_policy SET enabled=true WHERE singleton")
        .execute(&db.pool)
        .await?;
    oteryn_db::test_support::seed_final_signup_editions(
        &db.pool,
        oteryn_identity::consents::DEFAULT_LEGAL_VERSION,
    )
    .await?;
    let app = crate::router(
        crate::AppState {
            db: db.pool.clone(),
        },
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../static"),
    );
    let response = app
        .clone()
        .oneshot(HttpRequest::get("/en/register").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("missing session cookie")?;
    let (name, id) = cookie.split_once('=').ok_or("missing session ID")?;
    assert_eq!(name, COOKIE_NAME);
    let digest = hash(id);
    let deadlines = || async {
        sqlx::query_as::<_, (i32, OffsetDateTime, OffsetDateTime, OffsetDateTime)>(
            "SELECT extract(epoch FROM idle_expires_at - last_seen_at)::int,
                    idle_expires_at, absolute_expires_at, created_at
             FROM web_sessions WHERE id_hash=$1",
        )
        .bind(&digest)
        .fetch_one(&db.pool)
        .await
    };
    let (created_idle, _, absolute, created_at) = deadlines().await?;

    // Make the next request refresh a live session with an earlier idle deadline.
    sqlx::query("UPDATE web_sessions SET last_seen_at=now()-interval '10 minutes', idle_expires_at=now()+interval '1 minute' WHERE id_hash=$1")
        .bind(&digest)
        .execute(&db.pool)
        .await?;
    let refresh = || {
        HttpRequest::get("/en/register")
            .header(header::COOKIE, cookie)
            .body(Body::empty())
    };
    let response = app.clone().oneshot(refresh()?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let (refreshed_idle, _, refreshed_absolute, _) = deadlines().await?;

    let explicit = SessionConfig {
        idle_seconds: 120,
        absolute_seconds: 300,
    };
    let response = app
        .clone()
        .layer(Extension(explicit))
        .oneshot(refresh()?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let (explicit_idle, _, explicit_absolute, _) = deadlines().await?;

    let cap: OffsetDateTime = sqlx::query_scalar("UPDATE web_sessions SET absolute_expires_at=now()+interval '30 seconds' WHERE id_hash=$1 RETURNING absolute_expires_at")
        .bind(&digest)
        .fetch_one(&db.pool)
        .await?;
    let response = app.oneshot(refresh()?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let (_, capped_idle, capped_absolute, _) = deadlines().await?;
    db.close().await?;

    assert_eq!((absolute - created_at).whole_seconds(), 86_400);
    assert_eq!(
        (created_idle, refreshed_idle),
        (expected_idle, expected_idle),
        "idle lifetimes at creation and after refresh"
    );
    assert_eq!(refreshed_absolute, absolute);
    assert_eq!(
        explicit_idle, 120,
        "request-layer override must take precedence"
    );
    assert_eq!(explicit_absolute, absolute);
    assert_eq!(capped_idle, cap);
    assert_eq!(capped_absolute, cap);
    Ok(())
}

#[tokio::test]
async fn database_anonymous_reset_starts_fresh_only_after_deletion() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let layer = SessionLayer::new(db.pool.clone());
    let winner = BrowserSession::new(db.pool.clone(), layer.config, None, "");
    let csrf = winner.csrf_token().await?;
    let old_cookie = winner.inner.lock().await.cookie.clone().ok_or("cookie")?;
    let presented = old_cookie.split(';').next().ok_or("token")?.to_owned();
    let admitted = || -> Result<HttpRequest<Body>, axum::http::Error> {
        HttpRequest::builder()
            .header(header::COOKIE, &presented)
            .body(Body::empty())
    };
    let stale = run(&layer, &mut admitted()?, true).await?;
    assert_eq!(stale.existing_csrf_token().await, Some(csrf));

    // A row another request rotated still exists, so the stale copy is refused.
    rotate(&winner, PrivilegeChange::ResetAnonymous).await?;
    assert!(matches!(
        rotate(&stale, PrivilegeChange::ResetAnonymous).await,
        Err(sqlx::Error::RowNotFound)
    ));
    let stored_hashes: Vec<Vec<u8>> = sqlx::query_scalar("SELECT id_hash FROM web_sessions")
        .fetch_all(&db.pool)
        .await?;
    assert_eq!(
        stored_hashes,
        vec![winner.identity_hash().await.ok_or("hash")?]
    );

    // After deletion the admitted request starts a fresh anonymous session.
    let rotated = winner.inner.lock().await.cookie.clone().ok_or("cookie")?;
    let presented = rotated.split(';').next().ok_or("token")?.to_owned();
    let admitted = run(
        &layer,
        &mut HttpRequest::builder()
            .header(header::COOKIE, &presented)
            .body(Body::empty())?,
        true,
    )
    .await?;
    sqlx::query("DELETE FROM web_sessions")
        .execute(&db.pool)
        .await?;
    rotate(&admitted, PrivilegeChange::ResetAnonymous).await?;
    let fresh = admitted.identity_hash().await.ok_or("hash")?;
    let stored: Vec<(Vec<u8>, Option<Uuid>)> =
        sqlx::query_as("SELECT id_hash,account_id FROM web_sessions")
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(stored, vec![(fresh, None)]);
    db.close().await
}

#[tokio::test]
async fn database_rotation_preserves_typed_data_and_revokes_old_id() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let pool = db.pool.clone();
    let session = BrowserSession::new(
        pool.clone(),
        SessionConfig::default(),
        Some("127.0.0.1".parse()?),
        "agent\nsummary",
    );
    let key = SessionKey::<Vec<String>>::new("flash");
    session.set(key, &vec!["saved".into()]).await?;
    let old = session
        .inner
        .lock()
        .await
        .record
        .as_ref()
        .ok_or("missing record")?
        .id
        .clone();
    let old_csrf = session.csrf_token().await?;
    let account = Uuid::from_u128(42);
    rotate(&session, PrivilegeChange::Login(account)).await?;
    let new = session
        .inner
        .lock()
        .await
        .record
        .as_ref()
        .ok_or("missing record")?
        .id
        .clone();
    assert_ne!(old, new);
    assert_ne!(old_csrf, session.csrf_token().await?);
    assert_eq!(session.account_id().await, Some(account));
    assert_eq!(
        session.get(SessionKey::<Vec<String>>::new("flash")).await?,
        Some(vec!["saved".into()])
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE id_hash=$1")
        .bind(hash(&old))
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 0);
    let stored: (Vec<u8>, Option<String>, String) = sqlx::query_as(
        "SELECT id_hash, host(ip), user_agent_summary FROM web_sessions WHERE id_hash=$1",
    )
    .bind(hash(&new))
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored.0.len(), 32);
    assert_ne!(stored.0, new.as_bytes());
    assert_eq!(stored.1.as_deref(), Some("127.0.0.1"));
    assert_eq!(stored.2, "agentsummary");
    rotate(&session, PrivilegeChange::Sudo(OffsetDateTime::now_utc())).await?;
    rotate(&session, PrivilegeChange::Logout).await?;
    assert!(session.inner.lock().await.record.is_none());
    assert!(
        session
            .inner
            .lock()
            .await
            .cookie
            .as_ref()
            .is_some_and(|v| v.contains("Max-Age=0"))
    );
    assert_eq!(session.get(SessionKey::<String>::new("flash")).await?, None);
    let anonymous = BrowserSession::new(pool, SessionConfig::default(), None, "");
    assert!(
        rotate(&anonymous, PrivilegeChange::Sudo(OffsetDateTime::now_utc()))
            .await
            .is_err()
    );
    assert!(
        anonymous
            .set(SessionKey::new(""), &"invalid")
            .await
            .is_err()
    );
    db.close().await
}

#[tokio::test]
async fn superseded_oauth_authorization_can_be_reloaded_with_successor_cookie() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let session = BrowserSession::new(db.pool.clone(), SessionConfig::default(), None, "");
    session.csrf_token().await?;
    let token = async || {
        session
            .inner
            .lock()
            .await
            .record
            .as_ref()
            .map(|record| record.id.clone())
            .ok_or("missing session token")
    };
    let old = token().await?;
    let account = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES($1,$1::text||'@example.invalid','test','active',clock_timestamp(),'en')")
        .bind(account)
        .execute(&db.pool)
        .await?;
    let generation: i64 =
        sqlx::query_scalar("SELECT native_security_generation FROM accounts WHERE id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    rotate(
        &session,
        PrivilegeChange::AuthorizedLogin(account, generation),
    )
    .await?;
    let successor = token().await?;
    let config = oteryn_gameauth::oauth::Config {
        enabled: true,
        clients: vec![oteryn_gameauth::oauth::Client {
            client_id: "fixture".into(),
            redirect_uris: vec!["http://127.0.0.1:43210/callback".into()],
        }],
        ..Default::default()
    };
    let app =
        oteryn_gameauth::oauth::browser_routes_with(db.pool.clone(), config, Default::default())
            .route_layer(axum::middleware::from_fn(
                |Extension(session): Extension<BrowserSession>,
                 mut request: Request,
                 next: Next| async move {
                    if let Some(session_hash) = session.identity_hash().await {
                        request
                            .extensions_mut()
                            .insert(oteryn_gameauth::oauth::BrowserProof {
                                session_hash,
                                mfa_grant_hash: None,
                            });
                    }
                    request
                        .extensions_mut()
                        .insert(oteryn_gameauth::oauth::Browser {
                            account: session.account_id().await,
                            csrf: session.existing_csrf_token().await.unwrap_or_default(),
                            language: "en".into(),
                            login_enabled: true,
                        });
                    next.run(request).await
                },
            ))
            .route_layer(axum::middleware::from_fn_with_state(
                SessionLayer::new(db.pool.clone()),
                middleware,
            ));
    let authorize = |token: &str| {
        HttpRequest::get(concat!(
            "/oauth/authorize?response_type=code&client_id=fixture",
            "&redirect_uri=http%3A%2F%2F127.0.0.1%3A43210%2Fcallback",
            "&scope=account%3Aread&state=state-for-test-1234",
            "&code_challenge_method=S256&code_challenge=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
        ))
        .header(header::COOKIE, format!("{COOKIE_NAME}={token}"))
        .header(header::ACCEPT_LANGUAGE, "en-US")
        .body(Body::empty())
    };
    let stale = app.clone().oneshot(authorize(&old)?).await?;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    assert_eq!(stale.headers()[header::CACHE_CONTROL], "private, no-store");
    assert!(!stale.headers().contains_key(header::LOCATION));
    assert!(!stale.headers().contains_key(header::SET_COOKIE));
    assert_eq!(
        to_bytes(stale.into_body(), 1024).await?,
        "Your session changed. Reload this page to continue."
    );
    let retried = app.oneshot(authorize(&successor)?).await?;
    assert_eq!(retried.status(), StatusCode::OK);
    db.close().await
}

#[tokio::test]
async fn database_idle_and_absolute_expiry_and_cleanup() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let pool = db.pool.clone();
    let layer = SessionLayer::new(pool.clone());
    for idle in [true, false] {
        let session = BrowserSession::new(pool.clone(), SessionConfig::default(), None, "");
        session.csrf_token().await?;
        let id = session
            .inner
            .lock()
            .await
            .record
            .as_ref()
            .ok_or("missing record")?
            .id
            .clone();
        sqlx::query("UPDATE web_sessions SET idle_expires_at=CASE WHEN $2 THEN now()-interval '1 second' ELSE idle_expires_at END, absolute_expires_at=CASE WHEN $2 THEN absolute_expires_at ELSE now()-interval '1 second' END WHERE id_hash=$1")
        .bind(hash(&id)).bind(idle)
        .execute(&pool)
        .await?;
        let mut request = HttpRequest::get("/")
            .header(header::COOKIE, format!("{COOKIE_NAME}={id}"))
            .body(Body::empty())?;
        assert!(
            run(&layer, &mut request, true)
                .await?
                .inner
                .lock()
                .await
                .record
                .is_none()
        );
        assert!(
            session
                .set(SessionKey::new("pending"), &true)
                .await
                .is_err()
        );
        assert!(
            rotate(&session, PrivilegeChange::Login(Uuid::from_u128(42)))
                .await
                .is_err()
        );
        let cleanup = SessionCleanup { pool: pool.clone() };
        oteryn_db::test_support::contend_authority_writer(
            &pool,
            &hash(&id),
            oteryn_db::outbox::Cleanup::clean(&cleanup),
        )
        .await??;
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE id_hash=$1")
            .bind(hash(&id))
            .fetch_one(&pool)
            .await?;
        assert_eq!(count, 0);
    }
    let session = BrowserSession::new(pool.clone(), SessionConfig::default(), None, "");
    session.csrf_token().await?;
    let id = session
        .inner
        .lock()
        .await
        .record
        .as_ref()
        .ok_or("missing record")?
        .id
        .clone();
    let before: OffsetDateTime =
        sqlx::query_scalar("SELECT absolute_expires_at FROM web_sessions WHERE id_hash=$1")
            .bind(hash(&id))
            .fetch_one(&pool)
            .await?;
    let mut request = HttpRequest::get("/")
        .header(header::COOKIE, format!("{COOKIE_NAME}={id}"))
        .body(Body::empty())?;
    assert!(
        run(&layer, &mut request, true)
            .await?
            .inner
            .lock()
            .await
            .record
            .is_some()
    );
    rotate(&session, PrivilegeChange::Login(Uuid::from_u128(42))).await?;
    let rotated = session
        .inner
        .lock()
        .await
        .record
        .as_ref()
        .ok_or("missing record")?
        .id
        .clone();
    let after: OffsetDateTime =
        sqlx::query_scalar("SELECT absolute_expires_at FROM web_sessions WHERE id_hash=$1")
            .bind(hash(&rotated))
            .fetch_one(&pool)
            .await?;
    assert_eq!(before, after);
    SessionCleanup { pool: pool.clone() }.clean().await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE id_hash=$1")
        .bind(hash(&rotated))
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 1);
    assert!(
        session
            .get(SessionKey::<String>::new("absent"))
            .await?
            .is_none()
    );
    assert!(
        SessionConfig {
            idle_seconds: 0,
            absolute_seconds: 1
        }
        .validate()
        .is_err()
    );
    let mut malformed = HttpRequest::get("/")
        .header(header::COOKIE, format!("{COOKIE_NAME}=bad"))
        .body(Body::empty())?;
    assert!(run(&layer, &mut malformed, true).await.is_err());
    db.close().await
}

#[tokio::test]
async fn chrome_reads_existing_session_without_refreshing_it() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let session = BrowserSession::new(
        db.pool.clone(),
        SessionConfig::default(),
        None,
        "chrome test",
    );
    rotate(&session, PrivilegeChange::Login(Uuid::from_u128(42))).await?;
    let csrf = session.csrf_token().await?;
    let id = session
        .inner
        .lock()
        .await
        .record
        .as_ref()
        .ok_or("missing record")?
        .id
        .clone();
    let snapshot = |pool: PgPool| async move {
        sqlx::query_scalar::<_, String>("SELECT row_to_json(s)::text FROM web_sessions s LIMIT 1")
            .fetch_one(&pool)
            .await
    };
    let before = snapshot(db.pool.clone()).await?;
    let mut registry = oteryn_ui::Registry::default();
    registry.login = true;
    registry.account = true;
    registry.registration = true;
    let app = Router::new()
        .route(
            "/en/",
            get(
                |Extension(chrome): Extension<oteryn_ui::Chrome>| async move {
                    oteryn_ui::home(&chrome, &oteryn_ui::HomeData::default())
                },
            ),
        )
        .layer(axum::middleware::from_fn_with_state(
            crate::chrome::Shell {
                registry,
                sessions: SessionLayer::new(db.pool.clone()),
            },
            crate::chrome::middleware,
        ));
    for cookie in [None, Some(format!("{COOKIE_NAME}={id}"))] {
        let mut builder = HttpRequest::get("/en/");
        if let Some(cookie) = &cookie {
            builder = builder.header(header::COOKIE, cookie);
        }
        let response = app.clone().oneshot(builder.body(Body::empty())?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key(header::SET_COOKIE));
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert_eq!(html.contains("action=\"/en/logout\""), cookie.is_some());
        assert_eq!(html.contains(&csrf), cookie.is_some());
    }
    let static_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../static");
    let css = std::fs::read(format!("{static_dir}/css/tokens.css"))?;
    let response = crate::router(
        crate::AppState {
            db: db.pool.clone(),
        },
        static_dir,
    )
    .oneshot(
        HttpRequest::get("/static/css/tokens.css")
            .header(header::COOKIE, format!("{COOKIE_NAME}={id}"))
            .body(Body::empty())?,
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    assert_eq!(
        to_bytes(response.into_body(), 65536).await?.as_ref(),
        css.as_slice()
    );
    assert!(
        snapshot(db.pool.clone()).await? == before,
        "reads changed the session row"
    );
    db.close().await
}

#[tokio::test]
async fn chrome_staff_dashboard_requires_staff_access_and_an_enabled_panel() -> TestResult {
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let account = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,locale,status,email_verified_at) VALUES($1,'staff-menu@example.invalid','fixture','en','active',now())")
        .bind(account).execute(&db.pool).await?;
    let session = BrowserSession::new(
        db.pool.clone(),
        SessionConfig::default(),
        None,
        "chrome test",
    );
    rotate(&session, PrivilegeChange::Login(account)).await?;
    let id = session
        .inner
        .lock()
        .await
        .record
        .as_ref()
        .ok_or("missing record")?
        .id
        .clone();
    let render = |staff_host: Option<String>, host: &'static str, cookie: String| {
        let pool = db.pool.clone();
        async move {
            let dashboard = staff_host.as_ref().map(|host| {
                let pool = pool.clone();
                crate::chrome::StaffDashboard {
                    url: format!("https://{host}/admin"),
                    allows: std::sync::Arc::new(move |account| {
                        let pool = pool.clone();
                        Box::pin(async move {
                            sqlx::query_scalar::<_, bool>(
                                "SELECT EXISTS(SELECT 1 FROM account_roles ar
                                 JOIN role_permissions rp USING(role_id)
                                 WHERE ar.account_id=$1 AND rp.permission='admin.access')",
                            )
                            .bind(account)
                            .fetch_one(&pool)
                            .await
                            .unwrap_or(false)
                        })
                    }),
                }
            });
            let mut registry = oteryn_ui::Registry::default();
            registry.account = true;
            registry.staff_host = staff_host;
            let app = Router::new()
                .route(
                    "/en/",
                    get(
                        |Extension(chrome): Extension<oteryn_ui::Chrome>| async move {
                            oteryn_ui::home(&chrome, &oteryn_ui::HomeData::default())
                        },
                    ),
                )
                .layer(axum::middleware::from_fn_with_state(
                    crate::chrome::Shell {
                        registry,
                        sessions: SessionLayer::new(pool),
                    },
                    crate::chrome::middleware,
                ));
            let app = if let Some(dashboard) = dashboard {
                app.layer(Extension(dashboard))
            } else {
                app
            };
            let request = HttpRequest::get("/en/")
                .header(header::HOST, host)
                .header(header::ACCEPT, "text/html")
                .header(header::COOKIE, format!("{COOKIE_NAME}={cookie}"))
                .body(Body::empty())?;
            let response = app.oneshot(request).await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert!(!response.headers().contains_key(header::SET_COOKIE));
            let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
            Ok::<_, Box<dyn std::error::Error>>(html)
        }
    };
    let panel = Some("staff.test".to_owned());
    assert!(
        !render(panel.clone(), "staff.test", id.clone())
            .await?
            .contains("Staff dashboard")
    );
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='moderator' AND built_in")
        .bind(account).execute(&db.pool).await?;
    let snapshot = || {
        sqlx::query_scalar::<_, String>("SELECT row_to_json(s)::text FROM web_sessions s LIMIT 1")
            .fetch_one(&db.pool)
    };
    let session_before = snapshot().await?;
    let same_host = render(panel.clone(), "staff.test", id.clone()).await?;
    assert!(same_host.contains(r#"href="/admin" data-staff-dashboard>Staff dashboard</a>"#));
    let public_host = render(panel.clone(), "public.test", id.clone()).await?;
    assert!(
        public_host.contains(
            r#"href="https://staff.test/admin" data-staff-dashboard>Staff dashboard</a>"#
        )
    );
    assert!(
        !render(None, "staff.test", id)
            .await?
            .contains("Staff dashboard")
    );
    assert!(
        !render(panel, "staff.test", "malformed".into())
            .await?
            .contains("Staff dashboard")
    );
    assert!(
        snapshot().await? == session_before,
        "rendering the staff menu changed the session"
    );
    db.close().await
}

#[tokio::test]
async fn chrome_passkey_link_tracks_account_eligibility() -> TestResult {
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let account = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,locale,status,email_verified_at) VALUES($1,'passkey-menu@example.invalid','fixture','en','active',now())")
        .bind(account).execute(&db.pool).await?;
    let layer = SessionLayer::new(db.pool.clone());
    let mut registry = oteryn_ui::Registry::default();
    registry.section(
        true,
        "account-passkeys",
        "shell-account-passkeys",
        "account/passkeys",
        oteryn_ui::Group::Account,
        false,
    );
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='moderator' AND built_in")
        .bind(account).execute(&db.pool).await?;
    for (status, verified, mandatory, expected) in [
        ("active", true, false, true),
        ("active", true, true, false),
        ("active", false, false, false),
        ("suspended", true, false, false),
    ] {
        sqlx::query("UPDATE accounts SET status=$2,email_verified_at=CASE WHEN $3 THEN now() END,login_mfa_required=$4 WHERE id=$1")
            .bind(account).bind(status).bind(verified).bind(mandatory).execute(&db.pool).await?;
        // Credential and status changes revoke the previous browser session.
        let session = BrowserSession::new(
            db.pool.clone(),
            SessionConfig::default(),
            None,
            "chrome test",
        );
        rotate(&session, PrivilegeChange::Login(account)).await?;
        let id = session
            .inner
            .lock()
            .await
            .record
            .as_ref()
            .ok_or("missing record")?
            .id
            .clone();
        let mut request = HttpRequest::get("/en/")
            .header(header::COOKIE, format!("{COOKIE_NAME}={id}"))
            .body(Body::empty())?;
        let (presentation, account_id) = chrome_account(&layer, &mut request).await;
        assert_eq!(account_id, Some(account));
        let chrome = registry.chrome("en", "/en/", presentation);
        assert!(chrome.signed_in());
        assert_eq!(
            chrome.link("account-passkeys").is_some(),
            expected,
            "{status}, verified={verified}, mandatory MFA={mandatory}"
        );
    }
    db.close().await
}

#[tokio::test]
async fn nwave_consent_forms_accept_public_origin_and_reject_forgery() -> TestResult {
    let db = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
    let layer = crate::public_sessions(db.clone(), Some("https://portal.test".into()));
    let session = BrowserSession::new(db, SessionConfig::default(), None, "consent regression");
    let token = "a".repeat(64);
    session.inner.lock().await.record = Some(Record {
        session_id: Uuid::now_v7(),
        id: "test-session".into(),
        csrf: token.clone(),
        account_id: Some(Uuid::now_v7()),
    });
    for (origin, csrf, granted, expected) in [
        (
            "https://portal.test",
            token.as_str(),
            "&granted=true",
            Ok(()),
        ),
        ("https://portal.test", token.as_str(), "", Ok(())),
        (
            "https://foreign.test",
            token.as_str(),
            "",
            Err(StatusCode::FORBIDDEN),
        ),
        ("null", token.as_str(), "", Err(StatusCode::FORBIDDEN)),
        (
            "https://portal.test",
            "wrong",
            "&granted=true",
            Err(StatusCode::FORBIDDEN),
        ),
    ] {
        let mut request = HttpRequest::post("/en/account/consents")
            .header(header::ORIGIN, origin)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={csrf}&kind=play_session&version=1{granted}"
            )))?;
        assert_eq!(
            crate::csrf::verify(&layer.csrf, &session, &mut request).await,
            expected,
            "origin={origin}, granted={granted}"
        );
    }
    let unconfigured = crate::public_sessions(session.pool.clone(), None);
    assert!(unconfigured.csrf.trusted_origins.is_empty());
    Ok(())
}

#[tokio::test]
async fn lock_order_rotation_locks_account_before_session() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new()
        .await?
        .ok_or("PostgreSQL is required for lock-order regression")?;
    let account = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,email_verified_at,locale) VALUES($1,$1::text||'@example.invalid','test','active',clock_timestamp(),'en')")
        .bind(account).execute(&db.pool).await?;
    let session = BrowserSession::new(
        db.pool.clone(),
        SessionConfig::default(),
        None,
        "lock order",
    );
    session.csrf_token().await?;
    let session_hash = session.identity_hash().await.ok_or("missing session")?;
    let mut writer = db.pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(account)
        .execute(&mut *writer)
        .await?;
    let rotating =
        tokio::spawn(async move { rotate(&session, PrivilegeChange::Login(account)).await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)) AND wait_event_type='Lock')")
                .bind(blocker).fetch_one(&db.pool).await?;
            if waiting { return Ok::<_, sqlx::Error>(()); }
            tokio::task::yield_now().await;
        }
    }).await.map_err(|_| "rotation did not reach the observable account lock wait within 2 seconds")??;
    sqlx::query("SET LOCAL lock_timeout='250ms'")
        .execute(&mut *writer)
        .await?;
    let session_lock = sqlx::query("SELECT id_hash FROM web_sessions WHERE id_hash=$1 FOR UPDATE")
        .bind(session_hash)
        .execute(&mut *writer)
        .await;
    writer.rollback().await?;
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(4), rotating)
        .await
        .map_err(|_| "rotation did not finish after account blocker released")??;
    db.close().await?;
    assert!(
        session_lock.is_ok(),
        "rotation retained the session before waiting for its account: {session_lock:?}"
    );
    outcome?;
    Ok(())
}

#[tokio::test]
async fn r7_logout_revokes_rotated_row() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let (cookie, _) = credentials(&app(db.pool.clone())).await?;
    let mut request = HttpRequest::get("/")
        .header(header::COOKIE, cookie)
        .body(Body::empty())?;
    let layer = SessionLayer::new(db.pool.clone());
    let concurrent = run(&layer, &mut request, true).await?;
    rotate(&concurrent, PrivilegeChange::Reissue).await?;
    let rotated_token = concurrent
        .inner
        .lock()
        .await
        .record
        .as_ref()
        .ok_or("missing reissued token")?
        .id
        .clone();
    let mut request = HttpRequest::get("/")
        .header(header::COOKIE, format!("{COOKIE_NAME}={rotated_token}"))
        .body(Body::empty())?;
    let logout = run(&layer, &mut request, true).await?;
    rotate(&logout, PrivilegeChange::Logout).await?;
    let live: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(live, 0, "rotated session survived logout");
    db.close().await
}

#[tokio::test]
async fn h175_stale_logout_preserves_concurrent_sign_in() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let (account, generation): (Uuid, i64) = sqlx::query_as(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES('h175-signin@example.invalid','test','active',now(),'en')
         RETURNING id,native_security_generation",
    )
    .fetch_one(&db.pool)
    .await?;
    let (cookie, _) = credentials(&app(db.pool.clone())).await?;
    let mut request = HttpRequest::get("/")
        .header(header::COOKIE, cookie)
        .body(Body::empty())?;
    let layer = SessionLayer::new(db.pool.clone());
    // Both requests resolve the same cookie before the sign-in commits.
    let logout = run(&layer, &mut request, true).await?;
    let signin = run(&layer, &mut request, true).await?;
    let old_hash = logout.identity_hash().await.ok_or("missing old token")?;
    rotate(
        &signin,
        PrivilegeChange::AuthorizedLogin(account, generation),
    )
    .await?;
    let new_hash = signin
        .identity_hash()
        .await
        .ok_or("missing sign-in token")?;
    assert_ne!(old_hash, new_hash);
    rotate(&logout, PrivilegeChange::Logout).await?;
    let surviving: Option<(Uuid, i64)> = sqlx::query_as(
        "SELECT account_id, authorization_generation FROM web_sessions WHERE id_hash=$1",
    )
    .bind(new_hash)
    .fetch_optional(&db.pool)
    .await?;
    db.close().await?;
    assert_eq!(surviving, Some((account, generation)));
    Ok(())
}

#[tokio::test]
async fn r10_admin_logout_uses_route_origin() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let (cookie, token) = credentials(&app(db.pool.clone())).await?;
    let mut sessions = SessionLayer::new(db.pool.clone());
    sessions
        .csrf
        .trusted_origins
        .push("https://admin.test".into());
    let routes = crate::register::configured(
        Router::new()
            .route(
                "/en/logout",
                post(|Extension(session): Extension<BrowserSession>| async move {
                    rotate(&session, PrivilegeChange::Logout)
                        .await
                        .map(|()| StatusCode::NO_CONTENT)
                        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
                }),
            )
            .layer(axum::middleware::from_fn_with_state(sessions, middleware)),
    );
    let response = routes
        .oneshot(
            HttpRequest::post("/en/logout")
                .header(header::COOKIE, cookie)
                .header(header::HOST, "admin.test")
                .header(header::ORIGIN, "https://admin.test")
                .header("x-csrf-token", token)
                .body(Body::empty())?,
        )
        .await?;
    db.close().await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    Ok(())
}

#[tokio::test]
async fn appeal_quota_pool_wait_uses_session_deadline() -> TestResult {
    use crate::ratelimit::{Denial, Keys, NamedPolicy, RateLimiter};

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let mut held = Vec::new();
    for _ in 0..4 {
        held.push(db.pool.acquire().await?);
    }
    let database: OffsetDateTime =
        sqlx::query_scalar("SELECT clock_timestamp() + interval '200 milliseconds'")
            .fetch_one(&mut *held[0])
            .await?;
    let deadline = SessionMutationDeadline {
        database,
        request: BrowserMutationDeadline(
            tokio::time::Instant::now() + std::time::Duration::from_millis(200),
        ),
    };
    let mut keys = Keys::source([127, 0, 0, 1].into());
    keys.account = Some(Uuid::now_v7().to_string());
    let limiter = RateLimiter::new(db.pool.clone());
    let denied = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        limiter.check_appeal(&keys, &deadline),
    )
    .await?;
    assert_eq!(denied, Err(Denial::Unavailable));
    drop(held);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM web_rate_limits WHERE limiter_name=$1")
            .bind(NamedPolicy::SupportEnforcementAppeal.name())
            .fetch_one(&db.pool)
            .await?,
        0
    );
    db.close().await
}

#[tokio::test]
async fn browser_mutation_transaction_bounds_consecutive_lock_waits() -> TestResult {
    use std::time::Duration;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let key: i32 = sqlx::query_scalar("SELECT hashtext(current_schema())")
        .fetch_one(&db.pool)
        .await?;
    let mut first_blocker = db.pool.begin().await?;
    let mut second_blocker = db.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1, 1)")
        .bind(key)
        .execute(&mut *first_blocker)
        .await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1, 2)")
        .bind(key)
        .execute(&mut *second_blocker)
        .await?;

    let request = BrowserMutationDeadline::start();
    let mut tx = request.read(db.pool.begin()).await?;
    let deadline = request.calibrate(&mut tx).await?;
    deadline.configure(&mut tx).await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await?;
    let writer = tokio::spawn(async move {
        sqlx::query("SELECT pg_advisory_xact_lock($1, 1)")
            .bind(key)
            .execute(&mut *tx)
            .await?;
        sqlx::query("SELECT pg_advisory_xact_lock($1, 2)")
            .bind(key)
            .execute(&mut *tx)
            .await?;
        tx.commit().await
    });

    // Release the first wait after it spends more than half of the original budget.
    tokio::time::timeout_at(request.0, async {
        loop {
            let release: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid = $1
                 AND wait_event = 'advisory'
                 AND clock_timestamp() >= $2::timestamptz - interval '1200 milliseconds')",
            )
            .bind(pid)
            .bind(deadline.database)
            .fetch_one(&mut *first_blocker)
            .await?;
            if release {
                break Ok::<_, sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    first_blocker.rollback().await?;
    let error = tokio::time::timeout_at(request.0 + Duration::from_millis(700), writer)
        .await??
        .err()
        .ok_or("writer committed while the second lock was held")?;
    assert_eq!(
        error
            .as_database_error()
            .and_then(|error| error.code())
            .as_deref(),
        Some("25P04"),
    );
    second_blocker.rollback().await?;
    db.close().await
}

#[tokio::test]
async fn r2_mfa_rotation_preserves_cookie_against_concurrent_verification() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let (cookie, _) = credentials(&app(db.pool.clone())).await?;
    let mut request = HttpRequest::get("/")
        .header(header::COOKIE, cookie)
        .body(Body::empty())?;
    let layer = SessionLayer::new(db.pool.clone());
    let verification = run(&layer, &mut request, true).await?;
    let mfa = run(&layer, &mut request, true).await?;
    let another_login = run(&layer, &mut request, true).await?;
    let previous = mfa.identity_hash().await.ok_or("old identity")?;
    mfa.set(SessionKey::new("discard"), &true).await?;
    let mut data = serde_json::Map::new();
    data.insert("mfa_pending".into(), "pending fixture".into());
    rotate_for_mfa(&mfa, data.clone(), None).await?;
    assert_ne!(mfa.identity_hash().await, Some(previous));
    assert!(rotate_for_mfa(&another_login, data, None).await.is_err());
    assert!(
        logout_for_verification(&verification, Uuid::now_v7(), false)
            .await?
            .is_none()
    );
    assert!(verification.inner.lock().await.cookie.is_none());
    assert_eq!(
        mfa.get(SessionKey::<String>::new("mfa_pending"))
            .await?
            .as_deref(),
        Some("pending fixture")
    );
    assert_eq!(mfa.get(SessionKey::<bool>::new("discard")).await?, None);
    db.close().await
}

#[tokio::test]
async fn authenticated_data_changes_and_retirement_wait_for_ingress() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('logout-authority@example.test','unused','active','en',now()) RETURNING id",
    )
    .fetch_one(&db.pool)
    .await?;
    let session = BrowserSession::new(db.pool.clone(), SessionConfig::default(), None, "");
    rotate(&session, PrivilegeChange::Login(account)).await?;
    let hash = session.identity_hash().await.ok_or("missing session")?;
    let grant = || SessionKey::<String>::new(oteryn_identity::mfa::SESSION_GRANT_KEY);
    let value = "fixture grant".to_owned();
    oteryn_db::test_support::contend_authority_writer(
        &db.pool,
        &hash,
        session.set(grant(), &value),
    )
    .await??;
    assert_eq!(
        oteryn_db::test_support::contend_authority_writer(&db.pool, &hash, session.take(grant()))
            .await??,
        Some(value)
    );

    for verification in [None, Some(false), Some(true)] {
        let session = BrowserSession::new(db.pool.clone(), SessionConfig::default(), None, "");
        rotate(&session, PrivilegeChange::Login(account)).await?;
        let hash = session.identity_hash().await.ok_or("missing session")?;
        let retire = async {
            if let Some(replace) = verification {
                let data = logout_for_verification(&session, account, replace).await?;
                assert!(data.is_some());
                Ok(())
            } else {
                session.retire(None).await
            }
        };
        oteryn_db::test_support::contend_authority_writer(&db.pool, &hash, retire).await??;
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT FROM web_sessions WHERE id_hash=$1)")
                .bind(&hash)
                .fetch_one(&db.pool)
                .await?;
        assert!(!exists);
    }
    db.close().await
}

async fn lifetime(pool: &PgPool, hash: &[u8]) -> Result<(f64, f64), sqlx::Error> {
    sqlx::query_as(
        "SELECT extract(epoch FROM idle_expires_at-clock_timestamp())::float8,
                extract(epoch FROM absolute_expires_at-clock_timestamp())::float8
         FROM web_sessions WHERE id_hash=$1",
    )
    .bind(hash)
    .fetch_one(pool)
    .await
}

async fn age(pool: &PgPool, hash: &[u8]) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE web_sessions SET idle_expires_at=clock_timestamp()+interval '30 seconds',
             absolute_expires_at=clock_timestamp()+interval '60 seconds' WHERE id_hash=$1",
    )
    .bind(hash)
    .execute(pool)
    .await?;
    Ok(())
}

#[tokio::test]
async fn sign_in_and_mfa_challenge_start_a_new_session_lifetime() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let config = SessionConfig::default();
    let (idle, absolute) = (
        f64::from(config.idle_seconds.min(config.absolute_seconds)),
        f64::from(config.absolute_seconds),
    );
    let fresh = |(i, a): (f64, f64)| i > idle - 60.0 && i <= idle && a > absolute - 60.0;
    let account: (Uuid, i64) = sqlx::query_as(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES ('lifetime-renewal@example.test','test','active',clock_timestamp(),'en')
         RETURNING id,native_security_generation",
    )
    .fetch_one(&db.pool)
    .await?;

    let session = BrowserSession::new(db.pool.clone(), config, None, "login");
    session.csrf_token().await?;
    age(&db.pool, &session.identity_hash().await.ok_or("guest")?).await?;
    rotate(
        &session,
        PrivilegeChange::AuthorizedLogin(account.0, account.1),
    )
    .await?;
    let signed_in = session.identity_hash().await.ok_or("signed in")?;
    assert!(fresh(lifetime(&db.pool, &signed_in).await?));
    // Sudo does not extend the authenticated lifetime.
    age(&db.pool, &signed_in).await?;
    rotate(&session, PrivilegeChange::Sudo(OffsetDateTime::now_utc())).await?;
    let sudo = session.identity_hash().await.ok_or("sudo")?;
    assert!(lifetime(&db.pool, &sudo).await?.1 <= 60.0);

    let challenge = BrowserSession::new(db.pool.clone(), config, None, "login");
    challenge.csrf_token().await?;
    age(&db.pool, &challenge.identity_hash().await.ok_or("guest")?).await?;
    let mut data = serde_json::Map::new();
    data.insert("mfa_pending".into(), "pending fixture".into());
    rotate_for_mfa(&challenge, data, None).await?;
    let pending = challenge.identity_hash().await.ok_or("challenge")?;
    assert!(fresh(lifetime(&db.pool, &pending).await?));
    age(&db.pool, &pending).await?;
    let mut tx = db.pool.begin().await?;
    let (rotation, _) =
        finish_mfa_in(&challenge, &mut tx, account.0, "pending fixture", "grant").await?;
    tx.commit().await?;
    assert!(fresh(lifetime(&db.pool, &rotation.identity_hash()).await?));
    db.close().await
}

#[tokio::test]
async fn authorized_login_refuses_guest_expired_while_waiting_for_row_lock() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let account: (Uuid, i64) = sqlx::query_as(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES ('rotation-expiry@example.test','test','active',clock_timestamp(),'en')
         RETURNING id,native_security_generation",
    )
    .fetch_one(&db.pool)
    .await?;
    let session = BrowserSession::new(db.pool.clone(), SessionConfig::default(), None, "login");
    let csrf = session.csrf_token().await?;
    let hash = session.identity_hash().await.ok_or("missing guest token")?;
    let deadline: OffsetDateTime = sqlx::query_scalar(
        "UPDATE web_sessions SET absolute_expires_at=clock_timestamp()+interval '1 second'
         WHERE id_hash=$1 RETURNING absolute_expires_at",
    )
    .bind(&hash)
    .fetch_one(&db.pool)
    .await?;
    let mut writer = db.pool.begin().await?;
    let blocker: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM web_sessions WHERE id_hash=$1 FOR UPDATE")
            .bind(&hash)
            .fetch_one(&mut *writer)
            .await?;
    let rotating_session = session.clone();
    let rotating = tokio::spawn(async move {
        rotate(
            &rotating_session,
            PrivilegeChange::AuthorizedLogin(account.0, account.1),
        )
        .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(blocker)
            .fetch_one(&db.pool)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    sqlx::query("SELECT pg_sleep(greatest(0,extract(epoch FROM ($1-clock_timestamp())))+0.02)")
        .bind(deadline)
        .execute(&mut *writer)
        .await?;
    writer.commit().await?;
    let result = rotating.await?;
    let guest: Option<(Option<Uuid>, String, OffsetDateTime)> = sqlx::query_as(
        "SELECT account_id,csrf_token,absolute_expires_at FROM web_sessions WHERE id_hash=$1",
    )
    .bind(hash)
    .fetch_optional(&db.pool)
    .await?;
    db.close().await?;
    assert!(
        matches!(result, Err(sqlx::Error::RowNotFound)),
        "{result:?}"
    );
    assert_eq!(guest, Some((None, csrf, deadline)));
    assert_eq!(session.account_id().await, None);
    Ok(())
}

async fn session_token(session: &BrowserSession) -> Result<String, Box<dyn std::error::Error>> {
    Ok(session
        .inner
        .lock()
        .await
        .record
        .as_ref()
        .ok_or("missing session token")?
        .id
        .clone())
}

async fn form_with(app: &Router, token: &str) -> Result<Response, Box<dyn std::error::Error>> {
    Ok(app
        .clone()
        .oneshot(
            HttpRequest::get("/form")
                .header(header::COOKIE, format!("{COOKIE_NAME}={token}"))
                .body(Body::empty())?,
        )
        .await?)
}

fn issued_token(response: &Response) -> Option<String> {
    let cookie = response.headers().get(header::SET_COOKIE)?.to_str().ok()?;
    cookie
        .split(';')
        .next()?
        .strip_prefix(&format!("{COOKIE_NAME}="))
        .map(str::to_owned)
}

async fn session_account(pool: &PgPool, token: &str) -> Result<Option<Option<Uuid>>, sqlx::Error> {
    sqlx::query_scalar("SELECT account_id FROM web_sessions WHERE id_hash=$1")
        .bind(hash(token))
        .fetch_optional(pool)
        .await
}

/// Signs in, then reissues the cookie. Returns the signed-in token whose
/// successor never reached the browser, and that successor.
async fn lost_reissue(
    pool: &PgPool,
    account: Uuid,
) -> Result<(String, String), Box<dyn std::error::Error>> {
    let session = BrowserSession::new(pool.clone(), SessionConfig::default(), None, "");
    session.csrf_token().await?;
    rotate(&session, PrivilegeChange::Login(account)).await?;
    let previous = session_token(&session).await?;
    rotate(&session, PrivilegeChange::Reissue).await?;
    Ok((previous, session_token(&session).await?))
}

#[tokio::test]
async fn lost_reissued_cookie_recovers_once_within_grace() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let app = app(db.pool.clone());
    let account = Uuid::now_v7();
    let (previous, lost) = lost_reissue(&db.pool, account).await?;

    let recovered = form_with(&app, &previous).await?;
    assert_eq!(recovered.status(), StatusCode::OK);
    let fresh = issued_token(&recovered).ok_or("recovery must issue a cookie")?;
    assert_ne!(fresh, previous);
    assert_ne!(fresh, lost);
    assert_eq!(
        session_account(&db.pool, &fresh).await?,
        Some(Some(account))
    );
    assert_eq!(session_account(&db.pool, &lost).await?, None);

    // The previous token recovers only once and never revokes inside the window.
    let replay = form_with(&app, &previous).await?;
    assert_eq!(replay.status(), StatusCode::CONFLICT);
    assert!(issued_token(&replay).is_none());
    let current = form_with(&app, &fresh).await?;
    assert_eq!(current.status(), StatusCode::OK);
    assert!(issued_token(&current).is_none());
    assert_eq!(
        session_account(&db.pool, &fresh).await?,
        Some(Some(account))
    );
    db.close().await
}

#[tokio::test]
async fn unsafe_request_with_previous_cookie_leaves_recovery_for_a_read() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let app = app(db.pool.clone());
    let account = Uuid::now_v7();
    let (previous, lost) = lost_reissue(&db.pool, account).await?;

    let post = app
        .clone()
        .oneshot(
            HttpRequest::post("/form")
                .header(header::COOKIE, format!("{COOKIE_NAME}={previous}"))
                .header(header::ORIGIN, "https://portal.test")
                .body(Body::from("payload"))?,
        )
        .await?;
    assert_ne!(post.status(), StatusCode::OK);
    assert!(issued_token(&post).is_none());
    assert_eq!(session_account(&db.pool, &lost).await?, Some(Some(account)));

    let recovered = form_with(&app, &previous).await?;
    assert_eq!(recovered.status(), StatusCode::OK);
    let fresh = issued_token(&recovered).ok_or("recovery must issue a cookie")?;
    assert_eq!(
        session_account(&db.pool, &fresh).await?,
        Some(Some(account))
    );
    db.close().await
}

#[tokio::test]
async fn late_unsafe_request_with_previous_cookie_revokes_successor() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let app = app(db.pool.clone());
    let account = Uuid::now_v7();
    let (previous, successor) = lost_reissue(&db.pool, account).await?;
    sqlx::query(
        "UPDATE web_session_cookie_history SET rotated_at=rotated_at-interval '2 minutes'
         WHERE id_hash=$1",
    )
    .bind(hash(&previous))
    .execute(&db.pool)
    .await?;

    app.clone()
        .oneshot(
            HttpRequest::post("/form")
                .header(header::COOKIE, format!("{COOKIE_NAME}={previous}"))
                .header(header::ORIGIN, "https://portal.test")
                .body(Body::from("payload"))?,
        )
        .await?;
    assert_eq!(session_account(&db.pool, &successor).await?, None);
    db.close().await
}

#[tokio::test]
async fn only_a_plain_reissue_lets_the_previous_cookie_recover() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let app = app(db.pool.clone());
    let account = Uuid::now_v7();
    let session = BrowserSession::new(db.pool.clone(), SessionConfig::default(), None, "");
    session.csrf_token().await?;
    rotate(&session, PrivilegeChange::Login(account)).await?;

    let previous = session_token(&session).await?;
    rotate(&session, PrivilegeChange::ReissueBeforeGrant).await?;
    let late = form_with(&app, &previous).await?;
    assert_eq!(late.status(), StatusCode::CONFLICT);
    assert!(issued_token(&late).is_none());

    let previous = session_token(&session).await?;
    let mut tx = db.pool.begin().await?;
    reissue_in_transaction(&mut tx, account, &hash(&previous), None).await?;
    tx.commit().await?;
    let late = form_with(&app, &previous).await?;
    assert_eq!(late.status(), StatusCode::CONFLICT);
    assert!(issued_token(&late).is_none());
    let recoverable: bool =
        sqlx::query_scalar("SELECT recoverable FROM web_session_cookie_history WHERE id_hash=$1")
            .bind(hash(&previous))
            .fetch_one(&db.pool)
            .await?;
    assert!(!recoverable);
    db.close().await
}

/// Applies `change` to the successor after its rotation, then presents the
/// previous cookie inside the grace window.
async fn previous_cookie_after_successor_update(change: &'static str) -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let app = app(db.pool.clone());
    let account = Uuid::now_v7();
    let (previous, successor) = lost_reissue(&db.pool, account).await?;
    let updated = sqlx::query(change)
        .bind(hash(&successor))
        .execute(&db.pool)
        .await?;
    assert_eq!(updated.rows_affected(), 1);

    let late = form_with(&app, &previous).await?;
    assert_eq!(late.status(), StatusCode::CONFLICT, "{change}");
    assert!(issued_token(&late).is_none(), "{change}");
    assert_eq!(
        session_account(&db.pool, &successor).await?,
        Some(Some(account))
    );
    db.close().await
}

#[tokio::test]
async fn successor_session_data_change_ends_recovery() -> TestResult {
    previous_cookie_after_successor_update(
        "UPDATE web_sessions SET data=data||jsonb_build_object('mfa_grant','granted','admin_control_step_up',true),updated_at=clock_timestamp() WHERE id_hash=$1",
    )
    .await
}

#[tokio::test]
async fn successor_sudo_change_ends_recovery() -> TestResult {
    previous_cookie_after_successor_update("UPDATE web_sessions SET sudo_until=clock_timestamp()+interval '5 minutes',updated_at=clock_timestamp() WHERE id_hash=$1")
        .await
}

#[tokio::test]
async fn successor_authorization_change_ends_recovery() -> TestResult {
    previous_cookie_after_successor_update(
        "UPDATE web_sessions SET authorization_generation=coalesce(authorization_generation,0)+1,updated_at=clock_timestamp() WHERE id_hash=$1",
    )
    .await
}

#[tokio::test]
async fn delivered_successor_is_not_recovered_by_previous_cookie() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let app = app(db.pool.clone());
    let account = Uuid::now_v7();
    let (previous, successor) = lost_reissue(&db.pool, account).await?;
    // The browser received the successor and used it.
    assert_eq!(form_with(&app, &successor).await?.status(), StatusCode::OK);

    let late = form_with(&app, &previous).await?;
    assert_eq!(late.status(), StatusCode::CONFLICT);
    assert!(issued_token(&late).is_none());
    assert_eq!(
        session_account(&db.pool, &successor).await?,
        Some(Some(account))
    );
    db.close().await
}

#[tokio::test]
async fn previous_cookie_outside_grace_revokes_successor() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let app = app(db.pool.clone());
    let account = Uuid::now_v7();
    let (previous, successor) = lost_reissue(&db.pool, account).await?;
    sqlx::query(
        "UPDATE web_session_cookie_history SET rotated_at=rotated_at-interval '2 minutes'
         WHERE id_hash=$1",
    )
    .bind(hash(&previous))
    .execute(&db.pool)
    .await?;

    let reused = form_with(&app, &previous).await?;
    assert_ne!(reused.status(), StatusCode::CONFLICT);
    assert_eq!(session_account(&db.pool, &successor).await?, None);
    if let Some(issued) = issued_token(&reused) {
        assert_eq!(session_account(&db.pool, &issued).await?, Some(None));
    }
    assert!(
        form_with(&app, &successor)
            .await?
            .headers()
            .get(header::SET_COOKIE)
            .is_some()
    );
    db.close().await
}

#[tokio::test]
async fn sign_in_and_sudo_rotations_never_transfer_to_previous_cookie() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let app = app(db.pool.clone());
    let account = Uuid::now_v7();

    // An anonymous cookie that was replaced at sign-in cannot gain the account.
    let session = BrowserSession::new(db.pool.clone(), SessionConfig::default(), None, "");
    session.csrf_token().await?;
    let anonymous = session_token(&session).await?;
    rotate(&session, PrivilegeChange::Login(account)).await?;
    let signed_in = session_token(&session).await?;
    let stale = form_with(&app, &anonymous).await?;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    assert!(issued_token(&stale).is_none());
    assert_eq!(
        session_account(&db.pool, &signed_in).await?,
        Some(Some(account))
    );

    // A cookie from before a sudo grant cannot obtain the elevated session.
    rotate(
        &session,
        PrivilegeChange::Sudo(OffsetDateTime::now_utc() + std::time::Duration::from_secs(300)),
    )
    .await?;
    let elevated = session_token(&session).await?;
    let stale = form_with(&app, &signed_in).await?;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    assert!(issued_token(&stale).is_none());
    assert_eq!(
        session_account(&db.pool, &elevated).await?,
        Some(Some(account))
    );

    // Outside the window the replaced anonymous cookie revokes, but never signs in.
    sqlx::query(
        "UPDATE web_session_cookie_history SET rotated_at=rotated_at-interval '2 minutes'
         WHERE id_hash=$1",
    )
    .bind(hash(&anonymous))
    .execute(&db.pool)
    .await?;
    let reused = form_with(&app, &anonymous).await?;
    assert_ne!(reused.status(), StatusCode::CONFLICT);
    if let Some(issued) = issued_token(&reused) {
        assert_eq!(session_account(&db.pool, &issued).await?, Some(None));
    }
    assert_eq!(session_account(&db.pool, &elevated).await?, None);
    db.close().await
}

async fn sign_in_account(pool: &PgPool, email: &str) -> Result<(Uuid, i64), sqlx::Error> {
    sqlx::query_as(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES ($1,'test','active',clock_timestamp(),'en')
         RETURNING id,native_security_generation",
    )
    .bind(email)
    .fetch_one(pool)
    .await
}

async fn guest_session(pool: &PgPool) -> Result<BrowserSession, sqlx::Error> {
    let session = BrowserSession::new(pool.clone(), SessionConfig::default(), None, "login");
    session.csrf_token().await?;
    Ok(session)
}

/// The session a later request gets for this cookie.
async fn resolved(
    pool: &PgPool,
    token: &str,
) -> Result<BrowserSession, Box<dyn std::error::Error>> {
    let mut request = HttpRequest::get("/")
        .header(header::COOKIE, format!("{COOKIE_NAME}={token}"))
        .body(Body::empty())?;
    Ok(run(&SessionLayer::new(pool.clone()), &mut request, true).await?)
}

/// Waits until `blocked` other connections wait, directly or in a queue, for `holder`.
async fn wait_for_queue(pool: &PgPool, holder: i32, blocked: i64) -> TestResult {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "WITH RECURSIVE queue(pid) AS (
                     SELECT $1::int
                     UNION
                     SELECT a.pid FROM pg_stat_activity a
                     JOIN queue ON queue.pid=ANY(pg_blocking_pids(a.pid)))
                 SELECT count(*)-1 FROM queue",
            )
            .bind(holder)
            .fetch_one(pool)
            .await?;
            if waiting >= blocked {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn only_an_anonymous_sign_in_shares_the_ingress_fence() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    for statement in [
        "CREATE TABLE held_fences(modes text[] NOT NULL)",
        "CREATE FUNCTION record_held_fences() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             INSERT INTO held_fences
             SELECT COALESCE(array_agg(mode ORDER BY mode),'{}') FROM pg_locks
             WHERE locktype='advisory' AND granted AND pid=pg_backend_pid();
             RETURN NEW;
         END $$",
        "CREATE TRIGGER a_record_held_fences BEFORE UPDATE OF account_id ON web_sessions
         FOR EACH ROW EXECUTE FUNCTION record_held_fences()",
    ] {
        sqlx::query(statement).execute(&db.pool).await?;
    }
    let (account, generation) = sign_in_account(&db.pool, "shared-fence@example.test").await?;
    let (other, _) = sign_in_account(&db.pool, "replaced-owner@example.test").await?;
    for (case, expected) in [
        ("anonymous", ["ShareLock", "ShareLock"]),
        ("signed in", ["ExclusiveLock", "ShareLock"]),
        ("gained an account", ["ExclusiveLock", "ShareLock"]),
        ("referral", ["ExclusiveLock", "ShareLock"]),
    ] {
        let session = guest_session(&db.pool).await?;
        match case {
            "signed in" => rotate(&session, PrivilegeChange::Login(other)).await?,
            // Only the row changes; this request still remembers a guest.
            "gained an account" => {
                sqlx::query("UPDATE web_sessions SET account_id=$2 WHERE id_hash=$1")
                    .bind(session.identity_hash().await.ok_or("missing session")?)
                    .bind(other)
                    .execute(&db.pool)
                    .await?;
            }
            "referral" => {
                session
                    .set(
                        SessionKey::<String>::new("referral.code"),
                        &Uuid::now_v7().to_string(),
                    )
                    .await?;
            }
            _ => {}
        }
        sqlx::query("TRUNCATE held_fences")
            .execute(&db.pool)
            .await?;
        rotate(
            &session,
            PrivilegeChange::AuthorizedLogin(account, generation),
        )
        .await?;
        let held: Vec<Vec<String>> = sqlx::query_scalar("SELECT modes FROM held_fences")
            .fetch_all(&db.pool)
            .await?;
        assert_eq!(held, [expected], "{case}");
        let current = resolved(&db.pool, &session_token(&session).await?).await?;
        assert_eq!(current.account_id().await, Some(account), "{case}");
    }
    db.close().await
}

#[tokio::test]
async fn one_browser_session_signing_in_twice_at_once_has_one_winner() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let accounts = [
        sign_in_account(&db.pool, "first-tab@example.test").await?,
        sign_in_account(&db.pool, "second-tab@example.test").await?,
    ];
    let guest = guest_session(&db.pool).await?;
    let token = session_token(&guest).await?;
    let tabs = [
        resolved(&db.pool, &token).await?,
        resolved(&db.pool, &token).await?,
    ];
    let mut holder = db.pool.begin().await?;
    let pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM web_sessions WHERE id_hash=$1 FOR UPDATE")
            .bind(hash(&token))
            .fetch_one(&mut *holder)
            .await?;
    let mut requests = Vec::new();
    for (tab, (account, generation)) in tabs.iter().cloned().zip(accounts) {
        requests.push(tokio::spawn(async move {
            rotate(&tab, PrivilegeChange::AuthorizedLogin(account, generation)).await
        }));
    }
    wait_for_queue(&db.pool, pid, 2).await?;
    holder.commit().await?;
    let mut winner = None;
    for (index, request) in requests.into_iter().enumerate() {
        match request.await? {
            Ok(()) => assert!(winner.replace(index).is_none(), "both sign-ins succeeded"),
            Err(error) => assert!(matches!(error, sqlx::Error::RowNotFound), "{error:?}"),
        }
    }
    let winner = winner.ok_or("no sign-in succeeded")?;
    let rows: Vec<(Vec<u8>, Option<Uuid>)> =
        sqlx::query_as("SELECT id_hash,account_id FROM web_sessions")
            .fetch_all(&db.pool)
            .await?;
    let issued = session_token(&tabs[winner]).await?;
    assert_eq!(rows, [(hash(&issued), Some(accounts[winner].0))]);
    assert_eq!(tabs[1 - winner].account_id().await, None);
    db.close().await
}

/// A sanction, a password change and a role change meet a sign-in in both
/// orders. Only the role change leaves the sign-in valid, without the role.
#[tokio::test]
async fn account_changes_and_a_shared_sign_in_agree_in_both_orders() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    for (case, change, survives) in [
        (
            "sanction",
            "UPDATE accounts SET status='suspended' WHERE id=$1",
            false,
        ),
        (
            "password",
            "UPDATE accounts SET password_hash='changed' WHERE id=$1",
            false,
        ),
        (
            "role",
            "DELETE FROM account_roles WHERE account_id=$1",
            true,
        ),
    ] {
        for change_first in [true, false] {
            let label = format!("{case}, change first: {change_first}");
            let email = format!("{case}-{change_first}@example.test");
            let (account, generation) = sign_in_account(&db.pool, &email).await?;
            sqlx::query(
                "INSERT INTO account_roles(account_id,role_id)
                 SELECT $1,id FROM roles WHERE key='support'",
            )
            .bind(account)
            .execute(&db.pool)
            .await?;
            let session = guest_session(&db.pool).await?;
            let guest = session.identity_hash().await.ok_or("missing guest")?;
            let signing_in = session.clone();
            let sign_in = async move {
                rotate(
                    &signing_in,
                    PrivilegeChange::AuthorizedLogin(account, generation),
                )
                .await
            };
            let mut writer = db.pool.begin().await?;
            let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *writer)
                .await?;
            let mutate = async move {
                oteryn_db::admin_delivery::lock_authority_writer(&mut writer).await?;
                sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
                    .bind(account)
                    .execute(&mut *writer)
                    .await?;
                sqlx::query(change)
                    .bind(account)
                    .execute(&mut *writer)
                    .await?;
                Ok::<_, sqlx::Error>(writer)
            };
            if change_first {
                let writer = mutate.await?;
                let sign_in = tokio::spawn(sign_in);
                wait_for_queue(&db.pool, writer_pid, 1).await?;
                writer.commit().await?;
                let result = sign_in.await?;
                if survives {
                    result?;
                } else {
                    // The changed generation refuses the proof under the lock.
                    let error = result.err().ok_or("a stale proof signed in")?;
                    assert_eq!(
                        error.as_database_error().and_then(|e| e.code()).as_deref(),
                        Some("42501"),
                        "{label}"
                    );
                }
            } else {
                let mut holder = db.pool.begin().await?;
                let pid: i32 = sqlx::query_scalar(
                    "SELECT pg_backend_pid() FROM web_sessions WHERE id_hash=$1 FOR UPDATE",
                )
                .bind(&guest)
                .fetch_one(&mut *holder)
                .await?;
                let sign_in = tokio::spawn(sign_in);
                wait_for_queue(&db.pool, pid, 1).await?;
                let mutation = tokio::spawn(async move { mutate.await?.commit().await });
                tokio::time::timeout(std::time::Duration::from_secs(2), async {
                    while !sqlx::query_scalar::<_, bool>(
                        "SELECT cardinality(pg_blocking_pids($1))>0",
                    )
                    .bind(writer_pid)
                    .fetch_one(&db.pool)
                    .await?
                    {
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                    Ok::<_, sqlx::Error>(())
                })
                .await??;
                holder.commit().await?;
                sign_in.await??;
                mutation.await??;
            }
            // In either order, no request accepts a session from before the change.
            let mut headers = HeaderMap::new();
            headers.insert(
                header::COOKIE,
                format!("{COOKIE_NAME}={}", session_token(&session).await?).parse()?,
            );
            let mut connection = db.pool.acquire().await?;
            let accepted = signed_in_session(
                &SessionLayer::new(db.pool.clone()),
                &mut connection,
                &headers,
            )
            .await?;
            drop(connection);
            assert_eq!(accepted.is_some(), survives, "{label}");
            let role: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT FROM account_roles WHERE account_id=$1)")
                    .bind(account)
                    .fetch_one(&db.pool)
                    .await?;
            assert_eq!(role, case != "role", "{label}");
        }
    }
    db.close().await
}

/// The sign-in request of a first visit starts its guest session complete: the
/// same session data as before, without a second write.
#[tokio::test]
async fn first_native_login_starts_its_guest_session_in_one_write() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (id, target) = (Uuid::now_v7(), "/oauth/authorize?state=first");
    let mut stored = Vec::new();
    for one_write in [false, true] {
        // An earlier session of this browser hands its data to the new one.
        let earlier = guest_session(&db.pool).await?;
        let presented = hash(&session_token(&earlier).await?);
        earlier
            .retire(Some(serde_json::json!({"notice": true})))
            .await?;
        let mut session = BrowserSession::new(db.pool.clone(), SessionConfig::default(), None, "");
        session.presented_hash = Some(presented.clone());
        if one_write {
            sqlx::raw_sql(
                "CREATE FUNCTION refuse_second_write() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN RAISE EXCEPTION 'second write'; END $$;
                 CREATE TRIGGER refuse_second_write BEFORE UPDATE ON web_sessions
                 FOR EACH ROW EXECUTE FUNCTION refuse_second_write()",
            )
            .execute(&db.pool)
            .await?;
            session.start_native_login(id, target).await?;
        } else {
            session.csrf_token().await?;
            session.store_native_login(id, target, None).await?;
        }
        let token = session_token(&session).await?;
        let row: (serde_json::Value, serde_json::Value, bool, bool) = sqlx::query_as(
            "SELECT data-'native_login_attempts',
                    data->'native_login_attempts'->0 - 'proof' - 'proof_expires',
                    jsonb_array_length(data->'native_login_attempts')=1,
                    data->'native_login_attempts'->0->>'proof' IS NOT NULL
             FROM web_sessions WHERE id_hash=$1",
        )
        .bind(hash(&token))
        .fetch_one(&db.pool)
        .await?;
        assert!(row.2 && row.3);
        assert_eq!(row.0["notice"], true);
        assert_eq!(row.0["native_oauth_return"], target);
        stored.push((row.0, row.1));
        let carried: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM web_session_cookie_history WHERE id_hash=$1)",
        )
        .bind(presented)
        .fetch_one(&db.pool)
        .await?;
        assert!(!carried, "handed-over data is used once");
        let inner = session.inner.lock().await;
        assert_eq!(inner.cookie, Some(cookie(&token)));
        assert!(inner.native_cookie.is_some());
    }
    assert_eq!(stored[0], stored[1]);
    db.close().await
}

/// One connection whose normal commits are durable, as in production.
async fn durable_pool(db: &Database, referrals: &str) -> Result<PgPool, sqlx::Error> {
    let options = (*db.pool.connect_options()).clone().options([
        ("synchronous_commit", "on"),
        ("oteryn.referrals_enabled", referrals),
    ]);
    db.pool
        .options()
        .clone()
        .max_connections(1)
        .connect_with(options)
        .await
}

/// Sends one request with this session and returns the commit setting of its refresh.
async fn refresh_commit(
    pool: &PgPool,
    method: Method,
    token: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    sqlx::query("DELETE FROM commit_settings")
        .execute(pool)
        .await?;
    let mut layer = SessionLayer::new(pool.clone());
    layer.bounded_refresh = true;
    let app = Router::new()
        .route(
            "/form",
            get(|| async { StatusCode::OK }).post(|| async { StatusCode::OK }),
        )
        .layer(axum::middleware::from_fn_with_state(layer, middleware));
    app.oneshot(
        HttpRequest::builder()
            .method(method)
            .uri("/form")
            .header(header::COOKIE, format!("{COOKIE_NAME}={token}"))
            .body(Body::empty())?,
    )
    .await?;
    let setting = sqlx::query_scalar("SELECT setting FROM commit_settings")
        .fetch_one(pool)
        .await?;
    // The pooled connection is back at its own setting.
    let after: String = sqlx::query_scalar("SHOW synchronous_commit")
        .fetch_one(pool)
        .await?;
    assert_eq!(after, "on");
    Ok(setting)
}

#[tokio::test]
async fn only_a_plain_session_refresh_skips_the_durable_commit() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    // Deferred, so it reads the setting that the commit itself uses.
    sqlx::raw_sql(
        "CREATE TABLE commit_settings(setting text NOT NULL);
         CREATE FUNCTION record_commit_setting() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             INSERT INTO commit_settings VALUES (current_setting('synchronous_commit'));
             RETURN NULL;
         END $$;
         CREATE CONSTRAINT TRIGGER record_commit_setting AFTER UPDATE ON web_sessions
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION record_commit_setting()",
    )
    .execute(&db.pool)
    .await?;
    let pool = durable_pool(&db, "false").await?;
    let guest = session_token(&guest_session(&db.pool).await?).await?;
    assert_eq!(refresh_commit(&pool, Method::GET, &guest).await?, "off");
    // A bounded mutation also stores its commit deadline.
    assert_eq!(refresh_commit(&pool, Method::POST, &guest).await?, "on");

    let (account, _) = sign_in_account(&db.pool, "refresh-commit@example.test").await?;
    let signed_in = guest_session(&db.pool).await?;
    rotate(&signed_in, PrivilegeChange::Login(account)).await?;
    let signed_in = session_token(&signed_in).await?;
    assert_eq!(refresh_commit(&pool, Method::GET, &signed_in).await?, "off");

    // The first use of a reissued cookie ends the recovery of the previous one.
    let (_, successor) = lost_reissue(&db.pool, account).await?;
    assert_eq!(refresh_commit(&pool, Method::GET, &successor).await?, "on");
    sqlx::query(
        "UPDATE web_session_cookie_history SET rotated_at=rotated_at-interval '2 minutes'
         WHERE rotated_at IS NOT NULL",
    )
    .execute(&db.pool)
    .await?;
    assert_eq!(refresh_commit(&pool, Method::GET, &successor).await?, "off");
    pool.close().await;

    // A signed-in refresh is also referral activity.
    let pool = durable_pool(&db, "true").await?;
    assert_eq!(refresh_commit(&pool, Method::GET, &signed_in).await?, "on");
    assert_eq!(refresh_commit(&pool, Method::GET, &guest).await?, "off");
    pool.close().await;
    db.close().await
}
