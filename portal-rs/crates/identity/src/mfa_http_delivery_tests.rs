use super::{test_db::Database, *};
use axum::body::{Body, to_bytes};
use std::collections::BTreeMap;
use tower::ServiceExt;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const PASSWORD: &str = "test password";
const EMAIL: &str = "delivery@example.test";
const PUBLIC_HOST: &str = "portal.example.test";
const STAFF_HOST: &str = "admin.example.test";

#[derive(Clone)]
struct Browser {
    host: &'static str,
    locale: &'static str,
    ip: [u8; 4],
    cookies: BTreeMap<String, String>,
}

impl Browser {
    fn new(host: &'static str, locale: &'static str) -> Self {
        Self {
            host,
            locale,
            ip: [127, 0, 0, 1],
            cookies: BTreeMap::new(),
        }
    }

    fn path(&self, path: &str) -> String {
        format!("/{}{path}", self.locale)
    }

    fn accept(&mut self, response: &Response) -> TestResult {
        for value in response.headers().get_all(header::SET_COOKIE) {
            let raw = value.to_str()?;
            let (name, value) = raw
                .split(';')
                .next()
                .and_then(|pair| pair.split_once('='))
                .ok_or("malformed Set-Cookie")?;
            if value.is_empty() {
                self.cookies.remove(name);
            } else {
                self.cookies.insert(name.into(), value.into());
            }
        }
        Ok(())
    }

    async fn send(
        &self,
        app: &Router,
        method: &'static str,
        path: &str,
        fields: &[(&str, &str)],
    ) -> TestResult<Response> {
        let cookies = self
            .cookies
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ");
        Ok(app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method(method)
                    .uri(self.path(path))
                    .header(header::HOST, self.host)
                    .header(header::ORIGIN, format!("https://{}", self.host))
                    .header(header::COOKIE, cookies)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .extension(ConnectInfo(SocketAddr::from((self.ip, 1234))))
                    .body(Body::from(serde_urlencoded::to_string(fields)?))?,
            )
            .await?)
    }

    async fn form(&mut self, app: &Router, path: &str) -> TestResult<String> {
        let response = self.send(app, "GET", path, &[]).await?;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        self.accept(&response)?;
        let body = String::from_utf8(to_bytes(response.into_body(), 32768).await?.to_vec())?;
        body.split("name=\"_csrf\" value=\"")
            .nth(1)
            .and_then(|v| v.split('"').next())
            .map(str::to_owned)
            .ok_or_else(|| "missing form CSRF token".into())
    }

    async fn password(
        &self,
        app: &Router,
        path: &str,
        csrf: &str,
        password: &str,
    ) -> TestResult<Response> {
        self.send(
            app,
            "POST",
            path,
            &[("_csrf", csrf), ("email", EMAIL), ("password", password)],
        )
        .await
    }

    async fn start(&mut self, app: &Router) -> TestResult<String> {
        let csrf = self.form(app, "/login").await?;
        let response = self.password(app, "/login", &csrf, PASSWORD).await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(
            response.headers()[header::LOCATION],
            self.path(CHALLENGE_PATH)
        );
        self.accept(&response)?;
        self.form(app, CHALLENGE_PATH).await
    }

    async fn complete(
        &self,
        app: &Router,
        csrf: &str,
        code: &str,
        remember: bool,
    ) -> TestResult<Response> {
        self.send(
            app,
            "POST",
            CHALLENGE_PATH,
            &[
                ("_csrf", csrf),
                ("code", code),
                ("remember", if remember { "yes" } else { "" }),
            ],
        )
        .await
    }

    fn cookie(&self, name: &str) -> &str {
        &self.cookies[name]
    }
}

struct Account {
    id: uuid::Uuid,
    recovery: String,
    totp: totp_rs::TOTP,
}

async fn account(mfa: &Mfa) -> TestResult<Account> {
    let pool = mfa.pool();
    let id = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES($1,$2,'active','en',now()) RETURNING id",
    )
    .bind(EMAIL)
    .bind(oteryn_identity::password::hash(PASSWORD)?)
    .fetch_one(&pool)
    .await?;
    let enrollment = mfa.enroll(id, PASSWORD).await?.ok_or("enroll")?;
    let secret = totp_rs::Secret::Encoded(enrollment.secret).to_bytes()?;
    let totp = totp_rs::TOTP::new(totp_rs::Algorithm::SHA1, 6, 1, 30, secret)?;
    let recovery = mfa
        .confirm(id, PASSWORD, &totp.generate_current()?)
        .await?
        .ok_or("confirm")?
        .into_iter()
        .next()
        .ok_or("recovery code")?;
    sqlx::query("DELETE FROM account_recovery_codes WHERE account_id=$1 AND code_hash<>$2")
        .bind(id)
        .bind(oteryn_identity::mfa::digest(&recovery))
        .execute(&pool)
        .await?;
    Ok(Account { id, recovery, totp })
}

