use axum::body::Bytes;
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

#[derive(Debug, thiserror::Error)]
#[error("HTTP exchange unavailable")]
pub(crate) struct Unavailable;

/// Send one direct request with a bounded response. The caller sets the total timeout.
pub(crate) async fn exchange(
    url: &url::Url,
    request: hyper::Request<Full<Bytes>>,
    max_body: usize,
) -> Result<Vec<u8>, Unavailable> {
    let unavailable = |_| Unavailable;
    let host = url.host_str().ok_or(Unavailable)?.trim_matches(['[', ']']);
    let port = url.port_or_known_default().ok_or(Unavailable)?;
    let tcp = tokio::net::TcpStream::connect((host, port))
        .await
        .map_err(|_| Unavailable)?;
    if url.scheme() == "http" && !tcp.peer_addr().map_err(|_| Unavailable)?.ip().is_loopback() {
        return Err(Unavailable);
    }
    let io: Box<dyn Io> = if url.scheme() == "https" {
        let roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|_| Unavailable)?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let name =
            rustls::pki_types::ServerName::try_from(host.to_owned()).map_err(|_| Unavailable)?;
        Box::new(
            tokio_rustls::TlsConnector::from(Arc::new(config))
                .connect(name, tcp)
                .await
                .map_err(|_| Unavailable)?,
        )
    } else {
        Box::new(tcp)
    };
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(io))
        .await
        .map_err(unavailable)?;
    // Abort the connection task on success, refusal or cancellation/timeout.
    struct Connection(tokio::task::JoinHandle<()>);
    impl Drop for Connection {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _connection = Connection(tokio::spawn(async move {
        let _ = connection.await;
    }));
    let response = sender.send_request(request).await.map_err(unavailable)?;
    if response.status() != 200
        || response
            .headers()
            .get("content-encoding")
            .is_some_and(|v| v != "identity")
        || response
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .is_some_and(|n| n > max_body as u64)
    {
        return Err(Unavailable);
    }
    let mut body = response.into_body();
    let mut bytes = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(unavailable)?;
        if let Some(data) = frame.data_ref() {
            if data.len() > max_body.saturating_sub(bytes.len()) {
                return Err(Unavailable);
            }
            bytes.extend_from_slice(data);
        }
    }
    Ok(bytes)
}
