use super::*;
use crate::verify::token_hash;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use tower::ServiceExt;
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const CURRENT: &str = "current test password";
const NEW: &str = "replacement test password";
struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}
impl Database {
    async fn new() -> Result<Option<Self>> {
        let Some(db) = Self::unmigrated().await? else {
            return Ok(None);
        };
        oteryn_db::migrate(&db.pool).await?;
        // The fixture replacement password has a cached complete, clean range.
        crate::breach::tests::allow(&db.pool, NEW).await?;
        Ok(Some(db))
    }
    async fn unmigrated() -> Result<Option<Self>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED recovery-key PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = oteryn_db::lazy_pool(&url)?;
        let schema = format!("recovery_key_test_{}", uuid::Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let path = schema.clone();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(4)
            .after_connect(move |conn, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(path)
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        Ok(Some(Self {
            pool,
            admin,
            schema,
        }))
    }
    fn keys(&self) -> RecoveryKeys {
        let mut keys = RecoveryKeys::new(self.pool.clone());
        keys.enabled = Enabled(true);
        keys
    }
    async fn account(&self) -> Result<AccountId> {
        let id = self.pending_account().await?;
        sqlx::query("UPDATE accounts SET status='active',email_verified_at=now() WHERE id=$1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(id)
    }
    async fn pending_account(&self) -> Result<AccountId> {
        let mut conn = self.pool.acquire().await?;
        Ok(crate::accounts::Accounts::create(
            &mut conn,
            "owner@example.test",
            &password::hash(CURRENT)?,
            "en",
        )
        .await?
        .ok_or("missing account")?
        .id)
    }
    async fn key(&self, id: AccountId) -> Result<String> {
        let key = self.keys().generate(id, CURRENT).await?;
        self.keys().confirm(id, CURRENT, &key).await?;
        Ok(key)
    }
    /// Replaces the confirmed `old` key, which is the step-up without TOTP.
    async fn replace_key(&self, id: AccountId, old: &str) -> Result<String> {
        let key = self.keys().generate_with_step_up(id, CURRENT, old).await?;
        self.keys()
            .confirm_with_step_up(id, CURRENT, &key, old)
            .await?;
        Ok(key)
    }
    fn app(&self) -> Router {
        oteryn_web::router(
            oteryn_web::AppState {
                db: self.pool.clone(),
            },
            "static",
        )
        .layer(axum::Extension(FeatureFlags::from([FEATURE.to_owned()])))
        .layer(axum::Extension(axum::extract::ConnectInfo(
            std::net::SocketAddr::from(([127, 0, 0, 1], 4321)),
        )))
    }
    async fn session(&self, id: Option<AccountId>) -> Result<String> {
        let raw = "a".repeat(64);
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) VALUES($1,$2,$3,'test',now()+interval '1 hour',now()+interval '2 hours',(SELECT native_security_generation FROM accounts WHERE id=$2))").bind(token_hash(&raw)).bind(id).bind("b".repeat(64)).execute(&self.pool).await?;
        Ok(format!("__Host-oteryn_session={raw}"))
    }
    async fn wait_for_account_lock(&self) -> Result {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity a JOIN pg_locks l ON l.pid=a.pid WHERE a.datname=current_database() AND a.wait_event_type='Lock' AND l.relation='accounts'::regclass AND a.query LIKE 'SELECT * FROM accounts WHERE id=%FOR UPDATE%')").fetch_one(&self.pool).await?;
                if waiting { break Ok::<(), sqlx::Error>(()); }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await??;
        Ok(())
    }
    async fn close(self) -> Result {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
}

fn run_with_browser_login(test: &str, enabled: bool) -> Result<bool> {
    const CHILD: &str = "PORTAL_RECOVERY_KEY_BROWSER_TEST";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        return Ok(false);
    }
    // The web router links its own identity library and reads the actual login
    // flag. Set it in a child process so parallel tests keep their own settings.
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", test, "--nocapture"])
        .env(CHILD, test)
        .env(
            "OTERYN_ACCOUNT_LOGIN",
            if enabled { "true" } else { "false" },
        )
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{stderr}"
    );
    Ok(true)
}
#[tokio::test]
async fn normalization_and_input() -> Result {
    assert_eq!(normalize(" oteryn-ab cd_12! "), "OTERYNABCD12");
    assert!(matches!(validate_key(""), Err(Error::InvalidInput)));
    assert!(matches!(
        validate_key(&"x".repeat(161)),
        Err(Error::InvalidInput)
    ));
    assert!(matches!(validate_key("---"), Err(Error::Rejected)));
    assert!(
        !Argon2Slot::acquire()
            .await?
            .matches_digest(None, "anything")
            .await?
    );
    Ok(())
}
#[tokio::test]
async fn disabled_by_default() -> Result {
    let keys = RecoveryKeys::new(oteryn_db::lazy_pool(
        "postgres://portal@127.0.0.1:1/unreachable",
    )?);
    assert!(matches!(
        keys.generate(uuid::Uuid::now_v7(), CURRENT).await,
        Err(Error::Disabled)
    ));
    assert!(matches!(
        keys.recover("a@b.test", "key", NEW, NEW).await,
        Err(Error::Disabled)
    ));
    let app = oteryn_web::router(oteryn_web::AppState { db: keys.pool }, "static");
    for locale in ["en", "pl"] {
        for path in [
            "recovery-key",
            "account/recovery-key",
            "account/recovery-key/confirm",
        ] {
            let response = app
                .clone()
                .oneshot(Request::get(format!("/{locale}/{path}")).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
    }
    Ok(())
}
#[tokio::test]
async fn generation_waits_for_argon2_before_opening_transaction() -> Result {
    use std::{future::poll_fn, pin::pin, task::Poll};

    let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
    pool.close().await;
    let mut keys = RecoveryKeys::new(pool);
    keys.enabled = Enabled(true);
    let slots = ARGON2_SLOTS.acquire_many(ARGON2_CONCURRENCY).await?;
    let mut request = pin!(keys.generate(uuid::Uuid::now_v7(), CURRENT));
    // Opening a transaction on a closed pool would immediately return Unavailable.
    assert!(poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx).is_pending())).await);
    drop(slots);
    assert!(matches!(request.await, Err(Error::Unavailable)));
    Ok(())
}
#[tokio::test]
async fn postgres_breached_or_unchecked_password_keeps_the_key() -> Result {
    use crate::breach::tests::{Mock, Reply, range};
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    sqlx::query("DELETE FROM registration_password_ranges")
        .execute(&db.pool)
        .await?;
    let id = db.account().await?;
    let key = db.key(id).await?;
    db.session(Some(id)).await?;
    let hit = Mock::start(Reply::Ok(range(NEW, true))).await?;
    let mut keys = db.keys();
    keys.breach = hit.checker(&db.pool);
    assert!(matches!(
        keys.recover("owner@example.test", &key, NEW, NEW).await,
        Err(Error::Breached)
    ));
    sqlx::query("DELETE FROM registration_password_ranges")
        .execute(&db.pool)
        .await?;
    let down = Mock::start(Reply::Status(500)).await?;
    keys.breach = down.checker(&db.pool);
    assert!(matches!(
        keys.recover("owner@example.test", &key, NEW, NEW).await,
        Err(Error::Unavailable)
    ));
    let (hash, sessions, used): (String, i64, bool) = sqlx::query_as("SELECT a.password_hash,(SELECT count(*) FROM web_sessions WHERE account_id=a.id),(SELECT used_at IS NOT NULL FROM account_recovery_keys WHERE account_id=a.id) FROM accounts a WHERE a.id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert!(password::verify(CURRENT, &hash));
    assert_eq!((sessions, used), (1, false));
    let clean = Mock::start(Reply::Ok(range(NEW, false))).await?;
    keys.breach = clean.checker(&db.pool);
    assert_eq!(
        keys.recover("owner@example.test", &key, NEW, NEW).await?,
        id
    );
    assert_eq!((hit.hits(), down.hits(), clean.hits()), (1, 1, 1));
    db.close().await
}
#[tokio::test]
async fn postgres_success_consumes_key_and_revokes_sessions() -> Result {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.account().await?;
    let key = db.key(id).await?;
    assert_eq!(key.len(), 51);
    db.session(Some(id)).await?;
    sqlx::query("INSERT INTO oauth_token_families(id,account_id,client_id,credential_hash) VALUES(uuidv7(),$1,'test',decode(repeat('00',32),'hex'))").bind(id).execute(&db.pool).await?;
    sqlx::query("INSERT INTO device_sessions(id,account_id,client_id,enrollment_token_id,game_generation,native_generation,absolute_expires_at,idle_expires_at) VALUES(uuidv7(),$1,uuidv7(),'test',1,1,9999999999,9999999999)").bind(id).execute(&db.pool).await?;
    let handle = crate::native_recovery_test_support::handle(&db.pool, id).await?;
    assert_eq!(
        db.keys()
            .recover(" OWNER@EXAMPLE.TEST ", &key.to_lowercase(), NEW, NEW)
            .await?,
        id
    );
    assert!(crate::native_recovery_test_support::revoked(&db.pool, &handle).await?);
    let account = crate::accounts::Accounts {
        pool: db.pool.clone(),
    }
    .find_by_id(id)
    .await?
    .ok_or("account missing")?;
    assert!(password::verify(NEW, &account.password_hash));
    assert!(!password::verify(CURRENT, &account.password_hash));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 0);
    for statement in [
        "SELECT count(*) FROM oauth_token_families WHERE account_id=$1 AND revoked_at IS NULL",
        "SELECT count(*) FROM device_sessions WHERE account_id=$1 AND revoked_at IS NULL",
    ] {
        let live: i64 = sqlx::query_scalar(statement)
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
        assert_eq!(live, 0);
    }
    let generation: i64 =
        sqlx::query_scalar("SELECT native_security_generation FROM accounts WHERE id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
    // Verification (account setup) and recovery each advance it once.
    assert_eq!(generation, 3);
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM account_recovery_key_events WHERE account_id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(count, 3);
    assert!(matches!(
        db.keys()
            .recover("owner@example.test", &key, NEW, NEW)
            .await,
        Err(Error::Rejected)
    ));
    db.close().await
}
#[tokio::test]
async fn postgres_pending_replaced_revoked_and_bad_password_refused() -> Result {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.account().await?;
    let handle = crate::native_recovery_test_support::handle(&db.pool, id).await?;
    assert!(matches!(
        db.keys().generate(id, "wrong").await,
        Err(Error::Rejected)
    ));
    let old = db.keys().generate(id, CURRENT).await?;
    assert!(matches!(
        db.keys()
            .recover("owner@example.test", &old, NEW, NEW)
            .await,
        Err(Error::Rejected)
    ));
    assert!(matches!(
        db.keys().confirm(id, CURRENT, "wrong").await,
        Err(Error::Rejected)
    ));
    db.keys().confirm(id, CURRENT, &old).await?;
    let key = db.replace_key(id, &old).await?;
    assert_ne!(old, key);
    assert!(matches!(
        db.keys()
            .recover("owner@example.test", &old, NEW, NEW)
            .await,
        Err(Error::Rejected)
    ));
    assert!(matches!(
        db.keys()
            .recover("missing@example.test", &key, NEW, NEW)
            .await,
        Err(Error::Rejected)
    ));
    assert!(matches!(
        db.keys().revoke(id, "wrong").await,
        Err(Error::Rejected)
    ));
    db.keys().revoke_with_step_up(id, CURRENT, &key).await?;
    assert!(matches!(
        db.keys()
            .recover("owner@example.test", &key, NEW, NEW)
            .await,
        Err(Error::Rejected)
    ));
    assert!(matches!(
        db.keys().revoke(id, CURRENT).await,
        Err(Error::Rejected)
    ));
    // Refused recoveries change no credential and keep the recovery handles.
    assert!(!crate::native_recovery_test_support::revoked(&db.pool, &handle).await?);
    db.close().await
}
#[tokio::test]
async fn postgres_bad_input_and_suspended_account_refused() -> Result {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.account().await?;
    let key = db.key(id).await?;
    for (email, pass, confirmation) in [
        ("invalid", NEW, NEW),
        ("owner@example.test", "short", "short"),
        ("owner@example.test", NEW, "different"),
    ] {
        assert!(matches!(
            db.keys().recover(email, &key, pass, confirmation).await,
            Err(Error::InvalidInput)
        ));
    }
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        db.keys()
            .recover("owner@example.test", &key, NEW, NEW)
            .await,
        Err(Error::Rejected)
    ));
    assert!(matches!(
        db.keys().generate(id, CURRENT).await,
        Err(Error::Rejected)
    ));
    assert!(matches!(
        db.keys().revoke(id, CURRENT).await,
        Err(Error::Rejected)
    ));
    db.close().await
}
#[tokio::test]
async fn postgres_concurrent_consumption_only_one_succeeds() -> Result {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.account().await?;
    let key = db.key(id).await?;
    let service = db.keys();
    sqlx::query("ALTER TABLE email_outbox ADD CONSTRAINT fixture_notice CHECK(template_kind <> 'password-changed')").execute(&db.pool).await?;
    assert!(
        service
            .recover("owner@example.test", &key, NEW, NEW)
            .await
            .is_err()
    );
    sqlx::query("ALTER TABLE email_outbox DROP CONSTRAINT fixture_notice")
        .execute(&db.pool)
        .await?;
    let (a, b) = tokio::join!(
        service.recover("owner@example.test", &key, NEW, NEW),
        service.recover("owner@example.test", &key, NEW, NEW)
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    let notices: Vec<String> = sqlx::query_scalar("SELECT recipient FROM email_outbox WHERE account_id=$1 AND template_kind='password-changed' AND subject='Password changed'")
        .bind(id).fetch_all(&db.pool).await?;
    assert_eq!(notices, ["owner@example.test"]);
    db.close().await
}
fn failed_reset(conn: &mut PgConnection, id: AccountId) -> ResetFuture<'_> {
    Box::pin(async move {
        reset_base(conn, id).await?;
        Err(Error::Unavailable)
    })
}
#[tokio::test]
async fn postgres_reset_failure_rolls_back_everything() -> Result {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.account().await?;
    let key = db.key(id).await?;
    db.session(Some(id)).await?;
    let mut service = db.keys();
    service.reset = failed_reset;
    assert!(matches!(
        service.recover("owner@example.test", &key, NEW, NEW).await,
        Err(Error::Unavailable)
    ));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 1);
    let generation: i64 =
        sqlx::query_scalar("SELECT native_security_generation FROM accounts WHERE id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
    // Only the verification at account setup advanced it.
    assert_eq!(generation, 2);
    let account = crate::accounts::Accounts {
        pool: db.pool.clone(),
    }
    .find_by_id(id)
    .await?
    .ok_or("missing account")?;
    assert!(password::verify(CURRENT, &account.password_hash));
    assert!(
        db.keys()
            .recover("owner@example.test", &key, NEW, NEW)
            .await
            .is_ok()
    );
    db.close().await
}
#[tokio::test]
async fn postgres_unintegrated_security_schema_denies() -> Result {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.account().await?;
    let key = db.key(id).await?;
    let mut keys = db.keys();
    keys.reset = deny_unintegrated_security;
    assert!(matches!(
        keys.recover("owner@example.test", &key, NEW, NEW).await,
        Err(Error::Unavailable)
    ));
    db.close().await
}
fn post(path: &str, cookie: &str, form: &str) -> Result<Request<Body>> {
    Ok(Request::post(path)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form.to_owned()))?)
}
#[tokio::test]
async fn postgres_browser_csrf_authorization_locales_and_rate_limit() -> Result {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.account().await?;
    let cookie = db.session(Some(id)).await?;
    for (locale, title) in [
        ("en", "Account recovery key"),
        ("pl", "Klucz odzyskiwania konta"),
    ] {
        let response = db
            .app()
            .oneshot(
                Request::get(format!("/{locale}/recovery-key"))
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "no-store, private"
        );
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(html.contains(title));
        assert!(html.contains("for=\"key\""));
        assert!(html.contains("name=\"viewport\""));
        assert!(html.contains("op-shell"));
        assert!(html.contains("data-theme=\"dark\""));
    }
    let response = db
        .app()
        .oneshot(post(
            "/en/account/recovery-key",
            &cookie,
            "current_password=wrong",
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let form = format!("_csrf={}&current_password=wrong", "b".repeat(64));
    oteryn_db::test_support::wait_for_rate_window(
        &db.pool,
        oteryn_web::ratelimit::NamedPolicy::IdentityRecoveryKeyManage.window_seconds(),
        60,
    )
    .await?;
    for _ in 0..5 {
        let response = db
            .app()
            .oneshot(post("/en/account/recovery-key", &cookie, &form)?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
    }
    let response = db
        .app()
        .oneshot(post("/en/account/recovery-key", &cookie, &form)?)
        .await?;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(response.headers().contains_key(header::RETRY_AFTER));
    sqlx::query("UPDATE web_sessions SET account_id=NULL")
        .execute(&db.pool)
        .await?;
    let response = db
        .app()
        .oneshot(post("/en/account/recovery-key", &cookie, &form)?)
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    db.close().await
}
#[tokio::test]
async fn postgres_browser_recovery_success_bad_input_and_no_secret_echo() -> Result {
    if run_with_browser_login(
        "recovery_key::tests::postgres_browser_recovery_success_bad_input_and_no_secret_echo",
        true,
    )? {
        return Ok(());
    }
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.account().await?;
    let key = db.key(id).await?;
    let cookie = db.session(Some(id)).await?;
    let form = serde_urlencoded::to_string([
        ("_csrf", "b".repeat(64)),
        ("email", "owner@example.test".into()),
        ("recovery_key", key),
        ("password", NEW.into()),
        ("password_confirmation", "different".into()),
    ])?;
    let response = db
        .app()
        .oneshot(post("/en/recovery-key", &cookie, &form)?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(!html.contains(NEW));
    assert!(!html.contains("owner@example.test"));
    let form = form.replace("different", "replacement+test+password");
    let session: Vec<u8> =
        sqlx::query_scalar("SELECT id_hash FROM web_sessions WHERE account_id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
    let response = oteryn_db::test_support::contend_authority_writer(
        &db.pool,
        &session,
        db.app().oneshot(post("/en/recovery-key", &cookie, &form)?),
    )
    .await??;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], "/en/login");
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    let flash: String = sqlx::query_scalar(
        "SELECT data->>'identity.recovery_key_flash' FROM web_session_cookie_history WHERE data IS NOT NULL",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(flash, "recovered");
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM web_sessions WHERE account_id=$1)"
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await?
    );
    db.close().await
}

#[tokio::test]
async fn recovery_preserves_other_account_session() -> Result {
    if run_with_browser_login(
        "recovery_key::tests::recovery_preserves_other_account_session",
        true,
    )? {
        return Ok(());
    }
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let id = db.account().await?;
    let key = db.key(id).await?;
    let other: AccountId = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,locale,status,email_verified_at) VALUES('other@example.test','unused','en','active',now()) RETURNING id").fetch_one(&db.pool).await?;
    let cookie = db.session(Some(other)).await?;
    let form = serde_urlencoded::to_string([
        ("_csrf", "b".repeat(64)),
        ("email", "owner@example.test".into()),
        ("recovery_key", key),
        ("password", NEW.into()),
        ("password_confirmation", NEW.into()),
    ])?;
    let response = db
        .app()
        .oneshot(post("/en/recovery-key", &cookie, &form)?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], "/en/login");
    let alive: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT FROM web_sessions WHERE account_id=$1)")
            .bind(other)
            .fetch_one(&db.pool)
            .await?;
    assert!(alive, "recovery must preserve the unrelated session");
    db.close().await
}