fn app(pool: PgPool) -> Router {
    let mut sessions = SessionLayer::new(pool.clone());
    sessions.csrf.trusted_origins = vec![format!("https://{PUBLIC_HOST}")];
    compose(
        Router::new(),
        pool.clone(),
        Mfa::new(pool, [7; 32]),
        sessions,
    )
}

async fn worker(pool: &PgPool) -> TestResult<PgPool> {
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(pool)
        .await?;
    Ok(sqlx::postgres::PgPoolOptions::new()
        .max_connections(3)
        .connect_with(
            (*pool.connect_options())
                .clone()
                .options([("search_path", schema)]),
        )
        .await?)
}

async fn assert_one_login(pool: &PgPool, account: uuid::Uuid, browser: &Browser) -> TestResult {
    let rows: Vec<(Vec<u8>, String)> =
        sqlx::query_as("SELECT id_hash,data->>'mfa_grant' FROM web_sessions WHERE account_id=$1")
            .bind(account)
            .fetch_all(pool)
            .await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].0,
        oteryn_identity::mfa::digest(browser.cookie(session::COOKIE_NAME))
    );
    assert!(
        Mfa::new(pool.clone(), [7; 32])
            .satisfied(account, &rows[0].1)
            .await?
    );
    let logins: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM security_events WHERE account_id=$1 AND kind='login_succeeded'",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;
    assert_eq!(logins, 1);
    Ok(())
}

