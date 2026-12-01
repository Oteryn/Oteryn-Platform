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
    Command::new(env!("CARGO_BIN_EXE_oteryn-portal"))
        .env_clear()
        .env("OTERYN_ENV", "testing")
        .env("OTERYN_DATABASE_URL", url)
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

fn get(address: SocketAddr, path: &str, headers: &str) -> std::io::Result<String> {
    exchange(address, "GET", path, headers)
}

fn exchange(
    address: SocketAddr,
    method: &str,
    path: &str,
    headers: &str,
) -> std::io::Result<String> {
    let mut connection = TcpStream::connect_timeout(&address, Duration::from_secs(2))?;
    connection.set_read_timeout(Some(Duration::from_secs(3)))?;
    write!(
        connection,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n{headers}\r\n"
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
    use axum::{Router, http::StatusCode, routing::get};
    use std::sync::{
        Arc,
        atomic::{AtomicU16, Ordering},
    };
    use tokio::net::TcpListener;

    let state = Arc::new(AtomicU16::new(200));
    let issuer = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route(
            "/release/health",
            get({
                let state = state.clone();
                move || async move {
                    let status = state.load(Ordering::Relaxed);
                    if status == 0 {
                        std::future::pending::<()>().await;
                    }
                    StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async { axum::serve(listener, issuer).await });

    let token = tempfile::NamedTempFile::new()?;
    std::fs::write(token.path(), "synthetic-test-token")?;
    let check = |url: &str, flags: &[(&str, &str)]| {
        Command::new(env!("CARGO_BIN_EXE_oteryn-portal"))
            .env_clear()
            .env("OTERYN_ENV", "testing")
            .env("OTERYN_PLATFORM_BASE_URL", url)
            .env("OTERYN_PLATFORM_SERVICE_TOKEN_FILE", token.path())
            .env("GATEWAY_REQUEST_TIMEOUT", "120ms")
            .envs(flags.iter().copied())
            .args(["check-readiness", "gateway"])
            .output()
    };
    let enabled = [("GATEWAY_NATIVE_LOGIN_ENABLED", "true")];
    assert!(check(&base, &enabled)?.status.success());
    assert!(
        !check(
            &base,
            &[enabled[0], ("GATEWAY_NATIVE_PROTOCOL3_ENABLED", "true")]
        )?
        .status
        .success()
    );
    state.store(503, Ordering::Relaxed);
    assert!(!check(&base, &enabled)?.status.success());
    assert!(check(&base, &[])?.status.success());
    state.store(0, Ordering::Relaxed);
    let start = Instant::now();
    assert!(!check(&base, &enabled)?.status.success());
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(!check("http://example.invalid", &enabled)?.status.success());
    server.abort();
    Ok(())
}

#[tokio::test]
async fn disabled_admissions_keep_serve_available_with_stale_settings()
-> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let occupied = TcpListener::bind("127.0.0.1:0")?;
    let free = TcpListener::bind("127.0.0.1:0")?;
    let occupied_address = occupied.local_addr()?;
    let free_address = free.local_addr()?;
    drop(free);
    let dir = tempfile::tempdir()?;
    let missing = dir.path().join("missing");
    for issuer in [free_address, occupied_address] {
        let public = TcpListener::bind("127.0.0.1:0")?;
        let address = public.local_addr()?;
        drop(public);
        let mut serve = Role(
            Command::new(env!("CARGO_BIN_EXE_oteryn-portal"))
                .env_clear()
                .env("OTERYN_ENV", "testing")
                .env("OTERYN_DATABASE_URL", &url)
                .env("OTERYN_BIND", address.to_string())
                .env("OTERYN_PUBLIC_ORIGIN", format!("http://{address}"))
                .env("PORTAL_NATIVE_ADMISSION_BIND", issuer.to_string())
                .env("PORTAL_NATIVE_ADMISSIONS_ENABLED", "false")
                .env("PORTAL_NATIVE_ADMISSION_GRANTS_ENABLED", "true")
                .env("PORTAL_NATIVE_PROTOCOL3_ENABLED", "true")
                .env("PORTAL_NATIVE_RECOVERY_ENABLED", "true")
                .env("PORTAL_GATEWAY_TOKEN_SHA256_FILE", &missing)
                .env("PORTAL_GATEWAY_PREVIOUS_TOKEN_SHA256_FILE", &missing)
                .env(
                    "PORTAL_NATIVE_ADMISSION_KEY_CUSTODY_FILE",
                    dir.path().join("custody"),
                )
                .env("PORTAL_NATIVE_ADMISSION_KEY_WRAPPING_KEY_FILE", &missing)
                .env("GAME_AUTH_NATIVE_EVIDENCE_HIGH_WATER_DIRECTORY", dir.path())
                .env("PORTAL_NATIVE_ADMISSION_CLOCK_UNCERTAINTY_SECONDS", "1")
                .arg("serve")
                .stdout(Stdio::null())
                .spawn()?,
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(status) = serve.0.try_wait()? {
                    return Err(format!("serve stopped: {status}").into());
                }
                if get(address, "/healthz", "")
                    .is_ok_and(|response| response.starts_with("HTTP/1.1 200"))
                {
                    return Ok::<_, Box<dyn std::error::Error>>(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await??;
        for path in [
            "/internal/v1/game-auth/native-admissions",
            "/internal/v1/game-auth/native-recoveries",
            "/internal/v1/game-auth/native-recoveries/revoke",
        ] {
            assert!(
                exchange(address, "POST", path, "Content-Length: 0\r\n")?
                    .starts_with("HTTP/1.1 404")
            );
            if issuer == free_address {
                let refusal = exchange(issuer, "POST", path, "Content-Length: 0\r\n")?;
                assert!(refusal.starts_with("HTTP/1.1 503"), "{refusal}");
                assert!(
                    refusal.ends_with(r#"{"error":"service_unavailable"}"#),
                    "{refusal}"
                );
            }
        }
        if issuer == free_address {
            assert!(get(issuer, "/health", "")?.starts_with("HTTP/1.1 200"));
            assert!(get(issuer, "/release/health", "")?.starts_with("HTTP/1.1 404"));
            assert!(get(issuer, "/release-protocol3/health", "")?.starts_with("HTTP/1.1 404"));
        }
    }
    Ok(())
}
