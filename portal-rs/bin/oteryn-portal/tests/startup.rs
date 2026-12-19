//! Starts the real binary with the admin panel disabled and checks that it serves.
//! Router assembly happens at startup, so an overlapping route between two
//! modules only shows up as a panic here, not in per-crate tests.
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn get(port: u16, path: &str) -> Option<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    Some(response)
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

fn check_image(directory: impl AsRef<Path>, oracle: bool) -> std::io::Result<Output> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_oteryn-portal"));
    command
        .env_clear()
        .env("OTERYN_STATIC_DIR", directory.as_ref())
        .arg("check-image");
    if oracle {
        command.env("OTERYN_ORACLE_DEPLOY_IMAGE", "1");
    }
    command.output()
}

#[test]
fn oracle_candidate_accepts_predecessor_image_check() -> Result<(), Box<dyn std::error::Error>> {
    let static_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../static");
    assert!(check_image(static_dir, true)?.status.success());
    assert!(check_image(static_dir, false)?.status.success());
    assert!(
        !check_image(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"), true)?
            .status
            .success()
    );
    Ok(())
}

#[test]
fn oracle_candidate_refuses_missing_or_non_file_stylesheet() -> std::io::Result<()> {
    let directory = tempfile::tempdir()?;
    let stylesheet = directory.path().join("css/tokens.css");
    std::fs::create_dir(directory.path().join("css"))?;
    let assert_refused = || -> std::io::Result<()> {
        let output = check_image(directory.path(), true)?;
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("tokens.css"));
        Ok(())
    };
    assert_refused()?;
    std::fs::create_dir(&stylesheet)?;
    assert_refused()
}

const STYLES: &[&str] = &[
    "css/tokens.css",
    "css/components.css",
    "css/home.css",
    "thais/shell.css",
    "thais/interior.css",
    "thais/home.css",
];

const SCRIPTS: &[&str] = &[
    "account/game-login.js",
    "atlas/viewer.js",
    "js/admin-downloads.js",
    "js/journal-reminders.js",
    "passkeys.js",
    "thais/home.js",
];

fn image_assets(root: &Path) -> std::io::Result<()> {
    for asset in STYLES.iter().chain(SCRIPTS) {
        let target = root.join(asset);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(
            Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../static")).join(asset),
            target,
        )?;
    }
    Ok(())
}

#[test]
fn check_image_refuses_each_missing_or_non_file_browser_script() -> std::io::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    image_assets(root)?;
    assert!(check_image(root, false)?.status.success());
    for script in SCRIPTS {
        let path = root.join(script);
        let bytes = std::fs::read(&path)?;
        std::fs::remove_file(&path)?;
        let assert_refused = || -> std::io::Result<()> {
            let result = check_image(root, false)?;
            assert_eq!(result.status.code(), Some(1), "{script}");
            assert!(result.stdout.is_empty());
            assert!(String::from_utf8_lossy(&result.stderr).contains(script));
            Ok(())
        };
        assert_refused()?;
        std::fs::create_dir(&path)?;
        assert_refused()?;
        std::fs::remove_dir(&path)?;
        std::fs::write(&path, bytes)?;
    }
    assert!(check_image(root, false)?.status.success());
    Ok(())
}

#[cfg(unix)]
#[test]
fn oracle_candidate_checks_stylesheet_access_as_runtime_user() -> std::io::Result<()> {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir()?;
    let root = directory.path();
    image_assets(root)?;
    assert!(check_image(root, true)?.status.success());

    let stylesheet = root.join("css/tokens.css");
    for (path, restricted_mode) in [(stylesheet.as_path(), 0o000), (root, 0o600)] {
        let permissions = fs::metadata(path)?.permissions();
        fs::set_permissions(path, Permissions::from_mode(restricted_mode))?;
        let access = fs::File::open(&stylesheet);
        let output = check_image(root, true);
        fs::set_permissions(path, permissions)?;

        // A privileged test process can legitimately bypass these mode bits.
        let output = output?;
        assert_eq!(output.status.success(), access.is_ok(), "{path:?}");
        if let Err(error) = access {
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
            assert!(String::from_utf8_lossy(&output.stderr).contains("tokens.css"));
        }
    }
    Ok(())
}

