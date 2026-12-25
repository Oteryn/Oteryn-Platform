//! Private mutual-TLS listener for `/internal/v1` and `/internal/v2` on the
//! `serve` role (plan §5.3).
//!
//! The route guards in `oteryn-internal-api` trust only a `VerifiedClient`
//! extension. This listener is the one adapter that inserts it on the main
//! router: after a TLS 1.3 handshake whose client certificate chains to the
//! configured CA. Ordinary routes use the leaf certificate's single DNS SAN.
//! Game ingress routes can instead prove a configured purpose-specific pin.
//! The public listener never inserts a verified identity, and no header can.
//!
//! Configuration (all four or none; a partial set refuses to start):
//! `OTERYN_INTERNAL_TLS_BIND`, `OTERYN_INTERNAL_TLS_CERT_FILE`,
//! `OTERYN_INTERNAL_TLS_KEY_FILE`, `OTERYN_INTERNAL_TLS_CLIENT_CA_FILE`.
//!
//! With `PORTAL_ADMIN_CONTROL_ENABLED`, it also inserts the admin-control
//! `VerifiedAgent` (ADR 0047): only when the leaf's single subject CN is
//! `oteryn-admin-agent/<agent_id>` and that configured agent's identity equals
//! the verified leaf's DNS SAN or SPKI SHA-256. ADM routes receive the matched
//! identity. Ordinary routes use their own transport proof.
use crate::game_ingress::{BAZAAR_PREFIX, GameIngress, Peer};
use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, Request},
    http::{Method, StatusCode, Version},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use oteryn_admin::control_http::{AgentIdentities, VerifiedAgent};
use oteryn_internal_api::guard::{Identity, VerifiedClient};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use sha2::{Digest, Sha256};
use std::{io::BufReader, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use tower::ServiceExt;
use x509_parser::prelude::{FromDer, GeneralName, X509Certificate};

const KEYS: [&str; 4] = [
    "OTERYN_INTERNAL_TLS_BIND",
    "OTERYN_INTERNAL_TLS_CERT_FILE",
    "OTERYN_INTERNAL_TLS_KEY_FILE",
    "OTERYN_INTERNAL_TLS_CLIENT_CA_FILE",
];
/// Path prefixes served here; v2 carries the game-public and character-service routes.
const PREFIXES: [&str; 2] = ["/internal/v1/", "/internal/v2/"];
const ADMIN_CONTROL_PREFIX: &str = "/internal/v1/admin-control/";
const MAX_CONNECTIONS: usize = 64;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(60);

/// Listener settings read from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub bind: SocketAddr,
    pub cert_file: PathBuf,
    pub key_file: PathBuf,
    pub client_ca_file: PathBuf,
}

impl Config {
    /// `Ok(None)` when no key is set; an error when only some are set or a
    /// value is invalid, so a half-configured deployment never starts silently.
    pub fn from_env() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    pub(crate) fn from_lookup(
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let values: Vec<Option<String>> = KEYS
            .iter()
            .map(|key| lookup(key).filter(|value| !value.trim().is_empty()))
            .collect();
        if values.iter().all(Option::is_none) {
            return Ok(None);
        }
        let mut present = Vec::with_capacity(KEYS.len());
        for (key, value) in KEYS.iter().zip(values) {
            present
                .push(value.ok_or_else(|| format!("missing internal TLS configuration: {key}"))?);
        }
        let bind = present[0]
            .parse()
            .map_err(|_| "OTERYN_INTERNAL_TLS_BIND must be an address:port")?;
        Ok(Some(Self {
            bind,
            cert_file: PathBuf::from(&present[1]),
            key_file: PathBuf::from(&present[2]),
            client_ca_file: PathBuf::from(&present[3]),
        }))
    }

    /// TLS 1.3 only, client certificate required and chained to the CA, ALPN http/1.1.
    pub fn server_config(&self) -> Result<rustls::ServerConfig, Box<dyn std::error::Error>> {
        let key = PrivateKeyDer::from_pem_reader(oteryn_core::secret_file::open(
            KEYS[2],
            &self.key_file,
        )?)
        .map_err(|_| "invalid PEM in OTERYN_INTERNAL_TLS_KEY_FILE")?;
        let mut roots = rustls::RootCertStore::empty();
        for certificate in certificates(&self.client_ca_file)? {
            roots.add(certificate)?;
        }
        let chain = certificates(&self.cert_file)?;
        server_config(roots, chain, key)
    }
}

pub(crate) fn server_config(
    roots: rustls::RootCertStore,
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<rustls::ServerConfig, Box<dyn std::error::Error>> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
        Arc::new(roots),
        provider.clone(),
    )
    .build()?;
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_single_cert(chain, key)?;
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(tls)
}

fn certificates(
    path: &PathBuf,
) -> Result<Vec<CertificateDer<'static>>, Box<dyn std::error::Error>> {
    let mut reader = BufReader::new(std::fs::File::open(path)?);
    let certs = CertificateDer::pem_reader_iter(&mut reader).collect::<Result<Vec<_>, _>>()?;
    if certs.is_empty() {
        return Err(format!("no certificate in {}", path.display()).into());
    }
    Ok(certs)
}