#[tokio::test]
async fn lost_recovery_completion_redelivers_last_code_for_same_browser() -> TestResult {
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let Account { id, recovery, .. } = account(&mfa).await?;
    let issuer = app(db.pool.clone());
    let mut browser = Browser::new(PUBLIC_HOST, "en");
    let csrf = browser.start(&issuer).await?;

    let lost = browser.complete(&issuer, &csrf, &recovery, true).await?;
    assert_eq!(lost.headers()[header::LOCATION], "/en/");
    let mut original = browser.clone();
    original.accept(&lost)?;
    assert_ne!(
        original.cookie(session::COOKIE_NAME),
        browser.cookie(session::COOKIE_NAME)
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM account_recovery_codes")
            .fetch_one(&db.pool)
            .await?,
        0
    );
    assert_eq!(
        browser.send(&issuer, "GET", "/mfa", &[]).await?.headers()[header::LOCATION],
        "/en/login"
    );
    assert_eq!(
        browser
            .complete(&issuer, &csrf, &recovery, true)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    drop(issuer);

    // Start a new router and connection pool with only the deployed MFA key.
    let restarted = worker(&db.pool).await?;
    let router = app(restarted.clone());
    let mut foreign = Browser::new(PUBLIC_HOST, "en");
    foreign.ip = [127, 0, 0, 2];
    let foreign_csrf = foreign.start(&router).await?;
    let forbidden = foreign
        .complete(&router, &foreign_csrf, &recovery, false)
        .await?;
    assert_eq!(forbidden.headers()[header::LOCATION], "/en/mfa/challenge");

    let csrf = browser.start(&router).await?;
    assert_eq!(
        browser
            .complete(&router, "wrong", &recovery, false)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        browser
            .complete(&router, &csrf, "wrong", false)
            .await?
            .headers()[header::LOCATION],
        "/en/mfa/challenge"
    );
    let old_browser = browser.clone();
    let (first, second) = tokio::join!(
        browser.complete(&router, &csrf, &recovery, false),
        browser.complete(&router, &csrf, &recovery, false),
    );
    let replies = [first?, second?];
    let redelivered: Vec<_> = replies
        .iter()
        .filter(|response| {
            response
                .headers()
                .get(header::LOCATION)
                .is_some_and(|value| value == "/en/")
        })
        .collect();
    assert_eq!(
        redelivered.len(),
        1,
        "only one submission completes the fresh challenge"
    );
    // Drop that response too. Refreshing the login form starts another bounded
    // attempt from the same stale primary without needing a new factor.
    let csrf = browser.start(&router).await?;
    let retry = browser.complete(&router, &csrf, &recovery, false).await?;
    assert_eq!(retry.headers()[header::LOCATION], "/en/");
    browser.accept(&retry)?;
    assert_eq!(
        browser.cookie(session::COOKIE_NAME),
        original.cookie(session::COOKIE_NAME)
    );
    assert_eq!(browser.cookie(TRUSTED), original.cookie(TRUSTED));
    assert_one_login(&restarted, id, &browser).await?;

    // A live authenticated settings request acknowledges delivery.
    let settings = browser.send(&router, "GET", "/mfa", &[]).await?;
    assert_eq!(settings.status(), StatusCode::OK);
    let body = String::from_utf8(to_bytes(settings.into_body(), 32768).await?.to_vec())?;
    assert_eq!(body.matches("action=\"/en/mfa/devices\"").count(), 1);
    let mut stale = old_browser;
    stale.ip = [127, 0, 0, 3];
    let csrf = stale.start(&router).await?;
    assert_eq!(
        stale
            .complete(&router, &csrf, &recovery, false)
            .await?
            .headers()[header::LOCATION],
        "/en/mfa/challenge"
    );
    assert_one_login(&restarted, id, &browser).await?;
    restarted.close().await;
    db.close().await
}

#[tokio::test]
async fn lost_trusted_completion_redelivers_rotated_device_to_staff_browser() -> TestResult {
    const CHILD: &str = "OTERYN_TEST_STAFF_MFA_DELIVERY";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "mfa_http::delivery_tests::lost_trusted_completion_redelivers_rotated_device_to_staff_browser", "--nocapture"])
            .env(CHILD, "1")
            .env("OTERYN_ACCOUNT_MFA", "true")
            .env("OTERYN_ACCOUNT_LOGIN", "true")
            .env("OTERYN_ADMIN_PANEL", "true")
            .env("OTERYN_ADMIN_HOST", STAFF_HOST)
            .env("OTERYN_PUBLIC_ORIGIN", format!("https://{PUBLIC_HOST}"))
            .env("OTERYN_MFA_KEY", "07".repeat(32))
            .output()?;
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return Ok(());
    }
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let Account { id, recovery, .. } = account(&mfa).await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(id).execute(&db.pool).await?;
    let challenge = mfa
        .begin_login(&Credentials {
            email: EMAIL.into(),
            password: PASSWORD.into(),
        })
        .await?
        .ok_or("setup challenge")?;
    let old_device = mfa
        .complete(&challenge.token, &recovery, true)
        .await?
        .and_then(|auth| auth.trusted)
        .ok_or("legacy device")?;

    let router = staff_host::configured(configured(Router::new(), db.pool.clone()).await?)?;
    let path = "/login?next=%2Fadmin%2Faccounts";
    let mut browser = Browser::new(STAFF_HOST, "pl");
    browser.cookies.insert(TRUSTED.into(), old_device.clone());
    let csrf = browser.form(&router, path).await?;
    // Exercise the additive migration over a populated pre-receipt schema.
    let mut upgrade = db.pool.begin().await?;
    sqlx::query("DROP TABLE browser_mfa_completions")
        .execute(&mut *upgrade)
        .await?;
    sqlx::raw_sql(include_str!(
        "../../../migrations/20261209101560_identity_mfa_completion.sql"
    ))
    .execute(&mut *upgrade)
    .await?;
    upgrade.commit().await?;

    let lost = browser.password(&router, path, &csrf, PASSWORD).await?;
    assert_eq!(lost.status(), StatusCode::SEE_OTHER);
    assert_eq!(lost.headers()[header::LOCATION], "/admin/accounts");
    let mut original = browser.clone();
    original.accept(&lost)?;
    assert_ne!(original.cookie(TRUSTED), old_device);
    let devices: Vec<Vec<u8>> =
        sqlx::query_scalar("SELECT token_hash FROM account_mfa_tokens WHERE purpose='trusted'")
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(
        devices,
        vec![oteryn_identity::mfa::digest(original.cookie(TRUSTED))]
    );

    let mut other = Browser::new(STAFF_HOST, "pl");
    other.cookies.insert(TRUSTED.into(), old_device.clone());
    let csrf = other.form(&router, "/login").await?;
    assert_eq!(
        other
            .password(&router, "/login", &csrf, PASSWORD)
            .await?
            .headers()[header::LOCATION],
        "/pl/mfa/challenge"
    );

    let csrf = browser.form(&router, "/login").await?;
    assert_eq!(
        browser
            .password(&router, "/login", "bad", PASSWORD)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        browser
            .password(&router, "/login", &csrf, "wrong password")
            .await?
            .headers()[header::LOCATION],
        "/pl/login"
    );
    browser.cookies.insert(TRUSTED.into(), "ab".repeat(32));
    let refused = browser.password(&router, "/login", &csrf, PASSWORD).await?;
    assert_eq!(refused.headers()[header::LOCATION], "/pl/mfa/challenge");
    browser.accept(&refused)?;
    browser.cookies.insert(TRUSTED.into(), old_device);
    let csrf = browser.form(&router, "/login").await?;
    let response = browser.password(&router, "/login", &csrf, PASSWORD).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/admin/accounts");
    browser.accept(&response)?;
    assert_eq!(
        browser.cookie(session::COOKIE_NAME),
        original.cookie(session::COOKIE_NAME)
    );
    assert_eq!(browser.cookie(TRUSTED), original.cookie(TRUSTED));
    assert_one_login(&db.pool, id, &browser).await?;
    db.close().await
}

