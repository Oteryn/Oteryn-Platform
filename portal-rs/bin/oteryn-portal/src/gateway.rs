//! Gateway role starts without loading portal configuration or a database pool.
use axum::{Router, http::StatusCode, routing::get};
use oteryn_gateway::issuer::IssuerClient;
use std::{
    io,
    net::{Ipv4Addr, SocketAddrV4},
    time::Duration,
};

const RELEASE_PATH: &str = "/release/health";
const LOGIN_STATE: &str = "x-native-login";
const RELEASE_BUDGET: Duration = Duration::from_secs(2);

pub(crate) fn release_address() -> io::Result<SocketAddrV4> {
    let port = match std::env::var("GATEWAY_RELEASE_PORT") {
        Err(std::env::VarError::NotPresent) => 8082,
        Ok(raw) => raw
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid GATEWAY_RELEASE_PORT")
            })?,
        Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidInput, error)),
    };
    Ok(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
}

pub async fn check_release() -> io::Result<bool> {
    let address = release_address()?;
    Ok(tokio::time::timeout(RELEASE_BUDGET, async {
        let stream = tokio::net::TcpStream::connect(address).await?;
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream)).await?;
        let request = hyper::Request::builder()
            .uri(RELEASE_PATH)
            .header("host", "localhost")
            .body(axum::body::Body::empty())?;
        let mut transport = tokio::task::JoinSet::new();
        transport.spawn(connection);
        let response = sender.send_request(request).await?;
        if response
            .headers()
            .get(LOGIN_STATE)
            .is_some_and(|value| value == "disabled")
        {
            println!("native login disabled");
        }
        Ok::<_, Box<dyn std::error::Error>>(response.status() == StatusCode::OK)
    })
    .await
    .is_ok_and(|result| matches!(result, Ok(true))))
}

pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let config = oteryn_gateway::config::Config::from_env()?;
    let issuer = IssuerClient::from_config(&config)?;
    let (enabled, protocol3) = (config.enabled, config.protocol3);
    let release_issuer = issuer.clone();
    let release = Router::new().route(
        RELEASE_PATH,
        get(move || async move {
            let ready = crate::readiness::gateway(&release_issuer, enabled, protocol3).await;
            let (status, state) = match (enabled, ready) {
                (false, _) => (StatusCode::OK, "disabled"),
                (true, true) => (StatusCode::OK, "ready"),
                (true, false) => (StatusCode::SERVICE_UNAVAILABLE, "failed"),
            };
            (
                status,
                [(LOGIN_STATE, state), ("cache-control", "no-store")],
            )
        }),
    );
    let app = oteryn_gateway::router_with_proxies(
        issuer,
        oteryn_gateway::Options {
            enabled: config.enabled,
            protocol3: config.protocol3,
            version: config.version,
        },
        config.trusted_proxies,
    );
    #[cfg(test)]
    crate::record_route_registrations("gateway", &app)?;
    let shutdown = crate::shutdown_signal()?;
    let listener = tokio::net::TcpListener::bind(&config.listen).await?;
    let release_listener = tokio::net::TcpListener::bind(release_address()?).await?;
    tracing::info!(
        bind = config.listen,
        native_login_enabled = config.enabled,
        native_protocol3_enabled = config.protocol3,
        "gateway serving"
    );
    let (stop, receiver) = tokio::sync::watch::channel(());
    let listeners = async {
        tokio::try_join!(
            oteryn_gateway::serve_until(listener, app, crate::drain::stopped(receiver.clone())),
            oteryn_gateway::serve_until(release_listener, release, crate::drain::stopped(receiver)),
        )
    };
    tokio::pin!(listeners);
    tokio::select! {
        result = &mut listeners => { result?; }
        () = shutdown => {
            drop(stop);
            listeners.await?;
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn gateway_role_stops_both_ports_on_container_signals()
-> Result<(), Box<dyn std::error::Error>> {
    use rustix::process::{Pid, Signal, kill_process};
    use std::net::{TcpListener, TcpStream};
    const CHILD: &str = "PORTAL_TEST_GATEWAY_DRAIN";
    if std::env::var_os(CHILD).is_some() {
        assert_eq!(
            crate::check_config::command(&["gateway".into()]),
            std::process::ExitCode::SUCCESS
        );
        return run().await;
    }
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), b"synthetic-test-credential")?;
    for signal in [Signal::TERM, Signal::INT] {
        let public = TcpListener::bind("127.0.0.1:0")?;
        let private = TcpListener::bind("127.0.0.1:0")?;
        let addresses = [public.local_addr()?, private.local_addr()?];
        drop((public, private));
        let mut child = std::process::Command::new(std::env::current_exe()?)
            .env_clear()
            .args([
                "--exact",
                "gateway::gateway_role_stops_both_ports_on_container_signals",
            ])
            .env(CHILD, "1")
            .env("GATEWAY_LISTEN_ADDR", addresses[0].to_string())
            .env("GATEWAY_RELEASE_PORT", addresses[1].port().to_string())
            .env("OTERYN_PLATFORM_BASE_URL", "http://127.0.0.1:1")
            .env("OTERYN_PLATFORM_SERVICE_TOKEN_FILE", file.path())
            .spawn()?;
        let result = tokio::time::timeout(Duration::from_secs(8), async {
            while !addresses.iter().all(|a| TcpStream::connect(a).is_ok()) {
                if child.try_wait()?.is_some() {
                    return Err(io::Error::other("gateway exited before binding"));
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            kill_process(Pid::from_child(&child), signal)?;
            loop {
                if let Some(status) = child.try_wait()? {
                    return Ok::<_, io::Error>(status.success());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        if !matches!(result, Ok(Ok(true))) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("gateway did not drain".into());
        }
        assert!(addresses.iter().all(|a| TcpStream::connect(a).is_err()));
    }
    Ok(())
}