/// Identity of a verified leaf certificate: its sole, valid DNS SAN.
pub fn identity(der: &[u8]) -> Option<Identity> {
    let certificate = parse_leaf(der)?;
    let names = certificate.subject_alternative_name().ok()??;
    let mut dns = names
        .value
        .general_names
        .iter()
        .filter_map(|name| match name {
            GeneralName::DNSName(name) => Some(*name),
            _ => None,
        });
    let first = dns.next()?;
    if dns.next().is_some() {
        return None;
    }
    Identity::dns_san(first).ok()
}

fn parse_leaf(der: &[u8]) -> Option<X509Certificate<'_>> {
    let (rest, certificate) = X509Certificate::from_der(der).ok()?;
    rest.is_empty().then_some(certificate)
}

/// The CN selects a single configured agent, whose binding must match a
/// transport identity derived from this same verified leaf.
fn admin_peer(
    agents: &AgentIdentities,
    leaf: &[u8],
    san: Option<&Identity>,
) -> Option<(VerifiedAgent, VerifiedClient)> {
    let certificate = parse_leaf(leaf)?;
    let mut names = certificate.subject().iter_common_name();
    let cn = names.next()?.as_str().ok()?;
    if names.next().is_some() {
        return None;
    }
    let pin = Identity::spki_sha256(Sha256::digest(certificate.public_key().raw).into());
    [san.cloned(), Some(pin)]
        .into_iter()
        .flatten()
        .find_map(|identity| {
            let agent = agents.verify(cn, &identity)?;
            Some((agent, VerifiedClient::from_verified_tls13_http11(identity)))
        })
}

fn admin_control_path(path: &str) -> bool {
    path.strip_prefix(ADMIN_CONTROL_PREFIX)
        .is_some_and(|endpoint| !endpoint.is_empty() && !endpoint.contains('/'))
}

/// These namespaces must answer even a CA-verified leaf with no usable DNS
/// SAN. Bazaar uses its pin or the disabled fallback, and Store's guard
/// produces the contractual refusal without a VerifiedClient.
fn permits_missing_san<B>(request: &axum::http::Request<B>) -> bool {
    request.method() == Method::POST
        && [
            BAZAAR_PREFIX,
            "/internal/v1/products-entitlements/store/",
            "/internal/v2/products-entitlements/store/",
        ]
        .iter()
        .any(|prefix| request.uri().path().starts_with(prefix))
}

/// Bind and serve `app` on the private listener; `None` when not configured.
pub async fn start(
    app: Router,
    game: GameIngress,
    config: Option<Config>,
    stop: crate::drain::Stop,
) -> Result<Option<tokio::task::JoinHandle<()>>, Box<dyn std::error::Error>> {
    let Some(config) = config else {
        if game.is_configured() {
            return Err("Game ingress requires the internal mTLS configuration".into());
        }
        return Ok(None);
    };
    let tls = config.server_config()?;
    // Admin agents connect only to the container that serves the staff panel.
    let agents = if oteryn_admin::web::PanelConfig::configured()?.admin_panel {
        AgentIdentities::configured()?.map(Arc::new)
    } else {
        None
    };
    let listener = tokio::net::TcpListener::bind(config.bind).await?;
    tracing::info!(bind = %config.bind, "internal mTLS listener");
    Ok(Some(tokio::spawn(serve_until(
        listener, tls, app, agents, game, stop,
    ))))
}

/// Accept loop. Verified certificates are mapped to an identity per route.
/// `agents` is `None` while admin control is disabled.
#[cfg(test)]
pub async fn serve(
    listener: tokio::net::TcpListener,
    tls: rustls::ServerConfig,
    app: Router,
    agents: Option<Arc<AgentIdentities>>,
    game: GameIngress,
) {
    let (_stop, receiver) = tokio::sync::watch::channel(());
    serve_until(listener, tls, app, agents, game, receiver).await;
}

