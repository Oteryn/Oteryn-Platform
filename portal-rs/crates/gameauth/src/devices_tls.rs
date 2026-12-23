//! Direct public TLS transport for native device sessions. No proxy trust path.
use axum::{
    Router,
    extract::{ConnectInfo, Request},
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

/// Evidence created exclusively after this listener's successful TLS handshake.
/// There is deliberately no public constructor or header conversion.
#[derive(Debug, Clone, Copy)]
pub struct VerifiedHttps(());

const BIND: &str = "OTERYN_NATIVE_TLS_BIND";
const CERT_FILE: &str = "OTERYN_NATIVE_TLS_CERT_FILE";
const KEY_FILE: &str = "OTERYN_NATIVE_TLS_KEY_FILE";
const MAX_CONNECTIONS: &str = "OTERYN_NATIVE_TLS_MAX_CONNECTIONS";
const DEFAULT_MAX_CONNECTIONS: usize = 64;
const MAX_CONNECTIONS_CEILING: usize = 4096;

static CONNECTIONS_REFUSED: AtomicU64 = AtomicU64::new(0);

/// Connections this process closed before TLS because every slot was taken.
pub fn connections_refused() -> u64 {
    CONNECTIONS_REFUSED.load(Ordering::Relaxed)
}

struct Settings {
    bind: SocketAddr,
    cert_file: PathBuf,
    key_file: String,
    max_connections: usize,
}

impl Settings {
    fn configured(
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, Box<dyn std::error::Error>> {
        // A bad limit is refused even while the listener is not configured.
        let max_connections = match lookup(MAX_CONNECTIONS).filter(|v| !v.trim().is_empty()) {
            None => DEFAULT_MAX_CONNECTIONS,
            Some(raw) => raw
                .parse()
                .ok()
                .filter(|n: &usize| {
                    raw == n.to_string() && (1..=MAX_CONNECTIONS_CEILING).contains(n)
                })
                .ok_or_else(|| {
                    format!(
                        "{MAX_CONNECTIONS} must be a whole number from 1 to {MAX_CONNECTIONS_CEILING}"
                    )
                })?,
        };
        let values =
            [BIND, CERT_FILE, KEY_FILE].map(|key| lookup(key).filter(|v| !v.trim().is_empty()));
        match values {
            [None, None, None] => Ok(None),
            [Some(bind), Some(cert_file), Some(key_file)] => Ok(Some(Self {
                bind: bind.parse()?,
                cert_file: cert_file.into(),
                key_file,
                max_connections,
            })),
            _ => Err("incomplete native TLS configuration".into()),
        }
    }
}

// Startup validates the key, certificate and listener bind before serving the public app.
pub(super) fn is_configured(lookup: impl Fn(&str) -> Option<String>) -> bool {
    matches!(Settings::configured(lookup), Ok(Some(_)))
}

/// All three settings must be supplied together. No configuration means no listener.
/// Activation of the routes remains a separate, default-off feature gate.
pub async fn start(
    app: Router,
) -> Result<Option<tokio::task::JoinHandle<()>>, Box<dyn std::error::Error>> {
    let Some(settings) = Settings::configured(|key| std::env::var(key).ok())? else {
        return Ok(None);
    };
    let key = PrivateKeyDer::from_pem_reader(oteryn_core::secret_file::open(
        KEY_FILE,
        &settings.key_file,
    )?)
    .map_err(|_| "invalid PEM in OTERYN_NATIVE_TLS_KEY_FILE")?;
    let chain =
        CertificateDer::pem_file_iter(settings.cert_file)?.collect::<Result<Vec<_>, _>>()?;
    let config = server_config(chain, key)?;
    let listener = tokio::net::TcpListener::bind(settings.bind).await?;
    Ok(Some(tokio::spawn(serve(
        listener,
        config,
        settings.max_connections,
        app,
    ))))
}
fn server_config(
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<rustls::ServerConfig, rustls::Error> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(chain, key)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}
/// Serve native routes on an already bound listener; request trust is established by TLS.
/// A connection over `max_connections` is closed before the handshake and counted.
pub async fn serve(
    listener: tokio::net::TcpListener,
    config: rustls::ServerConfig,
    max_connections: usize,
    app: Router,
) {
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    use oteryn_core::burst;
    use std::sync::atomic::Ordering::Relaxed;
    // Measurement branch: the limit is a variable, 64 as in the product without it.
    let limit = std::env::var("OTERYN_BURST_TLS_SLOTS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(max_connections);
    burst::TLS_LIMIT.store(limit as u64, Relaxed);
    let slots = Arc::new(tokio::sync::Semaphore::new(limit));
    loop {
        let Ok((socket, peer)) = crate::accept::accept_with_retry(
            || listener.accept(),
            |error| eprintln!("native TLS listener accept failed: {error}"),
        )
        .await
        else {
            return;
        };
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            burst::TLS_DROPPED.fetch_add(1, Relaxed);
            CONNECTIONS_REFUSED.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        let slot = burst::Slot::taken(limit.saturating_sub(slots.available_permits()));
        let acceptor = acceptor.clone();
        let app = app.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _slot = slot;
            let handshake = burst::TLS_HANDSHAKE.watch(tokio::time::timeout(
                Duration::from_secs(5),
                acceptor.accept(socket),
            ));
            let Ok(Ok(stream)) = handshake.await else {
                burst::TLS_HANDSHAKE_FAILED.fetch_add(1, Relaxed);
                return;
            };
            if stream.get_ref().1.protocol_version() != Some(rustls::ProtocolVersion::TLSv1_3)
                || stream
                    .get_ref()
                    .1
                    .alpn_protocol()
                    .is_some_and(|p| p != b"http/1.1")
            {
                return;
            }
            let scoped = app.layer(axum::middleware::from_fn(
                move |mut request: Request, next: axum::middleware::Next| async move {
                    // Both values originate in this accepted socket, never HTTP metadata.
                    request.extensions_mut().insert(VerifiedHttps(()));
                    request.extensions_mut().insert(ConnectInfo(peer));
                    next.run(request).await
                },
            ));
            let service = hyper_util::service::TowerToHyperService::new(scoped);
            let connection = hyper::server::conn::http1::Builder::new()
                .max_buf_size(65536)
                .header_read_timeout(Duration::from_secs(5))
                .timer(hyper_util::rt::TokioTimer::new())
                .serve_connection(hyper_util::rt::TokioIo::new(stream), service);
            if tokio::time::timeout(Duration::from_secs(60), connection)
                .await
                .is_err()
            {
                burst::TLS_EXPIRED.fetch_add(1, Relaxed);
            }
        });
    }
}
#[cfg(test)]
#[path = "devices_tls_tests.rs"]
pub(super) mod tests;

/// Retry transient accept failures with capped delay and return sustained failures.
pub use crate::accept::accept_with_retry;

#[cfg(test)]
mod accept_retry_tests {
    #[tokio::test]
    async fn persistent_accept_errors_are_delayed_recorded_and_propagated()
    -> Result<(), Box<dyn std::error::Error>> {
        let started = std::time::Instant::now();
        let mut causes = Vec::new();
        let mut task = tokio::spawn(async move {
            let result = super::accept_with_retry(
                || async {
                    tokio::task::yield_now().await;
                    Err::<(), _>(std::io::Error::from_raw_os_error(24))
                },
                |error| causes.push(error.raw_os_error()),
            )
            .await;
            (result, causes)
        });
        let completed = tokio::time::timeout(std::time::Duration::from_secs(5), &mut task).await;
        task.abort();
        let (result, causes) = completed??;
        assert_eq!(
            result
                .err()
                .ok_or("persistent failure must propagate")?
                .raw_os_error(),
            Some(24)
        );
        assert_eq!(causes, vec![Some(24); 8]);
        assert!(started.elapsed() >= std::time::Duration::from_millis(2575));
        Ok(())
    }
}
