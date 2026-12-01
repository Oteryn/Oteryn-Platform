use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

static SERVER_LOCK: Mutex<()> = Mutex::new(());

pub(super) const STAFF_HOST: &str = "staff.example.test";
pub(super) const PUBLIC_ORIGIN_CASES: [(bool, &str, bool); 3] = [
    (true, "http://staff.example.test:80", true),
    (true, "http://staff.example.test:443", false),
    (false, "http://staff.example.test:443", true),
];

pub(super) struct Server {
    child: Child,
    _lock: MutexGuard<'static, ()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(super) fn get(port: u16, host: &str, path: &str) -> Option<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    Some(response)
}

pub(super) fn start_server(
    admin_panel: bool,
    admin_host: &str,
    public_origin: Option<&str>,
    database_url: &str,
) -> Result<(Server, u16), Box<dyn std::error::Error>> {
    // Requests to another test server can claim the port before this child binds it.
    let lock = SERVER_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
    let local_origin = format!("http://127.0.0.1:{port}");
    let mut command = Command::new(env!("CARGO_BIN_EXE_oteryn-portal"));
    command.env_clear();
    if admin_panel {
        command
            .env(
                "OTERYN_NOTIFY_UNSUBSCRIBE_KEY",
                "portal-startup-test-key-0123456789",
            )
            .env(
                "OTERYN_NOTIFY_UNSUBSCRIBE_URL",
                format!("https://{admin_host}/en/unsubscribe"),
            );
    }
    let mut server = Server {
        child: command
            .arg("serve")
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("OTERYN_ENV", "testing")
            .env("OTERYN_BIND", format!("127.0.0.1:{port}"))
            .env(
                "OTERYN_PUBLIC_ORIGIN",
                public_origin.unwrap_or(&local_origin),
            )
            .env("OTERYN_ADMIN_PANEL", admin_panel.to_string())
            .env("OTERYN_ADMIN_HOST", admin_host)
            .env("OTERYN_DATABASE_URL", database_url)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
        _lock: lock,
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    let health = loop {
        if let Some(status) = server.child.try_wait()? {
            let mut stderr = String::new();
            if let Some(mut pipe) = server.child.stderr.take() {
                pipe.read_to_string(&mut stderr)?;
            }
            return Err(format!("server exited early ({status}): {stderr}").into());
        }
        if let Some(response) = get(port, "127.0.0.1", "/healthz") {
            break response;
        }
        if Instant::now() > deadline {
            return Err("server did not answer /healthz within 30 s".into());
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");
    Ok((server, port))
}