async fn serve_until(
    listener: tokio::net::TcpListener,
    tls: rustls::ServerConfig,
    app: Router,
    agents: Option<Arc<AgentIdentities>>,
    game: GameIngress,
    mut stop: crate::drain::Stop,
) {
    let mut connections = tokio::task::JoinSet::new();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    let game = Arc::new(game);
    loop {
        let accepted = tokio::select! {
            biased;
            _ = stop.changed() => break,
            _ = connections.join_next(), if !connections.is_empty() => continue,
            result = oteryn_gameauth::accept::accept_with_retry(
            || listener.accept(),
            |error| tracing::error!(%error, "TLS listener accept failed"),
        ) => result,
        };
        let Ok((socket, peer)) = accepted else {
            return;
        };
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let acceptor = acceptor.clone();
        let app = app.clone();
        let agents = agents.clone();
        let game = game.clone();
        let mut draining = stop.clone();
        connections.spawn(async move {
            let _permit = permit;
            let Ok(Ok(stream)) =
                tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(socket)).await
            else {
                return;
            };
            let session = stream.get_ref().1;
            if session.protocol_version() != Some(rustls::ProtocolVersion::TLSv1_3)
                || session
                    .alpn_protocol()
                    .is_some_and(|protocol| protocol != b"http/1.1")
            {
                return;
            }
            let Some(leaf) = session.peer_certificates().and_then(|certs| certs.first()) else {
                return;
            };
            let identity = identity(leaf.as_ref());
            let pinned_peer = if game.is_configured() {
                Peer::new(leaf, session.alpn_protocol() == Some(b"http/1.1"))
            } else {
                None
            };
            let agent = agents
                .as_deref()
                .and_then(|agents| admin_peer(agents, leaf.as_ref(), identity.as_ref()));
            let known_peer = identity.is_some()
                || agent.is_some()
                || pinned_peer
                    .as_ref()
                    .is_some_and(|peer| game.recognizes(peer));
            let app = if game.is_configured() || identity.is_none() {
                let has_san = identity.is_some();
                let has_agent = agent.is_some();
                let empty = Router::new();
                Router::new().fallback_service(tower::service_fn(move |request: Request| {
                    let game = game.clone();
                    let path = request.uri().path();
                    let app = if has_san
                        || has_agent && admin_control_path(path)
                        || permits_missing_san(&request)
                    {
                        app.clone()
                    } else {
                        empty.clone()
                    };
                    async move {
                        Ok::<_, std::convert::Infallible>(
                            game.dispatch(app, pinned_peer.as_ref(), request).await,
                        )
                    }
                }))
            } else {
                app
            };
            let app = scoped(
                app,
                identity.map(VerifiedClient::from_verified_tls13_http11),
                agent,
                peer,
            );
            let service = hyper::service::service_fn(
                move |request: hyper::Request<hyper::body::Incoming>| {
                    let app = app.clone();
                    async move {
                        if !known_peer && !permits_missing_san(&request) {
                            return Err(std::io::ErrorKind::PermissionDenied.into());
                        }
                        Ok::<_, std::io::Error>(
                            app.oneshot(request.map(Body::new))
                                .await
                                .unwrap_or_else(|never| match never {}),
                        )
                    }
                },
            );
            let connection = hyper::server::conn::http1::Builder::new()
                .max_buf_size(65536)
                .header_read_timeout(HANDSHAKE_TIMEOUT)
                .timer(hyper_util::rt::TokioTimer::new())
                .serve_connection(hyper_util::rt::TokioIo::new(stream), service);
            let _ = tokio::time::timeout(CONNECTION_TIMEOUT, async {
                tokio::pin!(connection);
                tokio::select! {
                    _ = &mut connection => {}
                    _ = draining.changed() => {
                        connection.as_mut().graceful_shutdown();
                        let _ = connection.await;
                    }
                }
            })
            .await;
        });
    }
    drop(listener);
    while connections.join_next().await.is_some() {}
}

/// Only `/internal/v1/` and `/internal/v2/` over HTTP/1.1; everything else is
/// 404 on this port.
/// ADM routes receive the agent and the transport identity that proved it.
pub(crate) fn scoped(
    app: Router,
    client: Option<VerifiedClient>,
    agent: Option<(VerifiedAgent, VerifiedClient)>,
    peer: SocketAddr,
) -> Router {
    app.layer(middleware::from_fn(
        move |mut request: Request, next: Next| {
            let client = client.clone();
            let agent = agent.clone();
            async move {
                if request.version() != Version::HTTP_11 {
                    return StatusCode::BAD_REQUEST.into_response();
                }
                let path = request.uri().path();
                if !PREFIXES.iter().any(|prefix| path.starts_with(prefix)) {
                    return StatusCode::NOT_FOUND.into_response();
                }
                if let Some((agent, client)) = agent.filter(|_| admin_control_path(path)) {
                    request.extensions_mut().insert(agent);
                    request.extensions_mut().insert(client);
                } else if let Some(client) = client {
                    request.extensions_mut().insert(client);
                }
                request.extensions_mut().insert(ConnectInfo(peer));
                let response: Response = next.run(request).await;
                response
            }
        },
    ))
}

#[cfg(test)]
#[path = "internal_tls_tests.rs"]
pub(crate) mod tests;

#[cfg(test)]
#[test]
fn leaf_dns_san_boundaries() -> Result<(), rcgen::Error> {
    let max = format!(
        "{}.{}.{}.{}",
        "a".repeat(63),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(61)
    );
    for (san, accepted) in [
        (format!("{max}d"), false),
        (format!("{}.test", "a".repeat(64)), false),
        (max, true),
    ] {
        let cert = rcgen::generate_simple_self_signed(vec![san])?.cert;
        assert_eq!(identity(cert.der()).is_some(), accepted);
    }
    Ok(())
}
