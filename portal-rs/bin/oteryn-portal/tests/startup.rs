//! Starts the real binary with the admin panel disabled and checks that it serves.
//! Router assembly happens at startup, so an overlapping route between two
//! modules only shows up as a panic here, not in per-crate tests.
//! Checks requiring PostgreSQL live in the `startup_postgres` target.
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
