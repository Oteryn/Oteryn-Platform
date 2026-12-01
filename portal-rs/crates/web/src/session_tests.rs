use super::*;
use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    http::Request as HttpRequest,
    routing::{get, post},
};
use tower::ServiceExt;
type TestResult = Result<(), Box<dyn std::error::Error>>;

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
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await?;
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
    assert!(name.starts_with(GUEST));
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
            .clear_cookies
            .iter()
            .any(|v| v.starts_with(AUTH) && v.contains("Max-Age=0"))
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
async fn database_idle_and_absolute_expiry_and_cleanup() -> TestResult {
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
        oteryn_db::outbox::Cleanup::clean(&SessionCleanup { pool: pool.clone() }).await?;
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
    let (id, order) = {
        let inner = session.inner.lock().await;
        let record = inner.record.as_ref().ok_or("missing record")?;
        (
            record.id.clone(),
            record.cookie_order.ok_or("missing cookie order")?,
        )
    };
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
    for (binding, signed_in) in [
        (None, false),
        (Some(format!("{COOKIE_NAME}={id}")), true),
        (Some(format!("{AUTH}{order}={id}")), true),
        (Some(format!("{AUTH}{}={id}", Uuid::now_v7())), false),
    ] {
        let mut builder = HttpRequest::get("/en/");
        if let Some(cookie) = binding {
            builder = builder.header(header::COOKIE, cookie);
        }
        let response = app.clone().oneshot(builder.body(Body::empty())?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key(header::SET_COOKIE));
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert_eq!(html.contains("action=\"/en/logout\""), signed_in);
        assert_eq!(html.contains(&csrf), signed_in);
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
        cookie_order: None,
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
        logout_for_verification(&verification, Uuid::now_v7())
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
async fn lost_signup_rotation_restarts_without_replacing_a_newer_cookie() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let version = oteryn_identity::consents::DEFAULT_LEGAL_VERSION;
    oteryn_db::test_support::seed_final_signup_editions(&db.pool, version).await?;
    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
        .execute(&db.pool)
        .await?;
    // The cached range for the test password avoids an external breach check.
    sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact) VALUES('AE9F0',ARRAY[]::text[],now()+interval '1 hour',true,pg_current_xact_id())")
        .execute(&db.pool)
        .await?;

    for (lang, source) in [("en", "192.0.2.17:1234"), ("pl", "192.0.2.18:1234")] {
        let router = || {
            Ok::<_, std::net::AddrParseError>(
                crate::router(
                    crate::AppState {
                        db: db.pool.clone(),
                    },
                    concat!(env!("CARGO_MANIFEST_DIR"), "/../../static"),
                )
                .layer(Extension(axum::extract::ConnectInfo(
                    source.parse::<SocketAddr>()?,
                ))),
            )
        };
        let app = router()?.layer(Extension(crate::register::SignupAvailable(true)));
        let path = format!("/{lang}/register");
        let get = |jar: &str| {
            HttpRequest::get(&path)
                .header(header::COOKIE, jar)
                .body(Body::empty())
        };
        let post = |jar: &str, csrf: &str, attempt: &str, proof: (&str, &str)| {
            let (token, nonce) = proof;
            HttpRequest::post(&path)
                .header(header::COOKIE, jar)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={csrf}&email={lang}-{attempt}%40example.test&password=long-test-password99&password_confirmation=long-test-password99&terms={version}&privacy={version}&work_token={token}&work_nonce={nonce}"
                )))
        };
        let page = app.clone().oneshot(get("")?).await?;
        assert_eq!(page.status(), StatusCode::OK);
        let original_cookie = session_cookie_pair(&page)?;
        let original_csrf = registration_csrf(page).await?;
        let first_proof = registration_proof(&app, &path, &original_cookie, &original_csrf).await?;
        let first = app
            .clone()
            .oneshot(post(
                &original_cookie,
                &original_csrf,
                "first",
                (&first_proof.0, &first_proof.1),
            )?)
            .await?;
        assert_eq!(first.status(), StatusCode::SEE_OTHER);
        // The database commits the rotation, but this browser still sends the old pair.
        let newer_cookie = session_cookie_pair(&first)?;
        assert_ne!(newer_cookie, original_cookie);
        let old_hash = hash(
            original_cookie
                .split_once('=')
                .ok_or("missing cookie value")?
                .1,
        );
        let retired: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM web_retired_session_tokens WHERE id_hash=$1)",
        )
        .bind(&old_hash)
        .fetch_one(&db.pool)
        .await?;
        assert!(retired);

        let paused = router()?
            .layer(Extension(crate::register::SignupAvailable(false)))
            .oneshot(get(&original_cookie)?)
            .await?;
        let recovered = app.clone().oneshot(get(&original_cookie)?).await?;
        assert_eq!(recovered.status(), StatusCode::OK);
        assert_eq!(paused.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!paused.headers().contains_key(header::SET_COOKIE));
        assert!(
            !String::from_utf8(to_bytes(paused.into_body(), 128 * 1024).await?.to_vec())?
                .contains("name=\"_csrf\"")
        );

        let recovery_cookie = session_cookie_pair(&recovered)?;
        assert!(!recovery_cookie.starts_with(&format!("{COOKIE_NAME}=")));
        assert!(
            recovered.headers()[header::CACHE_CONTROL]
                .to_str()?
                .split(',')
                .any(|directive| directive.trim() == "no-store")
        );
        let restarted_csrf = registration_csrf(recovered).await?;
        assert_ne!(restarted_csrf, original_csrf);
        let restarted_jar = format!("{original_cookie}; {recovery_cookie}");
        let newer_jar = format!("{original_cookie}; {newer_cookie}; {recovery_cookie}");
        // Of the two live guest bindings, the more recently issued one wins.
        let newer_page = app.clone().oneshot(get(&newer_jar)?).await?;
        assert_eq!(newer_page.status(), StatusCode::OK);
        assert!(!newer_page.headers().contains_key(header::SET_COOKIE));
        assert_eq!(registration_csrf(newer_page).await?, restarted_csrf);
        // The original rotation still works in a jar that received only it.
        let only_original_rotation = app.clone().oneshot(get(&newer_cookie)?).await?;
        assert_ne!(
            registration_csrf(only_original_rotation).await?,
            restarted_csrf
        );

        for (jar, csrf) in [
            (&original_cookie, &original_csrf),
            (&restarted_jar, &original_csrf),
            (&newer_cookie, &restarted_csrf),
        ] {
            let refused = app
                .clone()
                .oneshot(post(jar, csrf, "refused", ("", ""))?)
                .await?;
            assert_eq!(refused.status(), StatusCode::FORBIDDEN);
            assert!(!refused.headers().contains_key(header::SET_COOKIE));
        }

        // Rebuild the application before the retry. The anonymous binding is durable.
        let app = router()?.layer(Extension(crate::register::SignupAvailable(true)));
        let retry_proof = registration_proof(&app, &path, &restarted_jar, &restarted_csrf).await?;
        let retried = app
            .clone()
            .oneshot(post(
                &restarted_jar,
                &restarted_csrf,
                "retry",
                (&retry_proof.0, &retry_proof.1),
            )?)
            .await?;
        assert_eq!(retried.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            retried.headers()[header::LOCATION],
            format!("/{lang}/register/check-inbox")
        );
        let reissued = session_cookie_pair(&retried)?;
        let order = |pair: &str| {
            pair.split_once('=')
                .and_then(|(name, _)| name.strip_prefix(GUEST))
                .and_then(|order| Uuid::parse_str(order).ok())
        };
        assert!(order(&reissued).is_some());
        assert!(order(&reissued) > order(&recovery_cookie));
        let replay = app
            .oneshot(post(
                &restarted_jar,
                &restarted_csrf,
                "replayed",
                (&retry_proof.0, &retry_proof.1),
            )?)
            .await?;
        assert_eq!(replay.status(), StatusCode::FORBIDDEN);
        assert!(!replay.headers().contains_key(header::SET_COOKIE));

        let accounts: Vec<String> =
            sqlx::query_scalar("SELECT email FROM accounts WHERE email LIKE $1 ORDER BY email")
                .bind(format!("{lang}-%@example.test"))
                .fetch_all(&db.pool)
                .await?;
        assert_eq!(
            accounts,
            [
                format!("{lang}-first@example.test"),
                format!("{lang}-retry@example.test")
            ]
        );
    }
    db.close().await
}