#[tokio::test]
async fn postgres_browser_generate_confirm_and_revoke() -> Result {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.account().await?;
    let cookie = db.session(Some(id)).await?;
    let form = serde_urlencoded::to_string([
        ("_csrf", "b".repeat(64)),
        ("current_password", CURRENT.to_owned()),
    ])?;
    let response = db
        .app()
        .oneshot(post("/en/account/recovery-key", &cookie, &form)?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::PRAGMA], "no-cache");
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    let raw = html
        .split("<p class=\"op-code\">")
        .nth(1)
        .and_then(|s| s.split("</p>").next())
        .ok_or("generated key missing")?;
    assert_eq!(raw.len(), 51);
    let stored: String =
        sqlx::query_scalar("SELECT key_hash FROM account_recovery_keys WHERE account_id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
    assert!(stored.starts_with("$argon2id$"));
    assert!(password::verify(&normalize(raw), &stored));
    let confirm = serde_urlencoded::to_string([
        ("_csrf", "b".repeat(64)),
        ("current_password", CURRENT.to_owned()),
        ("recovery_key", raw.to_owned()),
    ])?;
    let response = db
        .app()
        .oneshot(post("/en/account/recovery-key/confirm", &cookie, &confirm)?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(!html.contains(raw));
    let revoke = serde_urlencoded::to_string([
        ("_csrf", "b".repeat(64)),
        ("current_password", CURRENT.to_owned()),
        ("step_up", raw.to_owned()),
    ])?;
    let response = db
        .app()
        .oneshot(post("/en/account/recovery-key/revoke", &cookie, &revoke)?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        response.headers()[header::LOCATION],
        "/en/account/recovery-key"
    );
    assert!(matches!(
        db.keys().recover("owner@example.test", raw, NEW, NEW).await,
        Err(Error::Rejected)
    ));
    let replacement = db.key(id).await?;
    for (password, revoked) in [("wrong", false), (CURRENT, true)] {
        let delete = serde_urlencoded::to_string([
            ("_csrf", "b".repeat(64)),
            ("current_password", password.to_owned()),
            ("step_up", replacement.clone()),
        ])?;
        let response = db
            .app()
            .oneshot(
                Request::delete("/en/account/recovery-key")
                    .header(header::COOKIE, &cookie)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(delete))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()[header::LOCATION],
            "/en/account/recovery-key"
        );
        let stored: bool = sqlx::query_scalar(
            "SELECT revoked_at IS NOT NULL FROM account_recovery_keys WHERE account_id=$1",
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(stored, revoked);
    }
    assert!(matches!(
        db.keys()
            .recover("owner@example.test", &replacement, NEW, NEW)
            .await,
        Err(Error::Rejected)
    ));
    db.close().await
}

async fn browser_candidate(
    db: &Database,
    cookie: &str,
    locale: &str,
    step_up: &str,
) -> Result<String> {
    let form = serde_urlencoded::to_string([
        ("_csrf", "b".repeat(64)),
        ("current_password", CURRENT.to_owned()),
        ("step_up", step_up.to_owned()),
    ])?;
    let response = db
        .app()
        .oneshot(post(
            &format!("/{locale}/account/recovery-key"),
            cookie,
            &form,
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::PRAGMA], "no-cache");
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains(&format!(
        "action=\"/{locale}/account/recovery-key/confirm\""
    )));
    Ok(html
        .split("<p class=\"op-code\">")
        .nth(1)
        .and_then(|s| s.split("</p>").next())
        .ok_or("generated key missing")?
        .to_owned())
}

