//! Starts the real binary with the admin panel disabled and checks that it serves.
//! Router assembly happens at startup, so an overlapping route between two
//! modules only shows up as a panic here, not in per-crate tests.
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Server(Child);

const UNREACHABLE_DB: &str = "postgres://startup-test@127.0.0.1:1/startup_test";
const PUBLIC_ORIGIN: &str = "https://portal.example.invalid";
const NONCANONICAL_ORIGIN: &str = "https://portal.example.invalid:443";

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn get(port: u16, path: &str) -> Option<String> {
    request(port, "GET", path, "Host: 127.0.0.1\r\n", "")
}

fn request(port: u16, method: &str, path: &str, headers: &str, body: &str) -> Option<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nConnection: close\r\n{headers}Content-Length: {}\r\n\r\n{body}",
        body.len(),
    )
    .ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    Some(response)
}

fn csrf_token(page: &str) -> Option<&str> {
    let (_, rest) = page.split_once("name=\"_csrf\" value=\"")?;
    rest.split_once('"').map(|(token, _)| token)
}

fn session_cookie(response: &str) -> Option<&str> {
    let (headers, _) = response.split_once("\r\n\r\n")?;
    let cookie = headers
        .lines()
        .filter_map(|line| line.strip_prefix("set-cookie: "))
        .rfind(|value| !value.contains("Max-Age=0"))?;
    cookie.split_once(';').map(|(value, _)| value)
}

fn login_server(
    port: u16,
    origin: &str,
    login: bool,
    mfa: bool,
    database: &str,
) -> std::io::Result<Server> {
    Command::new(env!("CARGO_BIN_EXE_oteryn-portal"))
        .arg("serve")
        .env_clear()
        .env("OTERYN_ENV", "testing")
        .env("OTERYN_BIND", format!("127.0.0.1:{port}"))
        .env("OTERYN_PUBLIC_ORIGIN", origin)
        .env("OTERYN_ACCOUNT_LOGIN", login.to_string())
        .env("OTERYN_ACCOUNT_MFA", mfa.to_string())
        .env("OTERYN_ACCOUNT_EMAIL_CHANGE", mfa.to_string())
        .env("OTERYN_MFA_KEY", "07".repeat(32))
        .env("OTERYN_DATABASE_URL", database)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map(Server)
}