fn session_cookie_pair(response: &Response) -> Result<String, Box<dyn std::error::Error>> {
    Ok(response.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("missing cookie pair")?
        .to_owned())
}

async fn registration_csrf(response: Response) -> Result<String, Box<dyn std::error::Error>> {
    let html = String::from_utf8(to_bytes(response.into_body(), 128 * 1024).await?.to_vec())?;
    let (_, value) = html
        .split_once("name=\"_csrf\" value=\"")
        .ok_or("missing form CSRF")?;
    Ok(value
        .split('"')
        .next()
        .ok_or("missing CSRF value")?
        .to_owned())
}

async fn registration_proof(
    app: &Router,
    path: &str,
    jar: &str,
    csrf: &str,
) -> Result<(String, String), Box<dyn std::error::Error>> {
    let response = app
        .clone()
        .oneshot(
            HttpRequest::post(format!("{path}/abuse/challenge"))
                .header(header::COOKIE, jar)
                .header("x-csrf-token", csrf)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let response: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1024).await?)?;
    let token = response["token"]
        .as_str()
        .ok_or("missing registration challenge")?;
    let nonce = (0..5_000_000)
        .map(|nonce| nonce.to_string())
        .find(|nonce| oteryn_identity::abuse::valid_solution(token, nonce))
        .ok_or("could not solve test work challenge")?;
    Ok((token.to_owned(), nonce))
}