async fn browser_confirm(
    db: &Database,
    cookie: &str,
    locale: &str,
    key: &str,
    step_up: &str,
) -> Result<StatusCode> {
    let form = serde_urlencoded::to_string([
        ("_csrf", "b".repeat(64)),
        ("current_password", CURRENT.to_owned()),
        ("recovery_key", key.to_owned()),
        ("step_up", step_up.to_owned()),
    ])?;
    Ok(db
        .app()
        .oneshot(post(
            &format!("/{locale}/account/recovery-key/confirm"),
            cookie,
            &form,
        )?)
        .await?
        .status())
}

async fn browser_recovers(db: &Database, cookie: &str, locale: &str, key: &str) -> Result<bool> {
    let form = serde_urlencoded::to_string([
        ("_csrf", "b".repeat(64)),
        ("email", "owner@example.test".into()),
        ("recovery_key", key.into()),
        ("password", NEW.into()),
        ("password_confirmation", NEW.into()),
    ])?;
    let response = db
        .app()
        .oneshot(post(&format!("/{locale}/recovery-key"), cookie, &form)?)
        .await?;
    if response.status() == StatusCode::OK {
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        let completion = match locale {
            "pl" => "Twoje nowe hasło jest aktywne.",
            _ => "Your new password is active.",
        };
        assert!(html.contains(completion));
        return Ok(true);
    }
    assert_eq!(response.status(), StatusCode::FOUND);
    let destination = response.headers()[header::LOCATION].to_str()?;
    if destination == format!("/{locale}/login") {
        return Ok(true);
    }
    assert_eq!(destination, format!("/{locale}/recovery-key"));
    Ok(false)
}