#[tokio::test]
async fn oracle_first_install_migrates_an_empty_schema_and_preserves_legal_gate()
-> Result<(), Box<dyn std::error::Error>> {
    use oteryn_identity::consents::DEFAULT_LEGAL_VERSION;

    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let admin = oteryn_db::lazy_pool(&url)?;
    let schema = format!("signup_first_install_{}", uuid::Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let separator = if url.contains('?') { '&' } else { '?' };
    let scoped_url = format!("{url}{separator}options=-csearch_path%3D{schema}");
    let pool = oteryn_db::lazy_pool(&scoped_url)?;
    let oracle = |role: &str| {
        Command::new(env!("CARGO_BIN_EXE_oteryn-portal"))
            .arg(role)
            .env_clear()
            .env("OTERYN_ENV", "production")
            .env("OTERYN_DATABASE_URL", &scoped_url)
            .env("OTERYN_TERMS_VERSION", DEFAULT_LEGAL_VERSION)
            .env("OTERYN_PRIVACY_VERSION", DEFAULT_LEGAL_VERSION)
            .env("OTERYN_ORACLE_DEPLOY_IMAGE", "1")
            .output()
    };

    let upgrade = "check-signup-legal-upgrade";
    // An unrelated relation alone is enough to distinguish an incomplete
    // installation from a fresh schema.
    sqlx::query("CREATE TABLE existing_data (id integer)")
        .execute(&pool)
        .await?;
    assert!(!oracle(upgrade)?.status.success());
    assert!(!oracle("migrate")?.status.success());
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT to_regclass('_sqlx_migrations') IS NULL")
            .fetch_one(&pool)
            .await?
    );
    sqlx::query("DROP TABLE existing_data")
        .execute(&pool)
        .await?;

    assert!(oracle(upgrade)?.status.success());
    let migrate = oracle("migrate")?;
    assert!(
        migrate.status.success(),
        "first-install migration failed: {}{}",
        String::from_utf8_lossy(&migrate.stdout),
        String::from_utf8_lossy(&migrate.stderr)
    );
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT to_regclass('pages') IS NOT NULL")
            .fetch_one(&pool)
            .await?
    );
    assert!(!oracle("check-signup-legal")?.status.success());
    assert!(!oracle(upgrade)?.status.success());
    assert!(!oracle("migrate")?.status.success());

    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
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
    oteryn_db::MIGRATOR
        .run_to(20261122124500 - 1, &pool)
        .await?;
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
    oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
    Ok(())
}

struct OracleInstall {
    admin: sqlx::PgPool,
    pool: sqlx::PgPool,
    schema: String,
    url: String,
}

impl OracleInstall {
    async fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let admin = oteryn_db::lazy_pool(&url)?;
        let schema = format!("signup_resume_{}", uuid::Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let separator = if url.contains('?') { '&' } else { '?' };
        let url = format!("{url}{separator}options=-csearch_path%3D{schema}");
        let pool = oteryn_db::lazy_pool(&url)?;
        Ok(Self {
            admin,
            pool,
            schema,
            url,
        })
    }

    fn command(&self, role: &str, first_install: bool) -> Command {
        use oteryn_identity::consents::DEFAULT_LEGAL_VERSION;

        let mut command = Command::new(env!("CARGO_BIN_EXE_oteryn-portal"));
        command
            .arg(role)
            .env_clear()
            .env("OTERYN_ENV", "production")
            .env("OTERYN_DATABASE_URL", &self.url)
            .env("OTERYN_TERMS_VERSION", DEFAULT_LEGAL_VERSION)
            .env("OTERYN_PRIVACY_VERSION", DEFAULT_LEGAL_VERSION)
            .env("OTERYN_ORACLE_DEPLOY_IMAGE", "1")
            .env(
                "OTERYN_ORACLE_FIRST_INSTALL",
                if first_install { "1" } else { "0" },
            );
        command
    }

    fn succeeds(&self, role: &str, first_install: bool) -> Result<(), Box<dyn std::error::Error>> {
        let output = self.command(role, first_install).output()?;
        assert_oracle_success(output);
        Ok(())
    }