#[tokio::test]
async fn restart_cookie_cannot_resolve_an_authenticated_session() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let app = app(db.pool.clone());
    let layer = SessionLayer::new(db.pool.clone());
    let (account, generation): (Uuid, i64) = sqlx::query_as(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES('restart@example.invalid','test','active',now(),'en')
         RETURNING id,native_security_generation",
    )
    .fetch_one(&db.pool)
    .await?;
    let raw = random_token()?;
    sqlx::query("INSERT INTO web_sessions(id_hash,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
                 VALUES ($1,$2,'legacy',now()+interval '1 hour',now()+interval '1 day')")
        .bind(hash(&raw)).bind(random_token()?).execute(&db.pool).await?;
    let primary = format!("{COOKIE_NAME}={raw}");
    let get = |jar: &str| {
        HttpRequest::get("/form")
            .header(header::COOKIE, jar)
            .body(Body::empty())
    };
    let post = |jar: &str, csrf: &str| {
        HttpRequest::post("/form")
            .header(header::COOKIE, jar)
            .header("x-csrf-token", csrf)
            .body(Body::empty())
    };
    let sign_in = PrivilegeChange::AuthorizedLogin(account, generation);
    let signed_in = run(&layer, &mut get(&primary)?, true).await?;
    rotate(&signed_in, sign_in).await?;
    let signed_in_token = {
        let inner = signed_in.inner.lock().await;
        inner
            .record
            .as_ref()
            .ok_or("missing signed-in record")?
            .id
            .clone()
    };
    let signed_in_csrf = signed_in.csrf_token().await?;
    let primary_id = primary.split_once('=').ok_or("missing primary token")?.1;
    let relabelled = format!(
        "{primary}; {RESTART_COOKIE_NAME}={}.{signed_in_token}",
        proof_digest(primary_id)
    );
    let refused = app
        .clone()
        .oneshot(post(&relabelled, &signed_in_csrf)?)
        .await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert!(!refused.headers().contains_key(header::SET_COOKIE));

    let malformed = format!("{primary}; {RESTART_COOKIE_NAME}=invalid");
    let invalid = app.clone().oneshot(get(&malformed)?).await?;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    assert!(!invalid.headers().contains_key(header::SET_COOKIE));

    let restart = app.clone().oneshot(get(&primary)?).await?;
    assert_eq!(restart.status(), StatusCode::OK);
    let guest_cookie = session_cookie_pair(&restart)?;
    let guest_csrf = String::from_utf8(to_bytes(restart.into_body(), 1024).await?.to_vec())?;
    let jar = format!("{primary}; {guest_cookie}");
    let session = run(&layer, &mut get(&jar)?, true).await?;
    assert_eq!(session.account_id().await, None);
    assert_eq!(
        session.existing_csrf_token().await.as_deref(),
        Some(guest_csrf.as_str())
    );

    // Once the cleanup worker removes the original replacement and its
    // tombstones, the independent restart binding still authorizes the form.
    sqlx::query("UPDATE web_sessions SET idle_expires_at=now() WHERE id_hash=$1")
        .bind(hash(&signed_in_token))
        .execute(&db.pool)
        .await?;
    SessionCleanup {
        pool: db.pool.clone(),
    }
    .clean()
    .await?;
    let old_token_retained: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM web_retired_session_tokens WHERE id_hash=$1)",
    )
    .bind(hash(primary_id))
    .fetch_one(&db.pool)
    .await?;
    assert!(!old_token_retained);
    assert_eq!(
        app.clone()
            .oneshot(post(&jar, &guest_csrf)?)
            .await?
            .status(),
        StatusCode::OK
    );

    rotate(&session, sign_in).await?;
    let promoted_cookie = {
        let inner = session.inner.lock().await;
        inner
            .cookie
            .as_deref()
            .and_then(|value| value.split(';').next())
            .ok_or("missing promoted cookie")?
            .to_owned()
    };
    assert!(promoted_cookie.starts_with(AUTH));
    let promoted = run(
        &layer,
        &mut get(&format!("{promoted_cookie}; {guest_cookie}"))?,
        true,
    )
    .await?;
    assert_eq!(promoted.account_id().await, Some(account));
    let replay = app.oneshot(post(&jar, &guest_csrf)?).await?;
    assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    assert!(!replay.headers().contains_key(header::SET_COOKIE));
    db.close().await
}