#[tokio::test]
async fn lost_email_completion_redelivers_original_mail_code() -> TestResult {
    retry_code(true).await
}

#[tokio::test]
async fn lost_totp_completion_redelivers_without_advancing_counter() -> TestResult {
    retry_code(false).await
}

async fn retry_code(email: bool) -> TestResult {
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let Account { id, totp, .. } = account(&mfa).await?;
    let app = app(db.pool.clone());
    let mut browser = Browser::new(PUBLIC_HOST, "pl");
    let csrf = browser.start(&app).await?;
    let code = if email {
        let token: String = sqlx::query_scalar(
            "SELECT data->>'mfa_pending' FROM web_sessions WHERE account_id IS NULL",
        )
        .fetch_one(&db.pool)
        .await?;
        mfa.email_code(&token).await?.ok_or("email fixture")?.1
    } else {
        totp.generate(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs()
                + 30,
        )
    };
    let lost = browser.complete(&app, &csrf, &code, false).await?;
    assert_eq!(lost.headers()[header::LOCATION], "/pl/");
    let mut original = browser.clone();
    original.accept(&lost)?;
    let before: i64 = sqlx::query_scalar("SELECT last_step FROM account_mfa_totp")
        .fetch_one(&db.pool)
        .await?;
    let csrf = browser.start(&app).await?;
    assert_eq!(
        browser.complete(&app, &csrf, "bad", false).await?.headers()[header::LOCATION],
        "/pl/mfa/challenge"
    );
    let response = browser.complete(&app, &csrf, &code, false).await?;
    assert_eq!(response.headers()[header::LOCATION], "/pl/");
    browser.accept(&response)?;
    assert_eq!(
        browser.cookie(session::COOKIE_NAME),
        original.cookie(session::COOKIE_NAME)
    );
    assert_eq!(
        before,
        sqlx::query_scalar::<_, i64>("SELECT last_step FROM account_mfa_totp")
            .fetch_one(&db.pool)
            .await?
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM account_mfa_tokens WHERE purpose='email'"
        )
        .fetch_one(&db.pool)
        .await?,
        0
    );
    assert_one_login(&db.pool, id, &browser).await?;
    db.close().await
}

#[test]
fn interrupted_mfa_instructions_render_in_polish_and_english() -> TestResult {
    for (language, guidance) in [
        (Language::Pl, "Jeśli weryfikacja zostanie przerwana"),
        (Language::En, "If verification is interrupted"),
    ] {
        let page = Page::new(language, "challenge", false);
        assert!(page.render()?.contains(guidance));
        assert!(
            !Page::new(language, "login", false)
                .render()?
                .contains(guidance)
        );
    }
    Ok(())
}

