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

enum ReleaseEndpoint {
    Tcp(SocketAddrV4),
    #[cfg(target_os = "linux")]
    Local(String),
}

impl ReleaseEndpoint {
    fn tcp_override() -> io::Result<Option<Self>> {
        match std::env::var("GATEWAY_RELEASE_PORT") {
            Err(std::env::VarError::NotPresent) => Ok(None),
            Ok(raw) => raw
                .parse::<u16>()
                .ok()
                .filter(|port| *port != 0)
                .map(|port| Some(Self::Tcp(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))))
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "invalid GATEWAY_RELEASE_PORT")
                }),
            Err(error) => Err(io::Error::new(io::ErrorKind::InvalidInput, error)),
        }
    }

    fn for_listener(listen: &str) -> Option<Self> {
        #[cfg(target_os = "linux")]
        if listen
            .rsplit_once(':')
            .and_then(|(_, port)| port.parse::<u16>().ok())
            .is_some_and(|port| port != 0)
        {
            use sha2::{Digest, Sha256};
            // Linux abstract sockets are private to the network namespace
            // and disappear when the gateway exits, even after a crash.
            return Some(Self::Local(format!(
                "\0oteryn-gateway-release-{:x}",
                Sha256::digest(listen.as_bytes()),
            )));
        }
        #[cfg(not(target_os = "linux"))]
        let _ = listen;
        None
    }

    async fn bind(self) -> io::Result<ReleaseListener> {
        match self {
            Self::Tcp(address) => Ok(ReleaseListener::Tcp(
                tokio::net::TcpListener::bind(address).await?,
            )),
            #[cfg(target_os = "linux")]
            Self::Local(name) => Ok(ReleaseListener::Local(tokio::net::UnixListener::bind(
                name,
            )?)),
        }
    }

    async fn check(self) -> Result<bool, Box<dyn std::error::Error>> {
        match self {
            Self::Tcp(address) => {
                check_stream(tokio::net::TcpStream::connect(address).await?).await
            }
            #[cfg(target_os = "linux")]
            Self::Local(name) => check_stream(tokio::net::UnixStream::connect(name).await?).await,
        }
    }
}

enum ReleaseListener {
    Tcp(tokio::net::TcpListener),
    #[cfg(target_os = "linux")]
    Local(tokio::net::UnixListener),
}

async fn serve_release(listener: Option<ReleaseListener>, app: Router) -> io::Result<()> {
    match listener {
        Some(ReleaseListener::Tcp(listener)) => axum::serve(listener, app).await,
        #[cfg(target_os = "linux")]
        Some(ReleaseListener::Local(listener)) => axum::serve(listener, app).await,
        None => std::future::pending().await,
    }
}

pub async fn check_release() -> Result<bool, Box<dyn std::error::Error>> {
    let endpoint = match ReleaseEndpoint::tcp_override()? {
        Some(endpoint) => Some(endpoint),
        None => ReleaseEndpoint::for_listener(&oteryn_gateway::config::Config::from_env()?.listen),
    };
    let Some(endpoint) = endpoint else {
        return Ok(false);
    };
    Ok(tokio::time::timeout(RELEASE_BUDGET, endpoint.check())
        .await
        .is_ok_and(|result| matches!(result, Ok(true))))
}

async fn check_stream(
    stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
) -> Result<bool, Box<dyn std::error::Error>> {
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream)).await?;
    let request = hyper::Request::builder()
        .uri(RELEASE_PATH)
        .header("host", "localhost")
        .body(axum::body::Body::empty())?;
    let mut transport = tokio::task::JoinSet::new();
    transport.spawn(connection);
    Ok(sender.send_request(request).await?.status() == StatusCode::OK)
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
    let release_listener = match ReleaseEndpoint::tcp_override()?
        .or_else(|| ReleaseEndpoint::for_listener(&config.listen))
    {
        Some(endpoint) => Some(endpoint.bind().await?),
        None => None,
    };
    tracing::info!(
        bind = config.listen,
        native_login_enabled = config.enabled,
        native_protocol3_enabled = config.protocol3,
        "gateway serving"
    );
    tokio::select! {
        result = oteryn_gateway::serve_until(listener, app, shutdown) => result?,
        result = serve_release(release_listener, release) => result?,
    }
    Ok(())
}
