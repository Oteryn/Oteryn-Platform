//! Gateway role starts without loading portal configuration or a database pool.
use axum::{Router, http::StatusCode, routing::get};
use oteryn_gateway::issuer::IssuerClient;
use std::{
    io,
    net::{Ipv4Addr, SocketAddrV4},
    time::Duration,
};

const RELEASE_PATH: &str = "/release/health";
const RELEASE_BUDGET: Duration = Duration::from_secs(2);

fn release_address() -> io::Result<SocketAddrV4> {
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
        Ok::<_, Box<dyn std::error::Error>>(
            sender.send_request(request).await?.status() == StatusCode::OK,
        )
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
            let ready = !enabled
                || tokio::time::timeout(RELEASE_BUDGET, release_issuer.release_ready(protocol3))
                    .await
                    .unwrap_or(false);
            if ready {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            }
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
    let shutdown = crate::shutdown_signal()?;
    let listener = tokio::net::TcpListener::bind(&config.listen).await?;
    let release_listener = tokio::net::TcpListener::bind(release_address()?).await?;
    tracing::info!(
        bind = config.listen,
        native_login_enabled = config.enabled,
        native_protocol3_enabled = config.protocol3,
        "gateway serving"
    );
    tokio::select! {
        result = oteryn_gateway::serve_until(listener, app, shutdown) => result?,
        result = axum::serve(release_listener, release) => result?,
    }
    Ok(())
}
