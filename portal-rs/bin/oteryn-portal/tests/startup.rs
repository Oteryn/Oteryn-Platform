//! Starts the real binary and checks that the assembled router serves requests.
//! Router assembly happens at startup, so an overlapping route between two
//! modules only shows up as a panic here, not in per-crate tests.
//! Checks requiring PostgreSQL live in the `startup_postgres` target.

#[path = "support/startup_server.rs"]
mod server;

use server::{PUBLIC_ORIGIN_CASES, STAFF_HOST, get, start_server};
use std::process::Command;

const UNREACHABLE_DATABASE: &str = "postgres://startup-test@127.0.0.1:1/startup_test";

#[test]
fn serve_starts_and_answers_health_and_legacy_redirects() -> Result<(), Box<dyn std::error::Error>>
{
    // Pools are lazy; startup must not need a reachable database.
    let (_server, port) = start_server(false, "https://staff.example", None, UNREACHABLE_DATABASE)?;
    let legacy = get(port, "127.0.0.1", "/servers").ok_or("no response for /servers")?;
    assert!(legacy.starts_with("HTTP/1.1 301"), "{legacy}");
    assert!(
        legacy.to_ascii_lowercase().contains("location: /pl/worlds"),
        "{legacy}"
    );
    let unknown = get(port, "127.0.0.1", "/no-such-page").ok_or("no response")?;
    assert!(unknown.starts_with("HTTP/1.1 404"), "{unknown}");
    Ok(())
}

#[test]
fn serve_routes_http_public_origin_by_its_default_port() -> Result<(), Box<dyn std::error::Error>> {
    for (panel, origin, public) in PUBLIC_ORIGIN_CASES {
        let (_server, port) = start_server(panel, STAFF_HOST, Some(origin), UNREACHABLE_DATABASE)?;
        if !public {
            for path in ["/", "/en/", "/pl/"] {
                let response = get(port, STAFF_HOST, path)
                    .ok_or_else(|| format!("no response for {origin}{path}"))?;
                assert!(
                    response.starts_with("HTTP/1.1 303"),
                    "{origin}{path}: {response}"
                );
                assert!(
                    response
                        .to_ascii_lowercase()
                        .contains("location: /admin\r\n"),
                    "{origin}{path}: {response}"
                );
            }
        }
        let response = get(port, STAFF_HOST, "/healthz")
            .ok_or_else(|| format!("no response for {origin}/healthz"))?;
        let status = if public {
            "HTTP/1.1 200"
        } else {
            "HTTP/1.1 404"
        };
        assert!(response.starts_with(status), "{origin}: {response}");
        let response = get(port, STAFF_HOST, "/admin")
            .ok_or_else(|| format!("no response for {origin}/admin"))?;
        if panel {
            assert!(response.starts_with("HTTP/1.1 303"), "{origin}: {response}");
            assert!(
                response.to_ascii_lowercase().contains("location: /login?"),
                "{origin}: {response}"
            );
        } else {
            assert!(response.starts_with("HTTP/1.1 404"), "{origin}: {response}");
        }
    }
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