#[tokio::test]
async fn postgres_browser_abandoned_replacement_preserves_saved_key() -> Result {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let id = db.account().await?;
    // A confirmed row in the pre-migration format.
    let saved = "OTERYN-00000000-11111111-22222222-33333333-44444444";
    sqlx::query(
        "INSERT INTO account_recovery_keys(account_id,key_hash,confirmed_at) VALUES($1,$2,now())",
    )
    .bind(id)
    .bind(password::hash(&normalize(saved))?)
    .execute(&db.pool)
    .await?;
    let cookie = db.session(Some(id)).await?;
    let abandoned = browser_candidate(&db, &cookie, "pl", saved).await?;
    assert!(!browser_recovers(&db, &cookie, "pl", &abandoned).await?);
    assert!(
        browser_recovers(&db, &cookie, "pl", saved).await?,
        "starting replacement must leave the saved key usable"
    );
    let (hash, used): (String, bool) = sqlx::query_as(
        "SELECT a.password_hash, k.used_at IS NOT NULL
         FROM accounts a JOIN account_recovery_keys k ON k.account_id=a.id WHERE a.id=$1",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    assert!(password::verify(NEW, &hash));
    assert!(used);
    assert!(matches!(
        db.keys().confirm(id, NEW, &abandoned).await,
        Err(Error::Rejected)
    ));
    db.close().await
}

#[tokio::test]
async fn postgres_browser_replacement_tabs_promote_only_acknowledged_key() -> Result {
    let mut db = Database::new().await?.ok_or("PostgreSQL required")?;
    let id = db.account().await?;
    let saved = db.key(id).await?;
    let cookie = db.session(Some(id)).await?;
    let first = browser_candidate(&db, &cookie, "en", &saved).await?;
    let retry = browser_candidate(&db, &cookie, "pl", &saved).await?;
    assert_ne!(first, retry);

    // Discard the original pool. A newly started router can acknowledge the
    // existing candidate using only PostgreSQL and the browser session.
    let options = db.pool.connect_options();
    db.pool.close().await;
    db.pool = sqlx::postgres::PgPoolOptions::new()
        .connect_with(
            options
                .as_ref()
                .clone()
                .options([("search_path", &db.schema)]),
        )
        .await?;

    sqlx::query(
        "UPDATE web_sessions SET sudo_until=now()+interval '5 minutes' WHERE account_id=$1",
    )
    .bind(id)
    .execute(&db.pool)
    .await?;
    let snapshot = crate::export::download(
        &db.pool,
        &crate::export::ExportConfig { enabled: true },
        cookie
            .strip_prefix("__Host-oteryn_session=")
            .ok_or("missing session token")?,
    )
    .await
    .map_err(|status| status.to_string())?;
    let rows = snapshot["account_recovery_keys"]
        .as_array()
        .ok_or("missing export rows")?;
    assert_eq!(rows.len(), 1);
    assert!(rows[0]["confirmed_at"].is_string());
    assert!(rows[0].get("key_hash").is_none());
    assert!(snapshot.get("account_recovery_key_candidates").is_none());

    assert_eq!(
        browser_confirm(&db, &cookie, "en", "wrong", &saved).await?,
        StatusCode::FOUND
    );
    assert_eq!(
        browser_confirm(&db, &cookie, "en", &first, &saved).await?,
        StatusCode::OK
    );
    assert_eq!(
        browser_confirm(&db, &cookie, "pl", &retry, &first).await?,
        StatusCode::FOUND
    );
    assert!(matches!(
        db.keys().confirm(id, CURRENT, &first).await,
        Err(Error::Rejected)
    ));
    assert!(!browser_recovers(&db, &cookie, "en", &saved).await?);
    assert!(!browser_recovers(&db, &cookie, "pl", &retry).await?);
    assert!(browser_recovers(&db, &cookie, "en", &first).await?);
    let events: Vec<String> = sqlx::query_scalar(
        "SELECT kind FROM account_recovery_key_events WHERE account_id=$1 ORDER BY id",
    )
    .bind(id)
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(
        events,
        [
            "generated",
            "confirmed",
            "generated",
            "generated",
            "confirmed",
            "used"
        ]
    );
    db.close().await
}

#[tokio::test]
async fn postgres_expired_replacement_can_be_retried() -> Result {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let id = db.account().await?;
    let saved = db.key(id).await?;
    let cookie = db.session(Some(id)).await?;
    let expired = browser_candidate(&db, &cookie, "en", &saved).await?;
    sqlx::query("UPDATE account_recovery_key_candidates SET expires_at=clock_timestamp() WHERE account_id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    assert_eq!(
        browser_confirm(&db, &cookie, "en", &expired, &saved).await?,
        StatusCode::FOUND
    );
    let retry = browser_candidate(&db, &cookie, "en", &saved).await?;
    assert_eq!(
        browser_confirm(&db, &cookie, "en", &retry, &saved).await?,
        StatusCode::OK
    );
    db.close().await
}

#[tokio::test]
async fn postgres_mfa_uses_saved_key_during_replacement() -> Result {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let id = db.account().await?;
    sqlx::query("UPDATE accounts SET login_mfa_required=true WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    let key = db.key(id).await?;
    let pending = db.keys().generate_with_step_up(id, CURRENT, &key).await?;
    let mfa = crate::mfa::Mfa::new(db.pool.clone(), [7; 32]);
    let email = "owner@example.test";
    assert!(!mfa.disable_with_recovery_key(email, &pending).await?);
    assert!(mfa.disable_with_recovery_key(email, &key).await?);
    let state: (bool, bool) = sqlx::query_as(
        "SELECT a.login_mfa_required, k.used_at IS NOT NULL
         FROM accounts a JOIN account_recovery_keys k ON k.account_id=a.id WHERE a.id=$1",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(state, (false, true));
    assert!(matches!(
        db.keys().confirm(id, CURRENT, &pending).await,
        Err(Error::Rejected)
    ));
    db.close().await
}

#[tokio::test]
async fn postgres_mfa_disable_refuses_a_key_revoked_before_the_lock() -> Result {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let id = db.account().await?;
    sqlx::query("UPDATE accounts SET login_mfa_required=true WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    let key = db.key(id).await?;
    let mut blocker = db.pool.begin().await?;
    let pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(id)
            .fetch_one(&mut *blocker)
            .await?;
    let mfa = crate::mfa::Mfa::new(db.pool.clone(), [7; 32]);
    let raw = key.clone();
    let request = tokio::spawn(async move {
        mfa.disable_with_recovery_key("owner@example.test", &raw)
            .await
    });
    crate::last_wait_tests::wait_for_blocker(&db.pool, pid).await?;
    sqlx::query("UPDATE account_recovery_keys SET revoked_at=now() WHERE account_id=$1")
        .bind(id)
        .execute(&mut *blocker)
        .await?;
    blocker.commit().await?;
    assert!(!request.await??);
    let required: bool = sqlx::query_scalar("SELECT login_mfa_required FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert!(required);
    db.close().await
}

#[tokio::test]
async fn audit02_varied_email_recovery_exhausts_aggregate_source_budget() -> Result {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let cookie = db.session(None).await?;
    let app = db.app();
    oteryn_db::test_support::wait_for_rate_window(
        &db.pool,
        oteryn_web::ratelimit::NamedPolicy::IdentityRecoveryKeyUse.window_seconds(),
        60,
    )
    .await?;
    for n in 0..7 {
        let form = serde_urlencoded::to_string([
            ("_csrf", "b".repeat(64)),
            ("email", format!("varied-{n}@example.test")),
            ("recovery_key", "unknown-key".into()),
            ("password", NEW.into()),
            ("password_confirmation", NEW.into()),
        ])?;
        let response = app
            .clone()
            .oneshot(post("/en/recovery-key", &cookie, &form)?)
            .await?;
        assert_eq!(
            response.status(),
            if n < 5 {
                StatusCode::FOUND
            } else {
                StatusCode::TOO_MANY_REQUESTS
            }
        );
    }
    db.close().await
}

#[tokio::test(flavor = "current_thread")]
async fn recovery_argon2_keeps_single_worker_heartbeat_alive() -> Result {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let ticks = Arc::new(AtomicUsize::new(0));
    let observed = ticks.clone();
    let heartbeat = tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            observed.fetch_add(1, Ordering::SeqCst);
        }
    });
    let raw = "OTERYN-12345678-12345678-12345678-12345678-12345678";
    let normalized = normalize(raw);
    let digest = Argon2Slot::acquire()
        .await?
        .run(move || password::hash(&normalized))
        .await??;
    let verify = async |digest| {
        Argon2Slot::acquire()
            .await?
            .matches_digest(digest, raw)
            .await
    };
    let before = ticks.load(Ordering::SeqCst);
    assert!(before > 2, "hashing blocked executor heartbeat");
    assert!(verify(Some(digest.clone())).await?);
    assert!(
        ticks.load(Ordering::SeqCst) > before + 2,
        "verification blocked executor heartbeat"
    );
    let (a, b, c) = tokio::join!(
        verify(Some(digest.clone())),
        verify(Some(digest.clone())),
        verify(Some(digest))
    );
    assert!(a? && b? && c?);
    heartbeat.abort();
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn pg_recovery_requests_keep_single_worker_timers_responsive() -> Result {
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };
    let started = std::time::Instant::now();
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let hash = Argon2Slot::acquire()
        .await?
        .run(|| password::hash(CURRENT))
        .await??;
    let mut ids = Vec::new();
    for index in 0..3 {
        let mut conn = db.pool.acquire().await?;
        let account = crate::accounts::Accounts::create(
            &mut conn,
            &format!("heartbeat-{index}@example.test"),
            &hash,
            "en",
        )
        .await?
        .ok_or("account missing")?;
        sqlx::query("UPDATE accounts SET status='active',email_verified_at=now() WHERE id=$1")
            .bind(account.id)
            .execute(&db.pool)
            .await?;
        ids.push(account.id);
    }
    let max_gap = Arc::new(AtomicU64::new(0));
    let observed = max_gap.clone();
    let heartbeat = tokio::spawn(async move {
        let mut last = std::time::Instant::now();
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            observed.fetch_max(last.elapsed().as_millis() as u64, Ordering::SeqCst);
            last = std::time::Instant::now();
        }
    });
    tokio::task::yield_now().await;
    let keys = db.keys();
    let (a, b, c) = tokio::join!(
        keys.generate(ids[0], CURRENT),
        keys.generate(ids[1], CURRENT),
        keys.generate(ids[2], CURRENT)
    );
    let raw = [a?, b?, c?];
    let (a, b, c) = tokio::join!(
        keys.confirm(ids[0], CURRENT, &raw[0]),
        keys.confirm(ids[1], CURRENT, &raw[1]),
        keys.confirm(ids[2], CURRENT, &raw[2])
    );
    a?;
    b?;
    c?;
    let (a, b, c) = tokio::join!(
        keys.recover("heartbeat-0@example.test", &raw[0], NEW, NEW),
        keys.recover("heartbeat-1@example.test", &raw[1], NEW, NEW),
        keys.recover("heartbeat-2@example.test", &raw[2], NEW, NEW)
    );
    assert_eq!([a?, b?, c?], [ids[0], ids[1], ids[2]]);
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    heartbeat.abort();
    assert!(
        max_gap.load(Ordering::SeqCst) < 100,
        "Argon2 stalled single-worker timers: {}ms",
        max_gap.load(Ordering::SeqCst)
    );
    db.close().await?;
    eprintln!(
        "PG pg_recovery_requests_keep_single_worker_timers_responsive duration={:.3}s max_heartbeat_gap={}ms",
        started.elapsed().as_secs_f64(),
        max_gap.load(Ordering::SeqCst)
    );
    Ok(())
}

#[tokio::test]
async fn audit3_revoked_session_cannot_confirm_after_account_lock() -> Result {
    let started = std::time::Instant::now();
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required for this regression")?;
    let id = db.account().await?;
    let key = db.keys().generate(id, CURRENT).await?;
    let cookie = db.session(Some(id)).await?;
    let form = serde_urlencoded::to_string([
        ("_csrf", "b".repeat(64)),
        ("current_password", CURRENT.to_owned()),
        ("recovery_key", key),
    ])?;
    let mut lock = db.pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(id)
        .execute(&mut *lock)
        .await?;
    let app = db.app();
    let request = post("/en/account/recovery-key/confirm", &cookie, &form)?;
    let dispatched = tokio::spawn(async move { app.oneshot(request).await });
    // Observe the dispatched SQL actually waiting on our account lock.
    db.wait_for_account_lock().await?;
    sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
        .bind(id)
        .execute(&mut *lock)
        .await?;
    lock.commit().await?;
    let response = dispatched.await??;
    assert_ne!(response.status(), StatusCode::OK);
    let confirmed: bool = sqlx::query_scalar(
        "SELECT confirmed_at IS NOT NULL FROM account_recovery_keys WHERE account_id=$1",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    assert!(
        !confirmed,
        "revoked browser session confirmed a recovery key"
    );
    db.close().await?;
    eprintln!(
        "PG audit3_revoked_session_cannot_confirm_after_account_lock: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn password_changed_before_account_lock_refuses_key_generation() -> Result {
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let id = db.account().await?;
    let hash = password::hash(NEW)?;
    let mut lock = db.pool.begin().await?;
    sqlx::query("UPDATE accounts SET password_hash=$2 WHERE id=$1")
        .bind(id)
        .bind(hash)
        .execute(&mut *lock)
        .await?;

    let keys = db.keys();
    let request = tokio::spawn(async move { keys.generate(id, CURRENT).await });
    db.wait_for_account_lock().await?;
    lock.commit().await?;
    assert!(matches!(request.await?, Err(Error::Rejected)));
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM account_recovery_keys WHERE account_id=$1)",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    assert!(!exists);
    db.close().await
}

#[tokio::test]
async fn backup_reset_reissues_a_usable_key_once() -> Result {
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let id = db.account().await?;
    let backup = "backup@example.test";
    let token = "a".repeat(64);
    sqlx::query(
        "WITH backup AS (
             INSERT INTO account_backup_emails(account_id,email,verified_at)
             VALUES ($1,$2,clock_timestamp()) RETURNING verified_at
         )
         INSERT INTO account_password_resets(account_id,recovery_email,token_hash,expires_at,backup_verified_at)
         SELECT $1,$2,$3,now()+interval '1 hour',verified_at FROM backup",
    )
    .bind(id)
    .bind(backup)
    .bind(token_hash(&token))
    .execute(&db.pool)
    .await?;
    let browser = b"test browser";
    let reissue =
        crate::reset::issue_key_reissue(&db.pool, Enabled(true), backup, &token, browser).await?;
    db.session(Some(id)).await?;
    let confirm = |current| {
        crate::reset::confirm_key_reissue(
            &db.pool,
            Enabled(true),
            &reissue.grant,
            &reissue.recovery_key,
            current,
            browser,
        )
    };
    let refused_state = || {
        sqlx::query_as::<_, (bool, bool)>(
            "SELECT EXISTS(SELECT FROM account_recovery_keys WHERE account_id=$1),
                    EXISTS(SELECT FROM web_sessions WHERE account_id=$1)",
        )
        .bind(id)
        .fetch_one(&db.pool)
    };
    assert!(matches!(
        confirm("wrong password").await,
        Err(Error::Rejected)
    ));
    assert_eq!(refused_state().await?, (false, true));
    sqlx::query("UPDATE accounts SET login_mfa_required=true WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    // Changing MFA policy revokes existing sessions and advances the generation.
    db.session(Some(id)).await?;
    assert!(matches!(confirm(CURRENT).await, Err(Error::Rejected)));
    assert_eq!(refused_state().await?, (false, true));
    sqlx::query("UPDATE accounts SET login_mfa_required=false WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    db.session(Some(id)).await?;
    let generation: i64 =
        sqlx::query_scalar("SELECT native_security_generation FROM accounts WHERE id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;

    confirm(CURRENT).await?;
    assert!(matches!(confirm(CURRENT).await, Err(Error::Rejected)));
    let state: (i64, bool) = sqlx::query_as(
        "SELECT native_security_generation,
            EXISTS(SELECT FROM web_sessions WHERE account_id=$1)
         FROM accounts WHERE id=$1",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(state, (generation + 1, false));
    assert_eq!(
        db.keys()
            .recover("owner@example.test", &reissue.recovery_key, NEW, NEW)
            .await?,
        id
    );
    db.close().await
}

/// Review 5: a pending account may belong to whoever registered the address,
/// so it cannot hold a recovery key, and a key from before verification
/// cannot recover the verified account.
#[tokio::test]
async fn r5_recovery_key_requires_a_verified_owner() -> Result {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.pending_account().await?;
    assert!(matches!(
        db.keys().generate(id, CURRENT).await,
        Err(Error::Rejected)
    ));
    // Verification (also bumped again by every confirmed email change)
    // unlocks generation without invalidating keys made since.
    sqlx::query("UPDATE accounts SET status='active',email_verified_at=now() WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    let key = db.key(id).await?;
    sqlx::query("UPDATE accounts SET email_verified_at=now()+interval '1 minute' WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    assert!(
        db.keys()
            .recover("owner@example.test", &key, NEW, NEW)
            .await
            .is_ok()
    );
    db.close().await
}

#[tokio::test]
async fn r10_recovery_charges_shared_source_once() -> Result {
    use oteryn_web::ratelimit::NamedPolicy;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let cookie = db.session(None).await?;
    let form = serde_urlencoded::to_string([
        ("_csrf", "b".repeat(64)),
        ("email", "someone@example.test".into()),
        ("recovery_key", "unknown-key".into()),
        ("password", NEW.into()),
        ("password_confirmation", NEW.into()),
    ])?;
    let response = db
        .app()
        .oneshot(post("/en/recovery-key", &cookie, &form)?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let count: i64 =
        sqlx::query_scalar("SELECT sum(count)::bigint FROM web_rate_limits WHERE limiter_name=$1")
            .bind(NamedPolicy::IdentityAnonymousSource.name())
            .fetch_one(&db.pool)
            .await?;
    db.close().await?;
    assert_eq!(count, 1);
    Ok(())
}

#[tokio::test]
async fn postgres_recovery_key_generation_starts_budget_after_crypto_queue() -> Result {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let id = db.account().await?;
    let keys = db.keys();
    let permits = ARGON2_SLOTS.acquire_many(2).await?;
    let generation = keys.generate(id, CURRENT);
    tokio::pin!(generation);
    // Keep Argon2 queued past the database transaction deadline.
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(4), &mut generation)
            .await
            .is_err()
    );
    drop(permits);
    let raw = generation.await?;
    assert!(matches!(
        keys.confirm(id, "wrong password", &raw).await,
        Err(Error::Rejected)
    ));
    keys.confirm(id, CURRENT, &raw).await?;
    db.close().await
}

#[tokio::test]
async fn browser_recovery_completes_with_login_disabled() -> Result {
    if run_with_browser_login(
        "recovery_key::tests::browser_recovery_completes_with_login_disabled",
        false,
    )? {
        return Ok(());
    }
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let id = db.account().await?;
    let key = db.key(id).await?;
    let cookie = db.session(None).await?;
    let form = |proof: &str| {
        serde_urlencoded::to_string([
            ("_csrf", "b".repeat(64)),
            ("email", "owner@example.test".into()),
            ("recovery_key", proof.into()),
            ("password", NEW.into()),
            ("password_confirmation", NEW.into()),
        ])
    };
    let app = db.app();
    let denied = app
        .clone()
        .oneshot(post("/pl/recovery-key", &cookie, &form("wrong key")?)?)
        .await?;
    assert_eq!(denied.status(), StatusCode::FOUND);
    let success = app
        .oneshot(post("/pl/recovery-key", &cookie, &form(&key)?)?)
        .await?;
    assert_eq!(success.status(), StatusCode::OK);
    assert_eq!(success.headers()[header::CACHE_CONTROL], "no-store");
    assert!(!success.headers().contains_key(header::LOCATION));
    let body = String::from_utf8(to_bytes(success.into_body(), 65536).await?.to_vec())?;
    assert!(body.contains("Twoje nowe hasło jest aktywne."));
    assert!(!body.contains(&key));
    db.close().await
}

#[tokio::test]
async fn postgres_recovery_key_generation_rechecks_session_after_key_wait() -> Result {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let account = db.account().await?;
    db.keys().generate(account, CURRENT).await?;
    let original: String =
        sqlx::query_scalar("SELECT key_hash FROM account_recovery_keys WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    for revoke in [true, false] {
        db.session(Some(account)).await?;
        let actor = crate::mutation_actor::MutationActor::browser(account, "b".repeat(64));
        let mut blocker = db.pool.begin().await?;
        let pid: i32 = sqlx::query_scalar(
            "SELECT pg_backend_pid() FROM account_recovery_keys WHERE account_id=$1 FOR UPDATE",
        )
        .bind(account)
        .fetch_one(&mut *blocker)
        .await?;
        let keys = db.keys();
        let task = tokio::spawn(async move { keys.generate(actor, CURRENT).await });
        crate::last_wait_tests::wait_for_blocker(&db.pool, pid).await?;
        if revoke {
            sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
                .bind(account)
                .execute(&db.pool)
                .await?;
        }
        blocker.rollback().await?;
        let outcome = task.await?;
        if revoke {
            assert!(matches!(outcome, Err(Error::Rejected)));
        } else {
            assert!(outcome.is_ok());
        }
        let current: String =
            sqlx::query_scalar("SELECT key_hash FROM account_recovery_keys WHERE account_id=$1")
                .bind(account)
                .fetch_one(&db.pool)
                .await?;
        // A second key waits beside the unconfirmed one until it is confirmed.
        let candidates: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM account_recovery_key_candidates WHERE account_id=$1",
        )
        .bind(account)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(current, original);
        assert_eq!(candidates, i64::from(!revoke));
    }
    db.close().await
}

/// Seeds a live passkey for `id`, as a registration would.
async fn seed_passkey(db: &Database, id: AccountId) -> Result {
    sqlx::query(
        "INSERT INTO account_passkeys(account_id,credential_id,credential) VALUES ($1,uuid_send($1),'{}')",
    )
    .bind(id)
    .execute(&db.pool)
    .await?;
    Ok(())
}

/// Completes an e-mailed password reset for the fixture owner.
async fn mailbox_reset(db: &Database, id: AccountId, password: &str) -> Result {
    let token = "e".repeat(64);
    sqlx::query(
        "INSERT INTO account_password_resets(account_id,token_hash,expires_at) VALUES($1,$2,now()+interval '1 hour')",
    )
    .bind(id)
    .bind(token_hash(&token))
    .execute(&db.pool)
    .await?;
    crate::breach::tests::allow(&db.pool, password).await?;
    assert_eq!(
        crate::reset::complete(
            &db.pool,
            crate::reset::Input {
                email: "owner@example.test".into(),
                token,
                password: password.into(),
                password_confirmation: password.into(),
            },
        )
        .await?,
        crate::reset::Completion::Completed
    );
    Ok(())
}

/// Moves a second factor's confirmation into the past.
async fn confirmed_ago(db: &Database, id: AccountId, table: &str, age: &str) -> Result {
    let statement = match table {
        "account_recovery_keys" => {
            "UPDATE account_recovery_keys SET confirmed_at=now()-$2::interval WHERE account_id=$1"
        }
        "account_mfa_totp" => {
            "UPDATE account_mfa_totp SET confirmed_at=now()-$2::interval WHERE account_id=$1"
        }
        _ => return Err("unknown factor table".into()),
    };
    let updated = sqlx::query(statement)
        .bind(id)
        .bind(age)
        .execute(&db.pool)
        .await?;
    assert_eq!(updated.rows_affected(), 1);
    Ok(())
}

/// A confirmed authenticator with backup codes, confirmed `age` ago.
async fn seed_totp(db: &Database, id: AccountId, age: &str) -> Result {
    sqlx::query(
        "INSERT INTO account_mfa_totp(account_id,secret,confirmed,confirmed_at)
         VALUES($1,decode('01','hex'),true,now()-$2::interval)",
    )
    .bind(id)
    .bind(age)
    .execute(&db.pool)
    .await?;
    sqlx::query("INSERT INTO account_recovery_codes(account_id,code_hash) VALUES($1,$2)")
        .bind(id)
        .bind([3u8; 32].as_slice())
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE accounts SET login_mfa_required=true WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    Ok(())
}

/// (usable confirmed key, confirmed authenticator, backup codes, MFA required at login)
async fn second_factors(db: &Database, id: AccountId) -> Result<(bool, bool, i64, bool)> {
    Ok(sqlx::query_as(
        "SELECT EXISTS(SELECT FROM account_recovery_keys WHERE account_id=$1
                       AND confirmed_at IS NOT NULL AND used_at IS NULL AND revoked_at IS NULL),
                EXISTS(SELECT FROM account_mfa_totp WHERE account_id=$1 AND confirmed),
                (SELECT count(*) FROM account_recovery_codes WHERE account_id=$1),
                login_mfa_required
         FROM accounts WHERE id=$1",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?)
}

#[tokio::test]
async fn email_reset_revokes_recent_key_without_older_factor() -> Result {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.account().await?;
    let key = db.key(id).await?;
    confirmed_ago(&db, id, "account_recovery_keys", "1 day").await?;
    mailbox_reset(&db, id, "mailbox reset password").await?;
    assert_eq!(second_factors(&db, id).await?, (false, false, 0, false));
    assert!(matches!(
        db.keys()
            .recover("owner@example.test", &key, NEW, NEW)
            .await,
        Err(Error::Rejected)
    ));
    db.close().await
}

#[tokio::test]
async fn email_reset_revokes_recent_totp_without_older_factor() -> Result {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.account().await?;
    seed_totp(&db, id, "1 day").await?;
    mailbox_reset(&db, id, "mailbox reset password").await?;
    assert_eq!(second_factors(&db, id).await?, (false, false, 0, false));
    db.close().await
}

#[tokio::test]
async fn email_reset_keeps_recent_key_beside_older_totp() -> Result {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.account().await?;
    let key = db.key(id).await?;
    confirmed_ago(&db, id, "account_recovery_keys", "1 day").await?;
    seed_totp(&db, id, "9 days").await?;
    mailbox_reset(&db, id, "mailbox reset password").await?;
    assert_eq!(second_factors(&db, id).await?, (true, true, 1, true));
    assert_eq!(
        db.keys()
            .recover("owner@example.test", &key, NEW, NEW)
            .await?,
        id
    );
    db.close().await
}

#[tokio::test]
async fn email_reset_keeps_factors_only_past_eight_days() -> Result {
    for (age, kept) in [("8 days - 1 minute", false), ("8 days + 1 minute", true)] {
        let Some(db) = Database::new().await? else {
            return Ok(());
        };
        let id = db.account().await?;
        db.key(id).await?;
        confirmed_ago(&db, id, "account_recovery_keys", age).await?;
        seed_totp(&db, id, age).await?;
        mailbox_reset(&db, id, "mailbox reset password").await?;
        let expected = if kept {
            (true, true, 1, true)
        } else {
            (false, false, 0, false)
        };
        assert_eq!(second_factors(&db, id).await?, expected, "{age}");
        db.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn confirming_key_or_totp_queues_a_security_notice() -> Result {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.account().await?;
    let notices = |kind: &'static str| {
        sqlx::query_as::<_, (String, String)>(
            "SELECT subject,text_body FROM email_outbox
             WHERE account_id=$1 AND category='security' AND template_kind=$2",
        )
        .bind(id)
        .bind(kind)
        .fetch_all(&db.pool)
    };
    let key = db.key(id).await?;
    let sent = notices("recovery-key-confirmed").await?;
    assert_eq!(sent.len(), 1);
    assert!(!sent[0].1.contains(&key) && !sent[0].0.contains(&key));

    let mfa = crate::mfa::Mfa::new(db.pool.clone(), [7; 32]);
    let enrollment = mfa.enroll(id, CURRENT).await?.ok_or("enroll refused")?;
    mfa.confirm_with_step_up(id, CURRENT, &totp_code(&enrollment.secret, 0)?, &key)
        .await?
        .ok_or("confirm refused")?;
    let sent = notices("totp-confirmed").await?;
    assert_eq!(sent.len(), 1);
    assert!(!sent[0].1.contains(&enrollment.secret));
    let confirmed: bool = sqlx::query_scalar(
        "SELECT confirmed_at IS NOT NULL FROM account_mfa_totp WHERE account_id=$1",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    assert!(confirmed);
    db.close().await
}

#[tokio::test]
async fn totp_confirmation_time_backfill_uses_the_latest_enrolment() -> Result<()> {
    let Some(db) = Database::unmigrated().await? else {
        return Ok(());
    };
    let before = sqlx::migrate::Migrator {
        migrations: std::borrow::Cow::Owned(
            oteryn_db::MIGRATOR
                .iter()
                .filter(|migration| migration.version < 20261219100000)
                .cloned()
                .collect(),
        ),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    before.run(&db.pool).await?;
    let mut accounts = Vec::new();
    for email in ["a@example.test", "b@example.test", "c@example.test"] {
        let mut conn = db.pool.acquire().await?;
        let account = crate::accounts::Accounts::create(&mut conn, email, "unused", "en")
            .await?
            .ok_or("missing account")?;
        accounts.push(account.id);
    }
    for (id, confirmed) in [
        (accounts[0], true),
        (accounts[1], true),
        (accounts[2], false),
    ] {
        sqlx::query(
            "INSERT INTO account_mfa_totp(account_id,secret,confirmed,created_at,updated_at)
             VALUES($1,decode(repeat('01',40),'hex'),$2,now()-interval '20 days',now())",
        )
        .bind(id)
        .bind(confirmed)
        .execute(&db.pool)
        .await?;
    }
    // The second authenticator was replaced in place after it was created.
    for (action, age) in [("mfa.enrolled", "20 days"), ("mfa.replaced", "2 days")] {
        sqlx::query(
            "INSERT INTO audit_log(actor,action,target,before,after,request_id,created_at)
             VALUES($1,$2,'mfa','{}','{}',uuidv7(),now()-$3::interval)",
        )
        .bind(accounts[1])
        .bind(action)
        .bind(age)
        .execute(&db.pool)
        .await?;
    }

    oteryn_db::migrate(&db.pool).await?;
    let mut ages = Vec::new();
    for id in &accounts {
        ages.push(
            sqlx::query_scalar::<_, Option<f64>>(
                "SELECT round(extract(epoch FROM now()-confirmed_at)/86400)::float8
                 FROM account_mfa_totp WHERE account_id=$1",
            )
            .bind(id)
            .fetch_one(&db.pool)
            .await?,
        );
    }
    assert_eq!(ages, [Some(20.0), Some(2.0), None]);
    db.close().await
}

async fn passkeys(db: &Database, id: AccountId) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM account_passkeys WHERE account_id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?,
    )
}

#[tokio::test]
async fn email_reset_keeps_confirmed_recovery_key_for_recover() -> Result {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.account().await?;
    let key = db.key(id).await?;
    confirmed_ago(&db, id, "account_recovery_keys", "9 days").await?;
    seed_passkey(&db, id).await?;
    mailbox_reset(&db, id, "mailbox reset password").await?;
    // The reset still removes passkeys but keeps the confirmed key usable.
    assert_eq!(passkeys(&db, id).await?, 0);
    assert_eq!(
        db.keys()
            .recover("owner@example.test", &key, NEW, NEW)
            .await?,
        id
    );
    let stored: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert!(password::verify(NEW, &stored));
    db.close().await
}

#[tokio::test]
async fn recovery_key_recovers_account_after_mailbox_reset_and_pending_email_change() -> Result {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.account().await?;
    let key = db.key(id).await?;
    confirmed_ago(&db, id, "account_recovery_keys", "9 days").await?;
    // Whoever controls the mailbox sets a password and a primary address change
    // waits out its delay.
    mailbox_reset(&db, id, "attacker chosen password").await?;
    sqlx::query("INSERT INTO account_email_changes(account_id,kind,old_email,new_email,confirmation_hash,revert_hash,immediate,confirmed_at,apply_after,expires_at,revert_until) SELECT id,'primary',email,'attacker@example.test',$2,$3,false,now(),now()+interval '7 days',now()+interval '8 days',now()+interval '30 days' FROM accounts WHERE id=$1").bind(id).bind(vec![1u8;32]).bind(vec![2u8;32]).execute(&db.pool).await?;
    let attacker = "c".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) VALUES($1,$2,$3,'test',now()+interval '1 hour',now()+interval '2 hours',(SELECT native_security_generation FROM accounts WHERE id=$2))").bind(token_hash(&attacker)).bind(id).bind("b".repeat(64)).execute(&db.pool).await?;
    assert_eq!(
        db.keys()
            .recover("owner@example.test", &key, NEW, NEW)
            .await?,
        id
    );
    let (email, cancelled, sessions, stored): (String, bool, i64, String) = sqlx::query_as(
        "SELECT email,(SELECT cancelled_at IS NOT NULL FROM account_email_changes WHERE account_id=$1),
                (SELECT count(*) FROM web_sessions WHERE account_id=$1),password_hash
         FROM accounts WHERE id=$1",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(email, "owner@example.test");
    assert!(cancelled, "recovery cancels the pending address change");
    assert_eq!(sessions, 0);
    assert!(password::verify(NEW, &stored));
    db.close().await
}

fn totp_code(secret: &str, offset: u64) -> Result<String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    Ok(totp_rs::Builder::new()
        .with_secret(totp_rs::Secret::try_from_base32(secret)?)
        .build()?
        .generate(now + offset)
        .to_string())
}

#[tokio::test]
async fn recovery_key_replace_confirm_and_revoke_refuse_password_only() -> Result {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.account().await?;
    let key = db.key(id).await?;
    let keys = db.keys();
    assert!(matches!(
        keys.generate(id, CURRENT).await,
        Err(Error::Rejected)
    ));
    assert!(matches!(
        keys.generate_with_step_up(id, CURRENT, "OTERYN-0000-0000")
            .await,
        Err(Error::Rejected)
    ));
    let replacement = keys.generate_with_step_up(id, CURRENT, &key).await?;
    assert!(matches!(
        keys.confirm(id, CURRENT, &replacement).await,
        Err(Error::Rejected)
    ));
    keys.confirm_with_step_up(id, CURRENT, &replacement, &key)
        .await?;
    assert!(matches!(
        keys.revoke(id, CURRENT).await,
        Err(Error::Rejected)
    ));
    // The replaced key is no longer a valid step-up.
    assert!(matches!(
        keys.revoke_with_step_up(id, CURRENT, &key).await,
        Err(Error::Rejected)
    ));
    keys.revoke_with_step_up(id, CURRENT, &replacement).await?;
    // With no confirmed key left the first key needs only the password.
    db.key(id).await?;
    db.close().await
}

#[tokio::test]
async fn recovery_key_changes_accept_totp_or_backup_code_step_up() -> Result {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.account().await?;
    let key = db.key(id).await?;
    let mfa = crate::mfa::Mfa::new(db.pool.clone(), [7; 32]);
    let enrollment = mfa.enroll(id, CURRENT).await?.ok_or("enroll refused")?;
    let backup = mfa
        .confirm_with_step_up(id, CURRENT, &totp_code(&enrollment.secret, 0)?, &key)
        .await?
        .ok_or("confirm refused")?;
    let mut keys = db.keys();
    keys.mfa = Some(mfa);
    assert!(matches!(
        keys.generate(id, CURRENT).await,
        Err(Error::Rejected)
    ));
    // The confirmed key stays a valid step-up after an authenticator is enrolled.
    keys.generate_with_step_up(id, CURRENT, &key).await?;
    let replacement = keys
        .generate_with_step_up(id, CURRENT, &totp_code(&enrollment.secret, 30)?)
        .await?;
    assert!(matches!(
        keys.confirm(id, CURRENT, &replacement).await,
        Err(Error::Rejected)
    ));
    keys.confirm_with_step_up(id, CURRENT, &replacement, &backup[0])
        .await?;
    assert!(matches!(
        keys.revoke(id, CURRENT).await,
        Err(Error::Rejected)
    ));
    // A used backup code does not count twice.
    assert!(matches!(
        keys.revoke_with_step_up(id, CURRENT, &backup[0]).await,
        Err(Error::Rejected)
    ));
    keys.revoke_with_step_up(id, CURRENT, &backup[1]).await?;
    assert!(matches!(
        keys.recover("owner@example.test", &replacement, NEW, NEW)
            .await,
        Err(Error::Rejected)
    ));
    db.close().await
}

#[tokio::test]
async fn totp_enrolment_needs_the_confirmed_recovery_key() -> Result {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.account().await?;
    let key = db.key(id).await?;
    let mfa = crate::mfa::Mfa::new(db.pool.clone(), [7; 32]);
    let enrollment = mfa.enroll(id, CURRENT).await?.ok_or("enroll refused")?;
    let code = totp_code(&enrollment.secret, 0)?;
    // A password alone, or a wrong key, does not enrol an authenticator that
    // would then count as a step-up for the recovery key.
    assert!(mfa.confirm(id, CURRENT, &code).await?.is_none());
    assert!(
        mfa.confirm_with_step_up(id, CURRENT, &code, "OTERYN-0000-0000")
            .await?
            .is_none()
    );
    assert!(!mfa.enrolled(id).await?);
    let backup = mfa
        .confirm_with_step_up(id, CURRENT, &code, &key)
        .await?
        .ok_or("confirm refused")?;
    assert_eq!(backup.len(), 8);
    assert!(mfa.enrolled(id).await?);
    db.close().await
}

#[tokio::test]
async fn totp_enrolment_without_a_confirmed_key_needs_only_the_password() -> Result {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.account().await?;
    let mfa = crate::mfa::Mfa::new(db.pool.clone(), [7; 32]);
    let enrollment = mfa.enroll(id, CURRENT).await?.ok_or("enroll refused")?;
    mfa.confirm(id, CURRENT, &totp_code(&enrollment.secret, 0)?)
        .await?
        .ok_or("confirm refused")?;
    db.close().await
}

#[tokio::test]
async fn backup_reset_reissue_never_replaces_a_confirmed_key() -> Result {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.account().await?;
    let key = db.key(id).await?;
    let stored = || {
        sqlx::query_scalar::<_, String>(
            "SELECT key_hash FROM account_recovery_keys WHERE account_id=$1",
        )
        .bind(id)
        .fetch_one(&db.pool)
    };
    let before = stored().await?;
    let backup = "backup@example.test";
    let token = "a".repeat(64);
    sqlx::query(
        "WITH backup AS (
             INSERT INTO account_backup_emails(account_id,email,verified_at)
             VALUES ($1,$2,clock_timestamp()) RETURNING verified_at
         )
         INSERT INTO account_password_resets(account_id,recovery_email,token_hash,expires_at,backup_verified_at)
         SELECT $1,$2,$3,now()+interval '1 hour',verified_at FROM backup",
    )
    .bind(id)
    .bind(backup)
    .bind(token_hash(&token))
    .execute(&db.pool)
    .await?;
    // The backup mailbox is not offered a replacement for a confirmed key,
    // and the refusal leaves the reset link unused.
    assert!(matches!(
        crate::reset::issue_key_reissue(&db.pool, Enabled(true), backup, &token, b"test browser")
            .await,
        Err(Error::Rejected)
    ));
    let unused: bool = sqlx::query_scalar(
        "SELECT used_at IS NULL AND key_reissue_grant_hash IS NULL
         FROM account_password_resets WHERE account_id=$1",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    assert!(unused);
    assert_eq!(stored().await?, before);
    assert_eq!(
        db.keys()
            .recover("owner@example.test", &key, NEW, NEW)
            .await?,
        id
    );
    db.close().await
}

#[tokio::test]
async fn backup_reset_reissue_confirm_refuses_a_key_confirmed_after_issue() -> Result {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.account().await?;
    let backup = "backup@example.test";
    let token = "a".repeat(64);
    sqlx::query(
        "WITH backup AS (
             INSERT INTO account_backup_emails(account_id,email,verified_at)
             VALUES ($1,$2,clock_timestamp()) RETURNING verified_at
         )
         INSERT INTO account_password_resets(account_id,recovery_email,token_hash,expires_at,backup_verified_at)
         SELECT $1,$2,$3,now()+interval '1 hour',verified_at FROM backup",
    )
    .bind(id)
    .bind(backup)
    .bind(token_hash(&token))
    .execute(&db.pool)
    .await?;
    let browser = b"test browser";
    let reissue =
        crate::reset::issue_key_reissue(&db.pool, Enabled(true), backup, &token, browser).await?;
    // A key confirmed after the grant was issued, without clearing the grant.
    let confirmed = password::hash(&normalize("OTERYN-KEPT-0000-0000-0000"))?;
    sqlx::query(
        "INSERT INTO account_recovery_keys(account_id,key_hash,confirmed_at,created_at)
         VALUES ($1,$2,now(),now())
         ON CONFLICT (account_id) DO UPDATE SET key_hash=$2,confirmed_at=now(),
           used_at=NULL,revoked_at=NULL",
    )
    .bind(id)
    .bind(&confirmed)
    .execute(&db.pool)
    .await?;
    assert!(matches!(
        crate::reset::confirm_key_reissue(
            &db.pool,
            Enabled(true),
            &reissue.grant,
            &reissue.recovery_key,
            CURRENT,
            browser,
        )
        .await,
        Err(Error::Rejected)
    ));
    let stored: String =
        sqlx::query_scalar("SELECT key_hash FROM account_recovery_keys WHERE account_id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(stored, confirmed);
    db.close().await
}

/// The waiting connections close when an attempt is counted. Its proof is still
/// checked, and it is counted once.
#[tokio::test]
async fn postgres_closed_connection_does_not_lose_a_counted_key_attempt() -> Result {
    use oteryn_db::test_support::{
        ConnectionLoss, connections_lost, lose_connections, untested_pool,
    };
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let id = db.account().await?;
    let key = db.key(id).await?;
    let cookie = db.session(Some(id)).await?;
    let pool = untested_pool(&db.pool).await?;
    let app = Database {
        pool: pool.clone(),
        admin: db.admin.clone(),
        schema: db.schema.clone(),
    }
    .app();
    let charged = |policy: &'static str| {
        sqlx::query_scalar::<_, Option<i64>>(
            "SELECT max(count)::bigint FROM web_rate_limits WHERE limiter_name=$1",
        )
        .bind(policy)
        .fetch_one(&db.pool)
    };

    lose_connections(
        &pool,
        ConnectionLoss::Waiting,
        1,
        "AFTER INSERT OR UPDATE ON web_rate_limits FOR EACH ROW
         WHEN (NEW.limiter_name='identity-recovery-key-manage')",
    )
    .await?;
    let form = serde_urlencoded::to_string([
        ("_csrf", "b".repeat(64)),
        ("current_password", CURRENT.into()),
        ("step_up", key.clone()),
    ])?;
    let response = app
        .clone()
        .oneshot(post("/en/account/recovery-key", &cookie, &form)?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(connections_lost(&pool, 1).await?);
    assert_eq!(charged("identity-recovery-key-manage").await?, Some(1));

    // The source-wide budget is charged first and the address second.
    lose_connections(
        &pool,
        ConnectionLoss::Waiting,
        2,
        "AFTER INSERT OR UPDATE ON web_rate_limits FOR EACH ROW
         WHEN (NEW.limiter_name='identity-recovery-key-use')",
    )
    .await?;
    let form = serde_urlencoded::to_string([
        ("_csrf", "b".repeat(64)),
        ("email", "owner@example.test".into()),
        ("recovery_key", key),
        ("password", NEW.into()),
        ("password_confirmation", NEW.into()),
    ])?;
    app.oneshot(post("/en/recovery-key", &cookie, &form)?)
        .await?;
    assert!(connections_lost(&pool, 2).await?);
    assert_eq!(charged("identity-recovery-key-use").await?, Some(1));
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert!(password::verify(NEW, &hash));
    pool.close().await;
    db.close().await
}
