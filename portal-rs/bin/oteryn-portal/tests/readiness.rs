use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

struct Role(Child);

impl Drop for Role {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn portal(url: &str, args: &[&str]) -> std::io::Result<Output> {
    portal_with_env(url, args, &[])
}

fn portal_with_env(url: &str, args: &[&str], env: &[(&str, &str)]) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_oteryn-portal"))
        .env_clear()
        .env("OTERYN_ENV", "testing")
        .env("OTERYN_DATABASE_URL", url)
        .envs(env.iter().copied())
        .args(args)
        .output()
}

#[tokio::test]
async fn release_readiness_checks_live_schema_and_completed_worker_progress()
-> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let admin = oteryn_db::lazy_pool(&url)?;
    let schema = format!("release_ready_{}", uuid::Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let separator = if url.contains('?') { '&' } else { '?' };
    let url = format!("{url}{separator}options=-csearch_path%3D{schema}");
    let db = oteryn_db::lazy_pool(&url)?;
    let result = check_schema_and_worker(&url, &db).await;
    db.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    result
}

async fn check_schema_and_worker(
    url: &str,
    db: &sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let serve = ["check-readiness", "serve"];
    assert!(!portal(url, &serve)?.status.success());
    oteryn_db::migrate(db).await?;
    let status = portal(url, &serve)?;
    assert!(status.status.success(), "{status:?}");
    check_signup_delivery(url)?;

    let started: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(db)
        .await?;
    let started = started.format(&Rfc3339)?;
    let worker = ["check-readiness", "worker", &started];
    assert!(!portal(url, &worker)?.status.success());
    sqlx::query("INSERT INTO portal_worker_heartbeat VALUES (true, clock_timestamp() - interval '1 second')")
        .execute(db).await?;
    assert!(!portal(url, &worker)?.status.success());
    assert!(
        !portal(url, &["check-readiness", "worker", "invalid"])?
            .status
            .success()
    );

    let mut process = Role(
        Command::new(env!("CARGO_BIN_EXE_oteryn-portal"))
            .env_clear()
            .env("OTERYN_ENV", "testing")
            .env("OTERYN_DATABASE_URL", url)
            .arg("worker")
            .stdout(Stdio::null())
            .spawn()?,
    );
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if portal(url, &worker)?.status.success() {
                break Ok::<_, Box<dyn std::error::Error>>(());
            }
            if let Some(status) = process.0.try_wait()? {
                return Err(format!("worker stopped: {status}").into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;
    drop(process);

    check_monitoring_routes(url, db).await?;
    assert!(!portal(url, &worker)?.status.success());

    let mut locked_worker = db.begin().await?;
    sqlx::query("LOCK TABLE portal_worker_heartbeat IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *locked_worker)
        .await?;
    let start = Instant::now();
    assert!(!portal(url, &worker)?.status.success());
    assert!(start.elapsed() < Duration::from_secs(5));
    locked_worker.rollback().await?;

    let mut lock = db.begin().await?;
    sqlx::query("LOCK TABLE outbox IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await?;
    let start = Instant::now();
    assert!(!portal(url, &serve)?.status.success());
    assert!(start.elapsed() < Duration::from_secs(5));
    lock.rollback().await?;

    let migration: (i64, Vec<u8>) = sqlx::query_as(
        "UPDATE _sqlx_migrations SET success=false WHERE version=(SELECT min(version) FROM _sqlx_migrations)
         RETURNING version, checksum",
    ).fetch_one(db).await?;
    assert!(!portal(url, &serve)?.status.success());
    sqlx::query(
        "UPDATE _sqlx_migrations SET success=true, checksum=decode('00','hex') WHERE version=$1",
    )
    .bind(migration.0)
    .execute(db)
    .await?;
    assert!(!portal(url, &serve)?.status.success());
    sqlx::query("UPDATE _sqlx_migrations SET checksum=$2 WHERE version=$1")
        .bind(migration.0)
        .bind(migration.1)
        .execute(db)
        .await?;
    assert!(portal(url, &serve)?.status.success());

    sqlx::query("ALTER TABLE web_sessions RENAME TO missing_web_sessions")
        .execute(db)
        .await?;
    assert!(!portal(url, &serve)?.status.success());
    Ok(())
}

fn check_signup_delivery(url: &str) -> std::io::Result<()> {
    let signup = ["check-readiness", "serve", "--require-signup"];
    let unconfigured = portal(url, &signup)?;
    assert!(!unconfigured.status.success());
    assert!(
        String::from_utf8_lossy(&unconfigured.stderr)
            .contains("registration delivery is not configured")
    );
    let smtp = [
        ("OTERYN_SMTP_HOST", "smtp.example.test"),
        ("OTERYN_SMTP_USERNAME", "synthetic-user"),
        ("OTERYN_SMTP_PASSWORD", "synthetic-password"),
        ("OTERYN_MAIL_FROM", "signup@example.test"),
        ("OTERYN_PUBLIC_ORIGIN", "https://portal.example.test"),
    ];
    let ready = portal_with_env(url, &signup, &smtp)?;
    assert!(ready.status.success(), "{ready:?}");
    let mut invalid = smtp.to_vec();
    invalid.push(("OTERYN_SMTP_TLS_MODE", "plaintext"));
    let refusal = portal_with_env(url, &signup, &invalid)?;
    assert!(!refusal.status.success());
    assert!(
        String::from_utf8_lossy(&refusal.stderr)
            .contains("registration delivery is not configured")
    );
    Ok(())
}

fn get(address: SocketAddr, path: &str, headers: &str) -> std::io::Result<String> {
    let mut connection = TcpStream::connect_timeout(&address, Duration::from_secs(2))?;
    connection.set_read_timeout(Some(Duration::from_secs(3)))?;
    write!(
        connection,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n{headers}\r\n"
    )?;
    let mut response = String::new();
    connection.read_to_string(&mut response)?;
    Ok(response)
}

async fn check_monitoring_routes(
    url: &str,
    db: &sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let public = TcpListener::bind("127.0.0.1:0")?;
    let issuer = TcpListener::bind("127.0.0.1:0")?;
    let address = public.local_addr()?;
    let issuer_address = issuer.local_addr()?;
    drop((public, issuer));
    let mut serve = Role(
        Command::new(env!("CARGO_BIN_EXE_oteryn-portal"))
            .env_clear()
            .env("OTERYN_ENV", "testing")
            .env("OTERYN_DATABASE_URL", url)
            .env("OTERYN_BIND", address.to_string())
            .env("OTERYN_PUBLIC_ORIGIN", format!("http://{address}"))
            .env("PORTAL_NATIVE_ADMISSION_BIND", issuer_address.to_string())
            .env("OTERYN_METRICS_TOKEN", "synthetic-observer-token")
            .arg("serve")
            .stdout(Stdio::null())
            .spawn()?,
    );

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if get(address, "/healthz", "")
                .is_ok_and(|response| response.starts_with("HTTP/1.1 200"))
            {
                break Ok::<_, Box<dyn std::error::Error>>(());
            }
            if let Some(status) = serve.0.try_wait()? {
                return Err(format!("serve stopped: {status}").into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;

    assert!(get(address, "/release/worker", "")?.starts_with("HTTP/1.1 200"));
    assert!(get(address, "/metrics", "")?.starts_with("HTTP/1.1 404"));
    assert!(
        get(address, "/metrics", "Authorization: Bearer wrong\r\n")?.starts_with("HTTP/1.1 404")
    );
    let good = "Authorization: Bearer synthetic-observer-token\r\n";
    assert!(get(address, "/metrics", &format!("{good}{good}"))?.starts_with("HTTP/1.1 404"));
    let scrape = get(address, "/metrics", good)?;
    assert!(scrape.starts_with("HTTP/1.1 200"), "{scrape}");
    assert!(scrape.contains("portal_metrics_db_up 1"), "{scrape}");
    sqlx::query(
        "UPDATE portal_worker_heartbeat SET seen_at = clock_timestamp() - interval '61 seconds'",
    )
    .execute(db)
    .await?;
    assert!(get(address, "/release/worker", "")?.starts_with("HTTP/1.1 503"));
    assert!(get(address, "/healthz", "")?.starts_with("HTTP/1.1 200"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_gateway_uses_the_flagged_issuer_readiness_and_times_out()
-> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        Router,
        http::{HeaderMap, StatusCode, header},
        response::IntoResponse,
        routing::get,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicU16, Ordering},
    };
    use tokio::net::TcpListener;

    let state = Arc::new(AtomicU16::new(200));
    let rotated = Arc::new(AtomicBool::new(false));
    let issuer = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route(
            "/release/health",
            get({
                let state = state.clone();
                let rotated = rotated.clone();
                move |headers: HeaderMap| async move {
                    let expected = if rotated.load(Ordering::Relaxed) {
                        "Bearer different-valid-token"
                    } else {
                        "Bearer synthetic-test-token"
                    };
                    if headers
                        .get(header::AUTHORIZATION)
                        .and_then(|h| h.to_str().ok())
                        != Some(expected)
                    {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let status = state.load(Ordering::Relaxed);
                    if status == 0 {
                        std::future::pending::<()>().await;
                    }
                    if status == 302 {
                        return (StatusCode::FOUND, [(header::LOCATION, "/health")])
                            .into_response();
                    }
                    StatusCode::from_u16(status)
                        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
                        .into_response()
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async { axum::serve(listener, issuer).await });

    let token = tempfile::NamedTempFile::new()?;
    std::fs::write(token.path(), "synthetic-test-token")?;
    let public = std::net::TcpListener::bind("127.0.0.1:0")?;
    let release = std::net::TcpListener::bind("127.0.0.1:0")?;
    let address = public.local_addr()?;
    let release_address = release.local_addr()?;
    drop((public, release));
    let command = |url: &str, flags: &[(&str, &str)]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_oteryn-portal"));
        command
            .env_clear()
            .env("OTERYN_ENV", "testing")
            .env("OTERYN_PLATFORM_BASE_URL", url)
            .env("OTERYN_PLATFORM_SERVICE_TOKEN_FILE", token.path())
            .env("GATEWAY_LISTEN_ADDR", address.to_string())
            .env("GATEWAY_RELEASE_PORT", release_address.port().to_string())
            .env("GATEWAY_REQUEST_TIMEOUT", "120ms")
            .envs(flags.iter().copied());
        command
    };
    let start = |flags: &[(&str, &str)]| {
        command(&base, flags)
            .arg("gateway")
            .stdout(Stdio::null())
            .spawn()
            .map(Role)
    };
    let enabled = [("GATEWAY_NATIVE_LOGIN_ENABLED", "true")];
    let check = || {
        command(&base, &enabled)
            .args(["check-readiness", "gateway"])
            .output()
    };
    assert!(
        !command("http://example.invalid", &enabled)
            .arg("gateway")
            .output()?
            .status
            .success()
    );
    let mut gateway = start(&enabled)?;
    wait_for_gateway(&mut gateway, address).await?;
    assert!(check()?.status.success());
    assert!(self::get(address, "/release/health", "")?.starts_with("HTTP/1.1 404"));

    std::fs::write(token.path(), "different-valid-token")?;
    rotated.store(true, Ordering::Relaxed);
    assert!(
        !check()?.status.success(),
        "the issuer now refuses the serving credential"
    );
    rotated.store(false, Ordering::Relaxed);
    assert!(
        check()?.status.success(),
        "the serving client still holds the accepted credential"
    );
    rotated.store(true, Ordering::Relaxed);
    drop(gateway);
    let mut gateway = start(&enabled)?;
    wait_for_gateway(&mut gateway, address).await?;
    assert!(
        check()?.status.success(),
        "restart loads the new credential"
    );

    std::fs::write(token.path(), "synthetic-test-token")?;
    rotated.store(false, Ordering::Relaxed);
    assert!(
        !check()?.status.success(),
        "the running service still holds the retired credential"
    );
    drop(gateway);

    let mut protocol3 = start(&[enabled[0], ("GATEWAY_NATIVE_PROTOCOL3_ENABLED", "true")])?;
    wait_for_gateway(&mut protocol3, address).await?;
    assert!(!check()?.status.success());
    drop(protocol3);

    state.store(503, Ordering::Relaxed);
    let mut disabled = start(&[])?;
    wait_for_gateway(&mut disabled, address).await?;
    assert!(check()?.status.success());
    drop(disabled);

    let mut gateway = start(&enabled)?;
    wait_for_gateway(&mut gateway, address).await?;
    assert!(!check()?.status.success());
    state.store(302, Ordering::Relaxed);
    assert!(!check()?.status.success());
    state.store(0, Ordering::Relaxed);
    let start = Instant::now();
    assert!(!check()?.status.success());
    assert!(start.elapsed() < Duration::from_secs(2));
    drop(gateway);
    assert!(!check()?.status.success());
    server.abort();
    Ok(())
}

async fn wait_for_gateway(gateway: &mut Role, address: SocketAddr) -> std::io::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if get(address, "/health", "")
                .is_ok_and(|response| response.starts_with("HTTP/1.1 200"))
            {
                return Ok(());
            }
            if let Some(status) = gateway.0.try_wait()? {
                return Err(std::io::Error::other(format!("gateway stopped: {status}")));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_sigterm_drains_an_in_flight_login() -> Result<(), Box<dyn std::error::Error>> {
    use axum::{Router, http::StatusCode, routing::post};
    use std::sync::Arc;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::Notify,
        time::{sleep, timeout},
    };

    let example = include_str!("../../../crates/gateway/tests/fixtures/go_vectors.jsonl")
        .lines()
        .map(serde_json::from_str::<serde_json::Value>)
        .find_map(|line| {
            let line = line.ok()?;
            (line["kind"] == "success" && line["valid"] == true).then_some(line)
        })
        .ok_or("missing successful native login vector")?;
    let request = serde_json::to_string(&example["request"])?;
    let reply = example["input"]
        .as_str()
        .ok_or("missing issuer reply")?
        .to_owned();
    let entered = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let app = Router::new().route(
        oteryn_gateway::issuer::ISSUER_PATH,
        post({
            let entered = entered.clone();
            let resume = resume.clone();
            move || async move {
                entered.notify_one();
                resume.notified().await;
                (StatusCode::OK, reply)
            }
        }),
    );
    let issuer = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", issuer.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(issuer, app).await });

    let reserved = TcpListener::bind("127.0.0.1:0")?;
    let release = TcpListener::bind("127.0.0.1:0")?;
    let address = reserved.local_addr()?;
    let release_port = release.local_addr()?.port();
    let token = tempfile::NamedTempFile::new()?;
    std::fs::write(token.path(), "synthetic-test-token")?;
    drop((reserved, release));
    let mut gateway = Role(
        Command::new(env!("CARGO_BIN_EXE_oteryn-portal"))
            .env_clear()
            .env("OTERYN_ENV", "testing")
            .env("GATEWAY_LISTEN_ADDR", address.to_string())
            .env("GATEWAY_RELEASE_PORT", release_port.to_string())
            .env("GATEWAY_NATIVE_LOGIN_ENABLED", "true")
            .env("OTERYN_PLATFORM_BASE_URL", base)
            .env("OTERYN_PLATFORM_SERVICE_TOKEN_FILE", token.path())
            .arg("gateway")
            .stdout(Stdio::null())
            .spawn()?,
    );
    let mut client = timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(client) = tokio::net::TcpStream::connect(address).await {
                break client;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    client
        .write_all(
            format!(
                "POST /v1/login HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{request}",
                request.len()
            )
            .as_bytes(),
        )
        .await?;
    timeout(Duration::from_secs(2), entered.notified()).await?;
    assert!(
        Command::new("kill")
            .args(["-TERM", &gateway.0.id().to_string()])
            .status()?
            .success()
    );
    timeout(Duration::from_secs(2), async {
        while tokio::net::TcpStream::connect(address).await.is_ok() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    resume.notify_one();

    let mut response = Vec::new();
    timeout(Duration::from_secs(2), client.read_to_end(&mut response)).await??;
    assert!(response.starts_with(b"HTTP/1.1 200"), "{response:?}");
    let status = timeout(Duration::from_secs(2), async {
        loop {
            if let Some(status) = gateway.0.try_wait()? {
                break Ok::<_, std::io::Error>(status);
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    assert!(status.success(), "{status}");
    server.abort();
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn release_gateway_defaults_follow_each_public_listener()
-> Result<(), Box<dyn std::error::Error>> {
    // Use the harness's conflicting public port and keep a second gateway in
    // the same network namespace throughout the restart.
    let first = TcpListener::bind("127.0.0.1:8082")?;
    let second = TcpListener::bind("127.0.0.1:0")?;
    let addresses = [first.local_addr()?, second.local_addr()?];
    let token = tempfile::NamedTempFile::new()?;
    std::fs::write(token.path(), "synthetic-test-token")?;
    let upstream = TcpListener::bind("127.0.0.1:0")?;
    let base = format!("http://{}", upstream.local_addr()?);
    let command = |address: SocketAddr, enabled: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_oteryn-portal"));
        cmd.env_clear()
            .env("GATEWAY_LISTEN_ADDR", address.to_string())
            .env(
                "GATEWAY_NATIVE_LOGIN_ENABLED",
                if enabled { "true" } else { "false" },
            )
            .env("OTERYN_PLATFORM_BASE_URL", &base)
            .env("OTERYN_PLATFORM_SERVICE_TOKEN_FILE", token.path())
            .env("GATEWAY_REQUEST_TIMEOUT", "120ms");
        cmd
    };
    let start = |address, enabled| {
        command(address, enabled)
            .arg("gateway")
            .stdout(Stdio::null())
            .spawn()
            .map(Role)
    };
    let check = |address| {
        let child = command(address, false)
            .args(["check-readiness", "gateway"])
            .output()?;
        Ok::<_, std::io::Error>(child.status.success())
    };
    drop((first, second));

    let mut first = start(addresses[0], false)?;
    wait_for_gateway(&mut first, addresses[0]).await?;
    assert!(check(addresses[0])?);
    let mut second = start(addresses[1], true)?;
    wait_for_gateway(&mut second, addresses[1]).await?;
    assert!(
        !check(addresses[1])?,
        "the second gateway's issuer is unavailable"
    );
    assert!(check(addresses[0])?, "the disabled gateway needs no issuer");
    for address in addresses {
        assert!(get(address, "/release/health", "")?.starts_with("HTTP/1.1 404"));
    }
    let mut login = TcpStream::connect(addresses[0])?;
    login.set_read_timeout(Some(Duration::from_secs(2)))?;
    let body = r#"{"protocol_version":2}"#;
    write!(
        login,
        "POST /v1/login HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )?;
    let mut response = String::new();
    login.read_to_string(&mut response)?;
    assert!(response.starts_with("HTTP/1.1 400"));
    assert!(response.ends_with(concat!(r#"{"error":"invalid_request"}"#, "\n")));

    drop(second);
    let mut second = start(addresses[1], false)?;
    wait_for_gateway(&mut second, addresses[1]).await?;
    assert!(check(addresses[1])?);
    drop(first);
    assert!(!check(addresses[0])?);
    assert!(check(addresses[1])?);
    let invalid = command(SocketAddr::new(addresses[0].ip(), 0), false)
        .env("GATEWAY_RELEASE_PORT", "0")
        .arg("gateway")
        .output()?;
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stdout).contains("invalid GATEWAY_RELEASE_PORT"));
    Ok(())
}