#[tokio::test]
async fn delayed_restart_form_keeps_the_newer_registration_challenge() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    oteryn_db::test_support::seed_final_signup_editions(
        &db.pool,
        oteryn_identity::consents::DEFAULT_LEGAL_VERSION,
    )
    .await?;
    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
        .execute(&db.pool)
        .await?;
    let app = crate::router(
        crate::AppState {
            db: db.pool.clone(),
        },
        "../../static",
    )
    .layer(Extension(crate::register::SignupAvailable(true)));
    for (language, peer) in [("en", "192.0.2.93:1234"), ("pl", "192.0.2.94:1234")] {
        let primary = format!("{COOKIE_NAME}={}", random_token()?);
        let path = format!("/{language}/register");
        let get = || {
            HttpRequest::get(&path)
                .header(header::COOKIE, &primary)
                .body(Body::empty())
        };
        let delayed = app.clone().oneshot(get()?).await?;
        let newer = app.clone().oneshot(get()?).await?;
        let older_cookie = session_cookie_pair(&delayed)?;
        let newer_cookie = session_cookie_pair(&newer)?;
        let stale_csrf = registration_csrf(delayed).await?;
        let csrf = registration_csrf(newer).await?;
        // Apply responses in reverse order with ordinary cookie replacement by name.
        let mut jar = std::collections::BTreeMap::new();
        for pair in [&primary, &newer_cookie, &older_cookie] {
            let (name, value) = pair.split_once('=').ok_or("cookie pair")?;
            jar.insert(name, value);
        }
        let jar = jar
            .into_iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ");
        let peer = peer.parse::<SocketAddr>()?;
        let challenge = |csrf: &str| {
            HttpRequest::post(format!("{path}/abuse/challenge"))
                .extension(axum::extract::ConnectInfo(peer))
                .header(header::COOKIE, &jar)
                .header("x-csrf-token", csrf)
                .body(Body::empty())
        };
        let valid = app.clone().oneshot(challenge(&csrf)?).await?;
        assert_eq!(valid.status(), StatusCode::OK);
        let refused = app.clone().oneshot(challenge(&stale_csrf)?).await?;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert!(!refused.headers().contains_key(header::SET_COOKIE));
    }
    let issued: i64 = sqlx::query_scalar("SELECT count(*) FROM registration_work")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(issued, 2);
    db.close().await
}

#[tokio::test]
async fn restored_session_snapshot_accepts_post_snapshot_cookie_recovery() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    oteryn_db::test_support::seed_final_signup_editions(
        &db.pool,
        oteryn_identity::consents::DEFAULT_LEGAL_VERSION,
    )
    .await?;
    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
        .execute(&db.pool)
        .await?;
    let old_csrf = random_token()?;
    let old_raw = random_token()?;
    let old_order: Uuid = sqlx::query_scalar(
        "INSERT INTO web_sessions(id_hash,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,cookie_order)
         VALUES($1,$2,'restored',now()+interval '1 hour',now()+interval '1 day',uuidv7(interval '-1 minute'))
         RETURNING cookie_order",
    ).bind(hash(&old_raw)).bind(&old_csrf).fetch_one(&db.pool).await?;
    let newer_order: Uuid = sqlx::query_scalar("SELECT uuidv7()")
        .fetch_one(&db.pool)
        .await?;
    // A restored snapshot has the earlier guest row but no row for the
    // authenticated cookie issued by the database after that snapshot.
    let jar = format!(
        "{GUEST}{old_order}={old_raw}; {AUTH}{newer_order}={}",
        random_token()?
    );
    let app = crate::router(
        crate::AppState {
            db: db.pool.clone(),
        },
        "../../static",
    )
    .layer(Extension(crate::register::SignupAvailable(true)))
    .layer(Extension(axum::extract::ConnectInfo(SocketAddr::from((
        [192, 0, 2, 125],
        1234,
    )))));
    let page = app
        .clone()
        .oneshot(
            HttpRequest::get("/en/register")
                .header(header::COOKIE, &jar)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(page.status(), StatusCode::OK);
    let fresh = session_cookie_pair(&page)?;
    let (name, _) = fresh.split_once('=').ok_or("guest cookie")?;
    let order = Uuid::parse_str(name.strip_prefix(GUEST).ok_or("ordered guest cookie")?)?;
    assert!(order > newer_order);
    let csrf = registration_csrf(page).await?;
    assert_ne!(csrf, old_csrf);
    let jar = format!("{jar}; {fresh}");
    let challenge = |csrf: &str| {
        HttpRequest::post("/en/register/abuse/challenge")
            .header(header::COOKIE, &jar)
            .header("x-csrf-token", csrf)
            .body(Body::empty())
    };
    assert_eq!(
        app.clone().oneshot(challenge(&old_csrf)?).await?.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.oneshot(challenge(&csrf)?).await?.status(),
        StatusCode::OK
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM registration_work")
            .fetch_one(&db.pool)
            .await?,
        1
    );
    db.close().await
}
