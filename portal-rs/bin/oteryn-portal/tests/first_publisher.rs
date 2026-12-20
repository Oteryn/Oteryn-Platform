//! Production bootstrap through the operator binary and public/staff HTTP routes.

use oteryn_identity::{abuse::policy, breach, password};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    process::{Child, Command, Output, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use totp_rs::{Builder, Secret};
use uuid::Uuid;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const EMAIL: &str = "publisher@example.test";
const PASSWORD: &str = "publisher-test-password";
const VERSION: &str = "approved-publisher-test-v1";
const PUBLIC: &str = "portal.example.test";
const STAFF: &str = "staff.example.test";
const CREATE_ACTION: &str = "rbac.first_admin.account_created";

struct Database {
    admin: PgPool,
    pool: PgPool,
    schema: String,
    url: String,
}

impl Database {
    async fn open() -> Result<Self> {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let admin = oteryn_db::lazy_pool(&url)?;
        let schema = format!("first_publisher_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let separator = if url.contains('?') { '&' } else { '?' };
        let url =
            format!("{url}{separator}options=-csearch_path%3D{schema}&application_name={schema}");
        let pool = oteryn_db::lazy_pool(&url)?;
        let db = Self {
            admin,
            pool,
            schema,
            url,
        };
        success(db.command("migrate").output()?)?;
        db.cache_password(PASSWORD, false).await?;
        Ok(db)
    }

    fn command(&self, role: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_oteryn-portal"));
        command
            .arg(role)
            .env_clear()
            .env("OTERYN_ENV", "production")
            .env("OTERYN_ORACLE_DEPLOY_IMAGE", "1")
            .env("OTERYN_DATABASE_URL", &self.url)
            .env("OTERYN_PUBLIC_ORIGIN", format!("https://{PUBLIC}"))
            .env("OTERYN_ADMIN_HOST", STAFF)
            .env("OTERYN_ADMIN_PANEL", "true")
            .env("OTERYN_ACCOUNT_LOGIN", "true")
            .env("OTERYN_ACCOUNT_MFA", "true")
            .env("OTERYN_MFA_KEY", "12".repeat(32))
            .env("OTERYN_SMTP_HOST", "127.0.0.1")
            .env("OTERYN_SMTP_PORT", "1")
            .env("OTERYN_SMTP_USERNAME", "test")
            .env("OTERYN_SMTP_PASSWORD", "test")
            .env("OTERYN_MAIL_FROM", "mail@example.test")
            .env("OTERYN_SMTP_FROM", "mail@example.test")
            .env("OTERYN_NOTIFY_UNSUBSCRIBE_KEY", "13".repeat(32))
            .env(
                "OTERYN_NOTIFY_UNSUBSCRIBE_URL",
                format!("https://{PUBLIC}/unsubscribe"),
            )
            .env("OTERYN_PWNED_PASSWORDS_URL", "http://127.0.0.1:1/range/")
            .env("OTERYN_TERMS_VERSION", VERSION)
            .env("OTERYN_PRIVACY_VERSION", VERSION);
        command
    }

    async fn cache_password(&self, value: &str, breached: bool) -> Result {
        let digest = breach::sha1_hex(value);
        let (prefix, suffix) = digest.split_at(5);
        let suffixes: Vec<_> = breached.then_some(suffix.to_owned()).into_iter().collect();
        sqlx::query(
            "INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact)
             VALUES ($1,$2,now()+interval '1 day',true,pg_current_xact_id())",
        )
        .bind(prefix)
        .bind(suffixes)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    fn create(&self, email: &str, locale: &str) -> Command {
        let mut command = self.command("first-admin");
        command.args(["create-account", "--email", email, "--locale", locale]);
        command
    }

    fn grant(&self) -> std::io::Result<Output> {
        self.command("first-admin")
            .args(["--email", EMAIL])
            .output()
    }

    async fn counts(&self) -> Result<(i64, i64, i64, i64)> {
        Ok(sqlx::query_as(
            "SELECT (SELECT count(*) FROM accounts), (SELECT count(*) FROM account_roles),
                    (SELECT count(*) FROM outbox WHERE kind='email.verify'),
                    (SELECT count(*) FROM audit_log WHERE actor IS NULL AND action=$1)",
        )
        .bind(CREATE_ACTION)
        .fetch_one(&self.pool)
        .await?)
    }

    async fn token(&self) -> Result<String> {
        Ok(sqlx::query_scalar(
            "SELECT payload->>'token' FROM outbox WHERE kind='email.verify' ORDER BY created_at DESC LIMIT 1",
        )
        .fetch_one(&self.pool)
        .await?)
    }

    async fn close(self) -> Result {
        self.pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await?;
        Ok(())
    }
}

fn success(output: Output) -> Result {
    if !output.status.success() {
        return Err(format!(
            "command failed ({}): {}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(())
}

fn with_password(command: &mut Command, password: &str) -> Result<Child> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Err(error) = child
        .stdin
        .take()
        .ok_or("missing stdin")?
        .write_all(password.as_bytes())
        && error.kind() != std::io::ErrorKind::BrokenPipe
    {
        return Err(error.into());
    }
    Ok(child)
}

struct Service(Child);

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Default)]
struct Browser {
    port: u16,
    cookie: String,
}

impl Browser {
    fn request(
        &mut self,
        host: &str,
        method: &str,
        path: &str,
        form: &str,
        csrf: &str,
    ) -> Result<String> {
        let mut socket = TcpStream::connect(("127.0.0.1", self.port))?;
        socket.set_read_timeout(Some(Duration::from_secs(5)))?;
        write!(
            socket,
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\nOrigin: https://{host}\r\nCookie: {}\r\nX-CSRF-Token: {csrf}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{form}",
            self.cookie,
            form.len()
        )?;
        let mut response = String::new();
        socket.read_to_string(&mut response)?;
        if let Some((headers, _)) = response.split_once("\r\n\r\n") {
            for (key, value) in headers.lines().filter_map(|line| line.split_once(": ")) {
                if key.eq_ignore_ascii_case("set-cookie")
                    && value.starts_with("__Host-oteryn_session=")
                {
                    let cookie = value.split(';').next().ok_or("missing cookie")?;
                    self.cookie = if cookie.ends_with('=') {
                        String::new()
                    } else {
                        cookie.into()
                    };
                }
            }
        }
        Ok(response)
    }

    fn get(&mut self, host: &str, path: &str) -> Result<String> {
        self.request(host, "GET", path, "", "")
    }

    fn post(
        &mut self,
        host: &str,
        path: &str,
        page: &str,
        fields: &[(&str, &str)],
    ) -> Result<String> {
        let csrf = field(page, "name=\"_csrf\" value=\"", '"')?;
        let form = serde_urlencoded::to_string(
            fields
                .iter()
                .copied()
                .chain([("_csrf", csrf)])
                .collect::<Vec<_>>(),
        )?;
        self.request(host, "POST", path, &form, csrf)
    }
}

fn field<'a>(text: &'a str, prefix: &str, terminator: char) -> Result<&'a str> {
    text.split_once(prefix)
        .and_then(|(_, rest)| rest.split_once(terminator))
        .map(|(value, _)| value)
        .ok_or_else(|| format!("missing {prefix}").into())
}

#[track_caller]
fn expect_status(response: &str, code: u16) {
    let status = response.lines().next().unwrap_or_default();
    assert!(status.starts_with(&format!("HTTP/1.1 {code} ")), "{status}");
}

async fn serve(db: &Database, admin: bool, login: bool) -> Result<(Service, u16)> {
    let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
    let mut service = Service(
        db.command("serve")
            .env("OTERYN_ADMIN_PANEL", admin.to_string())
            .env("OTERYN_ADMIN_CONSOLE", admin.to_string())
            .env("OTERYN_ACCOUNT_LOGIN", login.to_string())
            .env("OTERYN_BIND", format!("127.0.0.1:{port}"))
            .env("PORTAL_NATIVE_ADMISSION_BIND", "127.0.0.1:0")
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let mut browser = Browser {
        port,
        ..Default::default()
    };
    for _ in 0..100 {
        if let Some(status) = service.0.try_wait()? {
            let mut log = String::new();
            if let Some(mut stdout) = service.0.stdout.take() {
                stdout.read_to_string(&mut log)?;
            }
            return Err(format!("serve stopped with {status}: {log}").into());
        }
        if browser
            .get(PUBLIC, "/healthz")
            .is_ok_and(|response| response.starts_with("HTTP/1.1 200"))
        {
            return Ok((service, port));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err("serve did not answer /healthz".into())
}

async fn attempt_verification_delivery(db: &Database, attempts: i32) -> Result {
    let mut worker = Service(db.command("worker").stdout(Stdio::null()).spawn()?);
    for _ in 0..100 {
        if let Some(status) = worker.0.try_wait()? {
            return Err(format!("worker stopped with {status}").into());
        }
        let retried: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM outbox WHERE kind='email.verify'
             AND attempts=$1 AND state='pending' AND last_error IS NOT NULL)",
        )
        .bind(attempts)
        .fetch_one(&db.pool)
        .await?;
        if retried {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err("worker did not retry failed verification mail".into())
}

#[tokio::test]
async fn oracle_first_publisher_bootstraps_and_opens_bilingual_signup() -> Result {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::open().await?;
    let (disabled, port) = serve(&db, false, false).await?;
    let mut browser = Browser {
        port,
        ..Default::default()
    };
    let home = browser.get(PUBLIC, "/en/")?;
    expect_status(&home, 200);
    assert!(!home.contains("href=\"/en/register\""));
    expect_status(&browser.get(STAFF, "/admin/registration-policy")?, 404);
    expect_status(&browser.get(PUBLIC, "/en/first-admin/create-account")?, 404);
    drop(disabled);

    let (server, port) = serve(&db, true, true).await?;
    let mut browser = Browser {
        port,
        ..Default::default()
    };
    for locale in ["en", "pl"] {
        expect_status(&browser.get(PUBLIC, &format!("/{locale}/register"))?, 503);
    }
    assert!(!db.grant()?.status.success());
    let created = with_password(
        db.create("Publisher@example.test", "pl")
            .env_remove("OTERYN_SMTP_FROM"),
        PASSWORD,
    )?
    .wait_with_output()?;
    let confirmation = String::from_utf8(created.stdout.clone())?;
    success(created)?;
    assert_eq!(db.counts().await?, (1, 0, 1, 1));

    let (actor, status, hash, locale): (Uuid, String, String, String) =
        sqlx::query_as("SELECT id,status,password_hash,locale FROM accounts WHERE email=$1")
            .bind(EMAIL)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(
        (status.as_str(), locale.as_str()),
        ("pending_verification", "pl")
    );
    assert!(confirmation.contains(&actor.to_string()));
    assert!(!confirmation.contains(PASSWORD));
    assert!(password::verify(PASSWORD, &hash));
    assert!(!db.grant()?.status.success());
    let audit: (String, serde_json::Value) =
        sqlx::query_as("SELECT target,after FROM audit_log WHERE actor IS NULL AND action=$1")
            .bind(CREATE_ACTION)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(
        audit,
        (
            actor.to_string(),
            serde_json::json!({"locale":"pl","status":"pending_verification"})
        )
    );

    let job = oteryn_db::outbox::claim(&db.pool, 1, 60)
        .await?
        .pop()
        .ok_or("missing first-account verification job")?;
    assert_eq!(job.kind, "email.verify");
    assert!(oteryn_db::outbox::claim(&db.pool, 1, 60).await?.is_empty());
    sqlx::query("UPDATE outbox SET leased_until=now()-interval '1 second' WHERE id=$1")
        .bind(job.id)
        .execute(&db.pool)
        .await?;
    attempt_verification_delivery(&db, 2).await?;
    assert!(!oteryn_db::outbox::finish(&db.pool, &job, None, false).await?);
    sqlx::query("UPDATE outbox SET run_after=now() WHERE id=$1")
        .bind(job.id)
        .execute(&db.pool)
        .await?;
    attempt_verification_delivery(&db, 3).await?;

    // The pre-existing resend path recovers an expired link while registration is closed.
    let expired = db.token().await?;
    sqlx::query("UPDATE account_email_tokens SET expires_at=now()-interval '1 second', updated_at=now()-interval '2 minutes'")
        .execute(&db.pool).await?;
    expect_status(
        &browser.get(PUBLIC, &format!("/pl/verify-email?token={expired}"))?,
        422,
    );
    let resend = "/pl/verify-email/resend";
    let page = browser.get(PUBLIC, resend)?;
    expect_status(
        &browser.post(PUBLIC, resend, &page, &[("email", EMAIL)])?,
        303,
    );
    let token = db.token().await?;
    assert!(
        token != expired,
        "resend kept the expired verification value"
    );
    let verify = format!("/pl/verify-email?token={token}");
    let page = browser.get(PUBLIC, &verify)?;
    expect_status(&page, 200);
    expect_status(&browser.request(PUBLIC, "POST", &verify, "", "")?, 403);
    expect_status(
        &browser.post(PUBLIC, &verify, &page, &[("password", PASSWORD)])?,
        200,
    );
    expect_status(&browser.get(PUBLIC, &verify)?, 422);
    assert!(!db.grant()?.status.success());

    let credentials = [("email", EMAIL), ("password", PASSWORD)];
    let login = "/pl/login";
    let page = browser.get(PUBLIC, login)?;
    expect_status(&browser.post(PUBLIC, login, &page, &credentials)?, 302);
    let page = browser.get(PUBLIC, "/pl/mfa")?;
    let enrollment = browser.post(PUBLIC, "/pl/mfa/enroll", &page, &[("password", PASSWORD)])?;
    expect_status(&enrollment, 200);
    let secret = field(&enrollment, "<p class=\"op-prose\">", '<')?;
    let totp = Builder::new()
        .with_secret(Secret::try_from_base32(secret)?)
        .build()?;
    let confirm = "/pl/mfa/confirm";
    let bad = browser.post(
        PUBLIC,
        confirm,
        &enrollment,
        &[("password", PASSWORD), ("code", "bad")],
    )?;
    expect_status(&bad, 302);
    // Use distinct counters for enrollment, staff login and policy confirmation.
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() % 30;
    if seconds >= 27 {
        tokio::time::sleep(Duration::from_secs(30 - seconds)).await;
    }
    let enrollment_step = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() / 30 - 1;
    let code = totp.generate(enrollment_step * 30).to_string();
    expect_status(
        &browser.post(
            PUBLIC,
            confirm,
            &enrollment,
            &[("password", PASSWORD), ("code", &code)],
        )?,
        200,
    );

    let body = tempfile::NamedTempFile::new()?;
    std::fs::write(
        body.path(),
        "Oteryn Publisher Fixture, 12 Test Lane, Example City.",
    )?;
    let publish = |slug: &str, locale: &str| -> Result<Output> {
        Ok(db
            .command("publish-legal-edition")
            .args([
                "--actor",
                &actor.to_string(),
                "--slug",
                slug,
                "--locale",
                locale,
                "--title",
                "Reviewed legal edition",
                "--version",
                VERSION,
                "--effective",
                "2020-01-01",
                "--reason",
                "Publish the approved first-install legal edition",
                "--final-approved",
                "--body-file",
            ])
            .arg(body.path())
            .output()?)
    };
    assert!(!publish("terms-of-service", "en")?.status.success());
    success(db.grant()?)?;
    assert!(!db.grant()?.status.success());
    assert!(!publish("terms-of-service", "pl")?.status.success());
    for (slug, locale) in [
        ("terms-of-service", "en"),
        ("terms-of-service", "pl"),
        ("privacy-policy", "en"),
    ] {
        success(publish(slug, locale)?)?;
        assert!(!db.command("check-signup-legal").output()?.status.success());
    }
    success(publish("privacy-policy", "pl")?)?;
    success(db.command("check-signup-legal").output()?)?;
    for locale in ["en", "pl"] {
        expect_status(&browser.get(PUBLIC, &format!("/{locale}/register"))?, 503);
    }
    let published: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='cms.page.saved' AND actor=$1",
    )
    .bind(actor)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(published, 4);

    let mut staff = Browser {
        port,
        ..Default::default()
    };
    let login = "/en/mfa/login";
    let page = staff.get(STAFF, login)?;
    expect_status(&staff.post(STAFF, login, &page, &credentials)?, 302);
    let challenge = "/en/mfa/challenge";
    let page = staff.get(STAFF, challenge)?;
    let current_step = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() / 30;
    let challenge_step = (enrollment_step + 1).max(current_step);
    let challenge_code = totp.generate(challenge_step * 30).to_string();
    expect_status(
        &staff.post(STAFF, challenge, &page, &[("code", &challenge_code)])?,
        303,
    );
    let audit = format!("/admin/console/audit?lang=en&operation={CREATE_ACTION}");
    let audit = staff.get(STAFF, &audit)?;
    expect_status(&audit, 200);
    assert!(audit.contains(CREATE_ACTION) && audit.contains(&actor.to_string()));
    let evidence_recorded: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM audit_log a JOIN audit_evidence_records r ON a.id=r.id
         WHERE a.action=$1 AND r.digest=audit_evidence_digest(a))",
    )
    .bind(CREATE_ACTION)
    .fetch_one(&db.pool)
    .await?;
    assert!(evidence_recorded);
    let panel = "/admin/registration-policy?lang=en";
    let page = staff.get(STAFF, panel)?;
    expect_status(&page, 200);
    let mut settings = policy::read(&db.pool).await?.values;
    settings.enabled = true;
    let fields = [
        ("revision", "0"),
        ("enabled", "true"),
        ("reason_pl", ""),
        ("reason_en", ""),
        ("work_bits", "16"),
        ("work_ttl_seconds", "300"),
        ("challenge_limit", "5"),
        ("attempt_limit", "5"),
        ("rate_window_seconds", "60"),
    ];
    assert!(
        !staff
            .post(STAFF, panel, &page, &fields)?
            .starts_with("HTTP/1.1 303")
    );
    let current_step = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() / 30;
    let confirmation_code = totp
        .generate((challenge_step + 1).max(current_step) * 30)
        .to_string();
    expect_status(
        &staff.post(
            STAFF,
            "/admin/registration-policy/confirm?lang=en",
            &page,
            &[("current_password", PASSWORD), ("totp", &confirmation_code)],
        )?,
        303,
    );
    let page = staff.get(STAFF, panel)?;
    expect_status(&staff.post(STAFF, panel, &page, &fields)?, 303);
    assert_eq!(policy::read(&db.pool).await?.values, settings);

    for locale in ["en", "pl"] {
        let mut player = Browser {
            port,
            ..Default::default()
        };
        let path = format!("/{locale}/register");
        let page = player.get(PUBLIC, &path)?;
        expect_status(&page, 200);
        for document in ["terms", "privacy"] {
            let link = format!("/{locale}/legal/{document}");
            assert!(page.contains(&format!("href=\"{link}\"")));
            assert!(
                player
                    .get(PUBLIC, &link)?
                    .contains("Oteryn Publisher Fixture")
            );
        }
        let csrf = field(&page, "name=\"_csrf\" value=\"", '"')?;
        let response =
            player.request(PUBLIC, "POST", &format!("{path}/abuse/challenge"), "", csrf)?;
        expect_status(&response, 200);
        let work = field(&response, "\"token\":\"", '"')?;
        let nonce = (0_u64..)
            .find(|nonce| Sha256::digest(format!("{work}:{nonce}"))[..2] == [0, 0])
            .ok_or("registration proof unavailable")?
            .to_string();
        let email = format!("player-{locale}@example.test");
        let response = player.post(
            PUBLIC,
            &path,
            &page,
            &[
                ("email", &email),
                ("password", PASSWORD),
                ("password_confirmation", PASSWORD),
                ("work_token", work),
                ("work_nonce", &nonce),
                ("terms", VERSION),
                ("privacy", VERSION),
            ],
        )?;
        expect_status(&response, 303);
        let consents: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM account_consents c JOIN accounts a ON a.id=c.account_id
             WHERE a.email=$1 AND a.locale=$2 AND c.document_version=$3",
        )
        .bind(email)
        .bind(locale)
        .bind(VERSION)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(consents, 2);
    }
    drop(server);
    db.close().await
}