#[tokio::test]
async fn mfa_receipt_write_failure_rolls_back_factor_and_session() -> TestResult {
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let Account { id, recovery, .. } = account(&mfa).await?;
    let app = app(db.pool.clone());
    let mut browser = Browser::new(PUBLIC_HOST, "en");
    let csrf = browser.start(&app).await?;
    // Fail inside the receipt write, after both the factor and session changed.
    sqlx::query(
        "ALTER TABLE browser_mfa_completions ADD CONSTRAINT refuse_mfa_receipt CHECK (false)",
    )
    .execute(&db.pool)
    .await?;
    let failed = browser.complete(&app, &csrf, &recovery, true).await?;
    assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(failed.headers().get(header::SET_COOKIE).is_none());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM account_recovery_codes")
            .fetch_one(&db.pool)
            .await?,
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM web_sessions WHERE account_id IS NOT NULL"
        )
        .fetch_one(&db.pool)
        .await?,
        0
    );
    sqlx::query("ALTER TABLE browser_mfa_completions DROP CONSTRAINT refuse_mfa_receipt")
        .execute(&db.pool)
        .await?;
    let accepted = browser.complete(&app, &csrf, &recovery, true).await?;
    assert_eq!(accepted.headers()[header::LOCATION], "/en/");
    browser.accept(&accepted)?;
    assert_one_login(&db.pool, id, &browser).await?;
    db.close().await
}

#[tokio::test]
async fn recovery_factor_survives_challenge_expiry_during_consumption() -> TestResult {
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let Account { id, recovery, .. } = account(&mfa).await?;
    let pool = worker(&db.pool).await?;
    let app = app(pool.clone());
    let mut browser = Browser::new(PUBLIC_HOST, "en");
    let csrf = browser.start(&app).await?;
    let mut blocker = db.pool.begin().await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    sqlx::query("SELECT 1 FROM account_recovery_codes WHERE account_id=$1 FOR UPDATE")
        .bind(id)
        .execute(&mut *blocker)
        .await?;
    let (response, expired) = tokio::join!(
        browser.complete(&app, &csrf, &recovery, false),
        async {
            tokio::time::timeout(std::time::Duration::from_secs(4), async {
                loop {
                    sqlx::query("SELECT pg_stat_clear_snapshot()").execute(&mut *blocker).await?;
                    let waiting: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT FROM pg_stat_activity WHERE query LIKE 'DELETE FROM account_recovery_codes%' AND $1=ANY(pg_blocking_pids(pid)))",
                    ).bind(pid).fetch_one(&mut *blocker).await?;
                    if waiting {
                        break Ok::<_, sqlx::Error>(());
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            }).await??;
            sqlx::query("UPDATE account_mfa_tokens SET expires_at=clock_timestamp() WHERE purpose='challenge' AND account_id=$1")
                .bind(id).execute(&mut *blocker).await?;
            blocker.commit().await?;
            Ok::<_, Box<dyn std::error::Error>>(())
        },
    );
    expired?;
    assert_eq!(response?.headers()[header::LOCATION], "/en/mfa/challenge");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM account_recovery_codes")
            .fetch_one(&pool)
            .await?,
        1
    );
    let csrf = browser.start(&app).await?;
    let accepted = browser.complete(&app, &csrf, &recovery, false).await?;
    assert_eq!(accepted.headers()[header::LOCATION], "/en/");
    browser.accept(&accepted)?;
    assert_one_login(&pool, id, &browser).await?;
    pool.close().await;
    db.close().await
}

#[tokio::test]
async fn expired_mfa_delivery_and_deleted_session_refuse_replay() -> TestResult {
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let Account { id, recovery, .. } = account(&mfa).await?;
    let app = app(db.pool.clone());
    let mut browser = Browser::new(PUBLIC_HOST, "pl");
    let csrf = browser.start(&app).await?;
    let lost = browser.complete(&app, &csrf, &recovery, false).await?;
    assert_eq!(lost.headers()[header::LOCATION], "/pl/");
    // A second worker changes the lease while the original browser retries.
    let other_pool = worker(&db.pool).await?;
    sqlx::query(
        "UPDATE browser_mfa_completions SET expires_at=clock_timestamp() WHERE account_id=$1",
    )
    .bind(id)
    .execute(&other_pool)
    .await?;
    let csrf = browser.start(&app).await?;
    assert_eq!(
        browser
            .complete(&app, &csrf, &recovery, false)
            .await?
            .headers()[header::LOCATION],
        "/pl/mfa/challenge"
    );
    let mut authenticated = browser.clone();
    authenticated.accept(&lost)?;
    assert_one_login(&db.pool, id, &authenticated).await?;

    sqlx::query("UPDATE web_sessions SET idle_expires_at=clock_timestamp() WHERE account_id=$1")
        .bind(id)
        .execute(&other_pool)
        .await?;
    session::SessionCleanup {
        pool: other_pool.clone(),
    }
    .clean()
    .await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM browser_mfa_completions")
            .fetch_one(&other_pool)
            .await?,
        0
    );
    assert_eq!(
        browser
            .complete(&app, &csrf, &recovery, false)
            .await?
            .headers()[header::LOCATION],
        "/pl/mfa/challenge"
    );
    other_pool.close().await;
    db.close().await
}