#[test]
fn serve_refuses_noncanonical_public_origin_with_login_enabled()
-> Result<(), Box<dyn std::error::Error>> {
    let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
    let mut server = login_server(port, NONCANONICAL_ORIGIN, true, false, UNREACHABLE_DB)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = server.0.try_wait()? {
            assert!(!status.success());
            let mut log = String::new();
            server
                .0
                .stdout
                .take()
                .ok_or("missing stdout")?
                .read_to_string(&mut log)?;
            server
                .0
                .stderr
                .take()
                .ok_or("missing stderr")?
                .read_to_string(&mut log)?;
            assert!(
                log.contains("OTERYN_PUBLIC_ORIGIN must be a canonical HTTP(S) origin"),
                "{log}"
            );
            return Ok(());
        }
        assert!(
            get(port, "/healthz").is_none(),
            "server accepted the noncanonical origin"
        );
        assert!(
            Instant::now() < deadline,
            "server did not refuse startup within 30 s"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[tokio::test]
async fn postgres_serve_public_login_origin_in_both_locales()
-> Result<(), Box<dyn std::error::Error>> {
    use oteryn_db::test_support::{create_fixture_schema, drop_fixture_schema};

    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let admin = oteryn_db::lazy_pool(&url)?;
    let schema = format!("login_origin_{}", uuid::Uuid::now_v7().simple());
    create_fixture_schema(&admin, &schema).await?;
    let separator = if url.contains('?') { '&' } else { '?' };
    let scoped_url = format!("{url}{separator}options=-csearch_path%3D{schema}");
    let pool = oteryn_db::lazy_pool(&scoped_url)?;
    oteryn_db::migrate(&pool).await?;

    for (login, mfa) in [(false, true), (true, false), (true, true)] {
        let origin = if login {
            PUBLIC_ORIGIN
        } else {
            NONCANONICAL_ORIGIN
        };
        let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
        let mut server = login_server(port, origin, login, mfa, &scoped_url)?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            assert!(
                server.0.try_wait()?.is_none(),
                "server exited during startup"
            );
            if let Some(health) = get(port, "/healthz") {
                assert!(health.starts_with("HTTP/1.1 200"), "{health}");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "server did not answer /healthz within 30 s"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        let host = "Host: portal.example.invalid\r\n";
        for locale in ["pl", "en"] {
            let home = request(port, "GET", &format!("/{locale}/"), host, "")
                .ok_or("missing home response")?;
            assert!(home.starts_with("HTTP/1.1 200"));
            let path = format!("/{locale}/login");
            assert_eq!(home.contains(&format!("href=\"{path}\"")), login);
            let page = request(port, "GET", &path, host, "").ok_or("missing login response")?;
            if !login {
                assert!(page.starts_with("HTTP/1.1 404"));
                let post = request(port, "POST", &path, host, "").ok_or("missing POST response")?;
                assert!(post.starts_with("HTTP/1.1 404"));
                continue;
            }
            assert!(page.starts_with("HTTP/1.1 200"));
            let csrf = csrf_token(&page).ok_or("missing login CSRF token")?;
            let guest = session_cookie(&page).ok_or("missing guest cookie")?;
            let email = format!("{locale}-{mfa}@example.invalid");
            let account: uuid::Uuid = sqlx::query_scalar(
                "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
                 VALUES ($1,$2,'active',$3,now()) RETURNING id",
            )
            .bind(&email)
            .bind(oteryn_identity::password::hash("test password")?)
            .bind(locale)
            .fetch_one(&pool)
            .await?;
            let backup_code = if mfa {
                let mfa = oteryn_identity::mfa::Mfa::new(pool.clone(), [7; 32]);
                let enrollment = mfa
                    .enroll(account, "test password")
                    .await?
                    .ok_or("MFA enrollment")?;
                let secret = totp_rs::Secret::Encoded(enrollment.secret).to_bytes()?;
                let code = totp_rs::TOTP::new(totp_rs::Algorithm::SHA1, 6, 1, 30, secret)?
                    .generate_current()?;
                mfa.confirm(account, "test password", &code)
                    .await?
                    .ok_or("MFA confirmation")?
                    .into_iter()
                    .next()
            } else {
                None
            };
            let sessions = || {
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM web_sessions WHERE account_id=$1",
                )
                .bind(account)
                .fetch_one(&pool)
            };
            let submit = |path: &str, cookie: &str, csrf: &str, fields: &str, origin: &str| {
                let headers = format!(
                    "{host}Cookie: {cookie}\r\nOrigin: {origin}\r\nSec-Fetch-Site: same-origin\r\nContent-Type: application/x-www-form-urlencoded\r\n"
                );
                request(
                    port,
                    "POST",
                    path,
                    &headers,
                    &format!("_csrf={csrf}&{fields}"),
                )
                .ok_or("missing POST response")
            };
            let fields = format!("email={email}&password=test+password");
            let login = |origin| submit(&path, guest, csrf, &fields, origin);
            assert!(login(NONCANONICAL_ORIGIN)?.starts_with("HTTP/1.1 403"));
            assert!(login("https://other.example.invalid")?.starts_with("HTTP/1.1 403"));
            assert_eq!(sessions().await?, 0);
            let response = login(PUBLIC_ORIGIN)?;
            assert!(response.starts_with("HTTP/1.1 302"));
            if mfa {
                let path = format!("/{locale}/mfa/challenge");
                assert!(response.contains(&format!("\r\nlocation: {path}\r\n")));
                assert_eq!(sessions().await?, 0);
                let pending = session_cookie(&response).ok_or("missing challenge cookie")?;
                let page = request(
                    port,
                    "GET",
                    &path,
                    &format!("{host}Cookie: {pending}\r\n"),
                    "",
                )
                .ok_or("missing challenge response")?;
                assert!(page.starts_with("HTTP/1.1 200"));
                let csrf = csrf_token(&page).ok_or("missing challenge CSRF token")?;
                let fields = format!("code={}", backup_code.ok_or("missing backup code")?);
                let challenge = |origin| submit(&path, pending, csrf, &fields, origin);
                assert!(challenge(NONCANONICAL_ORIGIN)?.starts_with("HTTP/1.1 403"));
                assert_eq!(sessions().await?, 0);
                let accepted = challenge(PUBLIC_ORIGIN)?;
                assert!(accepted.starts_with("HTTP/1.1 302"));
                assert!(challenge(PUBLIC_ORIGIN)?.starts_with("HTTP/1.1 403"));
                let signed_in = session_cookie(&accepted).ok_or("missing signed-in cookie")?;
                let email_page = request(
                    port,
                    "GET",
                    &format!("/{locale}/account/security/email"),
                    &format!("{host}Cookie: {signed_in}\r\n"),
                    "",
                )
                .ok_or("missing email-change response")?;
                assert!(email_page.starts_with("HTTP/1.1 200"));
            }
            assert!(login(PUBLIC_ORIGIN)?.starts_with("HTTP/1.1 403"));
            assert_eq!(sessions().await?, 1);
        }
    }
    pool.close().await;
    drop_fixture_schema(&admin, &schema).await?;
    Ok(())
}

#[test]
fn serve_starts_and_answers_health_and_legacy_redirects() -> Result<(), Box<dyn std::error::Error>>
{
    let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_oteryn-portal"))
            .arg("serve")
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("OTERYN_ENV", "testing")
            .env("OTERYN_BIND", format!("127.0.0.1:{port}"))
            .env("OTERYN_PUBLIC_ORIGIN", format!("http://127.0.0.1:{port}"))
            .env("OTERYN_ADMIN_PANEL", "false")
            .env("OTERYN_ADMIN_HOST", "https://staff.example")
            // Pools are lazy; startup must not need a reachable database.
            .env(
                "OTERYN_DATABASE_URL",
                "postgres://startup-test@127.0.0.1:1/startup_test",
            )
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let health = loop {
        if let Some(status) = server.0.try_wait()? {
            let mut stderr = String::new();
            if let Some(mut pipe) = server.0.stderr.take() {
                pipe.read_to_string(&mut stderr)?;
            }
            return Err(format!("server exited early ({status}): {stderr}").into());
        }
        if let Some(response) = get(port, "/healthz") {
            break response;
        }
        if Instant::now() > deadline {
            return Err("server did not answer /healthz within 30 s".into());
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");
    let legacy = get(port, "/servers").ok_or("no response for /servers")?;
    assert!(legacy.starts_with("HTTP/1.1 301"), "{legacy}");
    assert!(
        legacy.to_ascii_lowercase().contains("location: /pl/worlds"),
        "{legacy}"
    );
    let unknown = get(port, "/no-such-page").ok_or("no response")?;
    assert!(unknown.starts_with("HTTP/1.1 404"), "{unknown}");
    Ok(())
}

#[test]
fn oracle_candidate_accepts_predecessor_image_check() -> Result<(), Box<dyn std::error::Error>> {
    let check = |directory: &str, oracle: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_oteryn-portal"));
        command
            .env_clear()
            .env("OTERYN_STATIC_DIR", directory)
            .arg("check-image");
        if oracle {
            command.env("OTERYN_ORACLE_DEPLOY_IMAGE", "1");
        }
        command.output()
    };
    let static_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../static");
    assert!(check(static_dir, true)?.status.success());
    assert!(check(static_dir, false)?.status.success());
    assert!(
        !check(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"), true)?
            .status
            .success()
    );
    Ok(())
}

#[tokio::test]
async fn live_signup_preflight_requires_staged_bilingual_editions_before_migration()
-> Result<(), Box<dyn std::error::Error>> {
    use oteryn_db::test_support::{APPROVED_SIGNUP_EDITION, seed_signup_editions};
    use oteryn_identity::consents::DEFAULT_LEGAL_VERSION;

    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let admin = oteryn_db::lazy_pool(&url)?;
    let schema = format!("signup_upgrade_{}", uuid::Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let separator = if url.contains('?') { '&' } else { '?' };
    let scoped_url = format!("{url}{separator}options=-csearch_path%3D{schema}");
    let pool = oteryn_db::lazy_pool(&scoped_url)?;
    let check = |command: &str, version: &str, oracle: bool| {
        let mut process = Command::new(env!("CARGO_BIN_EXE_oteryn-portal"));
        process
            .arg(command)
            .env_clear()
            .env("OTERYN_ENV", "production")
            .env("OTERYN_DATABASE_URL", &scoped_url)
            .env("OTERYN_TERMS_VERSION", version)
            .env("OTERYN_PRIVACY_VERSION", version)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if oracle {
            process.env("OTERYN_ORACLE_DEPLOY_IMAGE", "1");
        }
        process.status()
    };
    let upgrade = "check-signup-legal-upgrade";
    let strict = "check-signup-legal";
    assert!(check(upgrade, DEFAULT_LEGAL_VERSION, false)?.success());
    assert!(!check(strict, DEFAULT_LEGAL_VERSION, false)?.success());
    let preceding = sqlx::migrate::Migrator {
        migrations: std::borrow::Cow::Owned(
            oteryn_db::MIGRATOR
                .iter()
                .filter(|migration| migration.version < 20261122124500)
                .cloned()
                .collect(),
        ),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    preceding.run(&pool).await?;
    let legacy = (APPROVED_SIGNUP_EDITION.0, APPROVED_SIGNUP_EDITION.1, false);
    seed_signup_editions(&pool, DEFAULT_LEGAL_VERSION, legacy, legacy).await?;

    assert!(!check(strict, DEFAULT_LEGAL_VERSION, false)?.success());
    assert!(!check(upgrade, DEFAULT_LEGAL_VERSION, false)?.success());
    assert!(!check("migrate", DEFAULT_LEGAL_VERSION, true)?.success());
    let migration_applied = || {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version=20261122124500)",
        )
        .fetch_one(&pool)
    };
    assert!(!migration_applied().await?);

    let approved = "approved-fixture-v2";
    for (version, locale) in [(" ", "en"), (" ", "pl"), (approved, "en"), (approved, "pl")] {
        sqlx::query(
            "WITH staged AS (
                UPDATE editorial_pages SET legal_version=$1 WHERE locale=$2 RETURNING *
             )
             INSERT INTO page_legal_versions(page_id,locale,version,content)
             SELECT page_id,locale,legal_version,jsonb_build_object(
                 'title',title,'body',body,'effective',legal_effective_date::text,'final_approved',true)
             FROM staged",
        )
        .bind(version)
        .bind(locale)
        .execute(&pool)
        .await?;
        let ready = version == approved && locale == "pl";
        assert_eq!(check(strict, version, false)?.success(), ready);
        assert_eq!(check(upgrade, version, false)?.success(), ready);
    }
    assert!(check("migrate", approved, true)?.success());
    assert!(migration_applied().await?);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM page_legal_versions WHERE version=$1")
            .bind(DEFAULT_LEGAL_VERSION)
            .fetch_one(&pool)
            .await?,
        4
    );
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    Ok(())
}