#[tokio::test]
async fn first_publisher_console_refuses_invalid_requests_and_serializes_creation() -> Result {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::open().await?;
    for mut command in [
        db.create(EMAIL, "de"),
        db.create("Name <operator@example.test>", "en"),
    ] {
        assert_eq!(
            with_password(&mut command, PASSWORD)?
                .wait_with_output()?
                .status
                .code(),
            Some(2)
        );
    }
    for flag in [
        "OTERYN_ADMIN_PANEL",
        "OTERYN_ACCOUNT_LOGIN",
        "OTERYN_ACCOUNT_MFA",
    ] {
        assert_eq!(
            with_password(db.create(EMAIL, "en").env(flag, "false"), PASSWORD)?
                .wait_with_output()?
                .status
                .code(),
            Some(2)
        );
    }
    for missing in [
        "OTERYN_SMTP_PASSWORD",
        "OTERYN_MAIL_FROM",
        "OTERYN_NOTIFY_UNSUBSCRIBE_KEY",
    ] {
        let output = with_password(db.create(EMAIL, "en").env_remove(missing), PASSWORD)?
            .wait_with_output()?;
        assert_eq!(
            output.status.code(),
            Some(2),
            "configuration without {missing}"
        );
    }
    for password in ["too short", "two\nlines of password"] {
        assert_eq!(
            with_password(&mut db.create(EMAIL, "en"), password)?
                .wait_with_output()?
                .status
                .code(),
            Some(2)
        );
    }
    let breached = "breached-test-password";
    db.cache_password(breached, true).await?;
    assert_eq!(
        with_password(&mut db.create(EMAIL, "en"), breached)?
            .wait_with_output()?
            .status
            .code(),
        Some(2)
    );
    assert!(
        !with_password(&mut db.create(EMAIL, "en"), "unavailable-corpus-password")?
            .wait_with_output()?
            .status
            .success()
    );
    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
        .execute(&db.pool)
        .await?;
    assert_eq!(
        with_password(&mut db.create(EMAIL, "en"), PASSWORD)?
            .wait_with_output()?
            .status
            .code(),
        Some(2)
    );
    sqlx::query("UPDATE registration_abuse_policy SET enabled=false")
        .execute(&db.pool)
        .await?;

    // An older nonstaff account already provides a path through standard first-admin.
    sqlx::query("INSERT INTO accounts(email,password_hash,locale) VALUES ('old@example.test','unused','pl')").execute(&db.pool).await?;
    assert_eq!(
        with_password(&mut db.create(EMAIL, "en"), PASSWORD)?
            .wait_with_output()?
            .status
            .code(),
        Some(2)
    );
    assert_eq!(db.counts().await?, (1, 0, 0, 0));
    sqlx::query("DELETE FROM accounts")
        .execute(&db.pool)
        .await?;

    sqlx::query("ALTER TABLE audit_log ADD CONSTRAINT reject_create CHECK (action <> 'rbac.first_admin.account_created')")
        .execute(&db.pool).await?;
    let output = with_password(&mut db.create(EMAIL, "en"), PASSWORD)?.wait_with_output()?;
    assert!(String::from_utf8_lossy(&output.stderr).contains("Could not record"));
    assert_eq!(db.counts().await?, (0, 0, 0, 0));
    let tokens: i64 = sqlx::query_scalar("SELECT count(*) FROM account_email_tokens")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(tokens, 0);
    sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT reject_create")
        .execute(&db.pool)
        .await?;

    let mut policy_lock = db.pool.begin().await?;
    sqlx::query("SELECT singleton FROM registration_abuse_policy WHERE singleton FOR SHARE")
        .fetch_one(&mut *policy_lock)
        .await?;
    let first = with_password(&mut db.create(EMAIL, "en"), PASSWORD)?;
    let second = with_password(&mut db.create("second@example.test", "pl"), PASSWORD)?;
    // Both processes pass the precheck and reach the policy lock before either
    // can create an account.
    let mut waiting = 0;
    for _ in 0..150 {
        waiting = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM pg_stat_activity WHERE application_name=$1
             AND wait_event_type='Lock' AND query LIKE 'SELECT singleton FROM registration_abuse_policy%'",
        )
        .bind(&db.schema)
        .fetch_one(&db.pool)
        .await?;
        if waiting == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    policy_lock.commit().await?;
    assert_eq!(waiting, 2);
    let outcomes = [first.wait_with_output()?, second.wait_with_output()?];
    assert_eq!(
        outcomes
            .iter()
            .filter(|output| output.status.success())
            .count(),
        1
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|output| output.status.code() == Some(2))
            .count(),
        1
    );
    assert_eq!(db.counts().await?, (1, 0, 1, 1));

    // Preserve the durable receipt across account removal. A fresh process must
    // also refuse when a retained snapshot contains the receipt but no account.
    sqlx::query("DELETE FROM account_email_tokens")
        .execute(&db.pool)
        .await?;
    sqlx::query("DELETE FROM accounts")
        .execute(&db.pool)
        .await?;
    assert_eq!(
        with_password(&mut db.create(EMAIL, "en"), PASSWORD)?
            .wait_with_output()?
            .status
            .code(),
        Some(2)
    );
    assert_eq!(db.counts().await?, (0, 0, 1, 1));
    db.close().await
}