#[tokio::test]
async fn mfa_flag_off_keeps_password_login_and_hides_completion() -> TestResult {
    const CHILD: &str = "OTERYN_TEST_MFA_DELIVERY_FLAG_OFF";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "mfa_http::delivery_tests::mfa_flag_off_keeps_password_login_and_hides_completion",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("OTERYN_ACCOUNT_MFA", "false")
            .env("OTERYN_ACCOUNT_LOGIN", "true")
            .env("OTERYN_PUBLIC_ORIGIN", format!("https://{PUBLIC_HOST}"))
            .output()?;
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return Ok(());
    }
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    let login_app = crate::login_http::configured_router(db.pool.clone());
    let app = configured(login_app, db.pool.clone()).await?;
    sqlx::query(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
                 VALUES($1,$2,'active','pl',now())",
    )
    .bind(EMAIL)
    .bind(oteryn_identity::password::hash(PASSWORD)?)
    .execute(&db.pool)
    .await?;
    let mut browser = Browser::new(PUBLIC_HOST, "pl");
    let login = browser.send(&app, "GET", "/login", &[]).await?;
    assert_eq!(login.status(), StatusCode::OK);
    browser.accept(&login)?;
    let html = String::from_utf8(to_bytes(login.into_body(), 32768).await?.to_vec())?;
    assert!(html.contains("name=\"password\""));
    assert!(!html.contains("/mfa/challenge"));
    assert!(!html.contains("Jeśli weryfikacja zostanie przerwana"));
    for method in ["GET", "POST"] {
        assert_eq!(
            browser
                .send(&app, method, CHALLENGE_PATH, &[])
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    let csrf = browser.form(&app, "/login").await?;
    let response = browser.password(&app, "/login", &csrf, PASSWORD).await?;
    assert_eq!(response.headers()[header::LOCATION], "/pl/");
    browser.accept(&response)?;
    assert_eq!(
        sqlx::query_scalar::<_, Vec<u8>>(
            "SELECT id_hash FROM web_sessions WHERE account_id IS NOT NULL"
        )
        .fetch_one(&db.pool)
        .await?,
        oteryn_identity::mfa::digest(browser.cookie(session::COOKIE_NAME))
    );
    db.close().await
}

#[tokio::test]
async fn restored_mfa_receipt_redelivers_only_the_original_live_session() -> TestResult {
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let Account { id, recovery, .. } = account(&mfa).await?;
    let issuer = app(db.pool.clone());
    let mut browser = Browser::new(PUBLIC_HOST, "en");
    let csrf = browser.start(&issuer).await?;
    let lost = browser.complete(&issuer, &csrf, &recovery, false).await?;
    assert_eq!(lost.headers()[header::LOCATION], "/en/");
    drop(issuer);

    // Restore the durable receipt with its original timestamps and linked session,
    // as in a logical backup. The new worker has no state from the issuing router.
    let restored = worker(&db.pool).await?;
    let backup: serde_json::Value =
        sqlx::query_scalar("SELECT to_jsonb(r) FROM browser_mfa_completions r WHERE account_id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
    let mut restore = restored.begin().await?;
    sqlx::query("DELETE FROM browser_mfa_completions WHERE account_id=$1")
        .bind(id)
        .execute(&mut *restore)
        .await?;
    sqlx::query(
        "INSERT INTO browser_mfa_completions
         SELECT * FROM jsonb_populate_record(NULL::browser_mfa_completions,$1)",
    )
    .bind(backup)
    .execute(&mut *restore)
    .await?;
    restore.commit().await?;

    let router = app(restored.clone());
    let csrf = browser.start(&router).await?;
    let recovered = browser.complete(&router, &csrf, &recovery, false).await?;
    assert_eq!(recovered.headers()[header::LOCATION], "/en/");
    let mut original = browser.clone();
    original.accept(&lost)?;
    browser.accept(&recovered)?;
    assert_eq!(
        browser.cookie(session::COOKIE_NAME),
        original.cookie(session::COOKIE_NAME)
    );
    assert_one_login(&restored, id, &browser).await?;
    restored.close().await;
    db.close().await
}