    async fn ledger(&self) -> Result<Vec<(i64, bool, Vec<u8>, i64)>, sqlx::Error> {
        sqlx::query_as("SELECT version, success, checksum, execution_time FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&self.pool)
            .await
    }

    async fn cleanup(self) -> Result<(), sqlx::Error> {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await
    }
}

fn assert_oracle_success(output: std::process::Output) {
    assert!(
        output.status.success(),
        "Oracle command failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[tokio::test]
async fn oracle_first_install_resumes_after_sqlx_creates_its_ledger()
-> Result<(), Box<dyn std::error::Error>> {
    use sqlx::migrate::Migrate;

    let install = OracleInstall::new().await?;
    install
        .pool
        .acquire()
        .await?
        .ensure_migrations_table("_sqlx_migrations")
        .await?;
    assert!(install.ledger().await?.is_empty());

    sqlx::query("CREATE TABLE unrelated (id integer)")
        .execute(&install.pool)
        .await?;
    for role in ["check-signup-legal-upgrade", "migrate"] {
        assert!(!install.command(role, true).status()?.success());
    }
    assert!(install.ledger().await?.is_empty());
    sqlx::query("DROP TABLE unrelated")
        .execute(&install.pool)
        .await?;

    // The predecessor helper can still resume the ledger-only case.
    install.succeeds("check-signup-legal-upgrade", false)?;
    install.succeeds("migrate", false)?;
    assert_eq!(
        install.ledger().await?.len(),
        oteryn_db::MIGRATOR
            .iter()
            .filter(|m| !m.migration_type.is_down_migration())
            .count(),
    );
    install.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn oracle_first_install_replays_migration_without_legal_editions()
-> Result<(), Box<dyn std::error::Error>> {
    let install = OracleInstall::new().await?;
    install.succeeds("migrate", true)?;
    let committed = install.ledger().await?;
    assert!(!committed.is_empty());

    // The worker uses an application role with read access to the ledger.
    let reader = format!("signup_reader_{}", uuid::Uuid::now_v7().simple());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE ROLE {reader};
         GRANT USAGE ON SCHEMA {schema} TO {reader};
         GRANT SELECT ON _sqlx_migrations, accounts, page_legal_versions TO {reader};",
        schema = install.schema,
    )))
    .execute(&install.pool)
    .await?;
    let worker_url = format!("{}%20-crole%3D{reader}", install.url);
    let worker = install
        .command("check-signup-legal-upgrade", true)
        .env("OTERYN_DATABASE_URL", worker_url)
        .output()?;
    assert_oracle_success(worker);
    install.succeeds("migrate", true)?;
    assert_eq!(install.ledger().await?, committed);
    for (role, first_install) in [
        ("check-signup-legal", true),
        ("check-signup-legal-upgrade", false),
        ("migrate", false),
    ] {
        assert!(!install.command(role, first_install).status()?.success());
    }

    sqlx::query(
        "INSERT INTO accounts(email,password_hash,locale) VALUES ('installed@example.invalid','test','en')",
    )
    .execute(&install.pool)
    .await?;
    for role in ["check-signup-legal-upgrade", "migrate"] {
        assert!(!install.command(role, true).status()?.success());
    }
    assert_eq!(install.ledger().await?, committed);
    sqlx::query("DELETE FROM accounts")
        .execute(&install.pool)
        .await?;

    // Replaying an exact target cannot authorize a dirty ledger, a modified
    // checksum, or a release with a pending migration.
    for sql in [
        "UPDATE _sqlx_migrations SET success=false WHERE version=(SELECT max(version) FROM _sqlx_migrations)",
        "UPDATE _sqlx_migrations SET success=true, checksum='' WHERE version=(SELECT max(version) FROM _sqlx_migrations)",
        "DELETE FROM _sqlx_migrations WHERE version=(SELECT max(version) FROM _sqlx_migrations)",
    ] {
        sqlx::query(sql).execute(&install.pool).await?;
        let before = install.ledger().await?;
        for role in ["check-signup-legal-upgrade", "migrate"] {
            assert!(!install.command(role, true).status()?.success());
        }
        assert_eq!(install.ledger().await?, before);
    }
    let admin = install.admin.clone();
    install.cleanup().await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP ROLE {reader}")))
        .execute(&admin)
        .await?;
    Ok(())
}

#[tokio::test]
async fn oracle_first_install_restored_prefix_rolls_back_and_retries()
-> Result<(), Box<dyn std::error::Error>> {
    let install = OracleInstall::new().await?;
    oteryn_db::MIGRATOR
        .run_to(20261105220203, &install.pool)
        .await?;
    let prefix = install.ledger().await?;

    sqlx::query(
        "INSERT INTO accounts(email,password_hash,locale) VALUES ('older@example.invalid','test','pl')",
    )
    .execute(&install.pool)
    .await?;
    for role in ["check-signup-legal-upgrade", "migrate"] {
        assert!(!install.command(role, true).status()?.success());
    }
    assert_eq!(install.ledger().await?, prefix);
    sqlx::query("DELETE FROM accounts")
        .execute(&install.pool)
        .await?;

    // An installation interrupted on the predecessor binary can leave a
    // committed SQLx prefix. Force a failure after the legal tables are created.
    sqlx::query("CREATE TABLE wiki_guides (id integer)")
        .execute(&install.pool)
        .await?;
    install.succeeds("check-signup-legal-upgrade", true)?;
    let failed = install.command("migrate", true).output()?;
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stdout).contains("wiki_guides"));
    assert_eq!(install.ledger().await?, prefix);
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT to_regclass('pages') IS NULL")
            .fetch_one(&install.pool)
            .await?
    );

    sqlx::query("DROP TABLE wiki_guides")
        .execute(&install.pool)
        .await?;
    install.succeeds("migrate", true)?;
    assert!(install.ledger().await?.starts_with(&prefix));
    install.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn oracle_first_install_concurrent_migrations_confirm_one_result()
-> Result<(), Box<dyn std::error::Error>> {
    use sqlx::migrate::Migrate;

    let install = OracleInstall::new().await?;
    install
        .pool
        .acquire()
        .await?
        .ensure_migrations_table("_sqlx_migrations")
        .await?;
    let mut first = install.command("migrate", true);
    let mut second = install.command("migrate", true);
    let first = first
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let second = second
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    assert_oracle_success(first.wait_with_output()?);
    assert_oracle_success(second.wait_with_output()?);
    let committed = install.ledger().await?;
    assert_eq!(
        committed.len(),
        oteryn_db::MIGRATOR
            .iter()
            .filter(|m| !m.migration_type.is_down_migration())
            .count(),
    );
    install.cleanup().await?;
    Ok(())
}
