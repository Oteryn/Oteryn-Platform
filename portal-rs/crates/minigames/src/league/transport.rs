//! Dedicated Game-initiated TLS 1.3 / HTTP 1.1 publisher listener. Public headers
//! cannot manufacture a verified peer. No Game listener/pull API is assumed.
use super::{
    admission,
    config::{self, Config},
    runtime, *,
};
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sqlx::PgPool;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use tokio::task::JoinHandle;
use tower::ServiceExt;
#[derive(Clone)]
struct Surface {
    pool: PgPool,
    config: Arc<Config>,
    rate: Arc<Mutex<VecDeque<u64>>>,
}
pub(super) fn response(status: StatusCode) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")]).into_response()
}

pub(super) fn acknowledgement(result: Result<bool>) -> Response {
    let body = match result {
        Ok(true) => r#"{"contract_version":1,"result":"accepted"}"#,
        Err(Error::Superseded) => r#"{"contract_version":1,"result":"superseded"}"#,
        Err(Error::Conflict) => return response(StatusCode::CONFLICT),
        Err(Error::Invalid) => return response(StatusCode::BAD_REQUEST),
        _ => return response(StatusCode::SERVICE_UNAVAILABLE),
    };
    (
        StatusCode::OK,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_TYPE, "application/json"),
        ],
        body,
    )
        .into_response()
}
async fn ingest(State(s): State<Surface>, request: Request) -> Response {
    if request.version() != axum::http::Version::HTTP_11 || request.uri().query().is_some() {
        return response(StatusCode::BAD_REQUEST);
    }
    let path = request.uri().path().to_owned();
    let clock = match runtime::now() {
        Ok(t) => t,
        Err(_) => return response(StatusCode::SERVICE_UNAVAILABLE),
    };
    let allowed = s
        .rate
        .lock()
        .map(|mut queue| {
            while queue.front().is_some_and(|t| t.saturating_add(60) <= clock) {
                queue.pop_front();
            }
            if queue.len() >= s.config.requests_per_minute {
                return false;
            }
            queue.push_back(clock);
            true
        })
        .unwrap_or(false);
    if !allowed {
        return response(StatusCode::TOO_MANY_REQUESTS);
    }
    let Some(peer) = request.extensions().get::<VerifiedPeer>().cloned() else {
        return response(StatusCode::UNAUTHORIZED);
    };
    if peer.0 != s.config.client_spki_sha256 {
        return response(StatusCode::UNAUTHORIZED);
    }
    let max = match path.as_str() {
        admission::EVENT => 16384,
        admission::SEASON => 262144,
        admission::WATERMARK => 512,
        _ => return response(StatusCode::BAD_REQUEST),
    };
    let Ok(body) = to_bytes(request.into_body(), max).await else {
        return response(StatusCode::BAD_REQUEST);
    };
    let m = match admission::prepare(&s.config, &path, &body, &peer.0) {
        Ok(m) => m,
        Err(Error::Conflict | Error::Superseded) => return response(StatusCode::CONFLICT),
        Err(Error::Unavailable) => return response(StatusCode::SERVICE_UNAVAILABLE),
        Err(_) => return response(StatusCode::BAD_REQUEST),
    };
    let Ok(meta) = serde_json::to_vec(&m) else {
        return response(StatusCode::SERVICE_UNAVAILABLE);
    };
    let signature = peer.0.as_bytes();
    acknowledgement(runtime::receive(&s.pool, &s.config, &path, &body, &meta, signature).await)
}
/// None means the single feature flag is off or deployment trust is incomplete;
/// pages remain mounted/refusing when enabled, never switched to fake authority.
pub async fn start_private_listener(
    pool: PgPool,
) -> std::result::Result<Option<JoinHandle<()>>, Box<dyn std::error::Error>> {
    if !config::enabled() {
        return Ok(None);
    }
    let Ok(c) = Config::from_env() else {
        return Ok(None);
    };
    start(pool, c).await.map(Some)
}
/// Builds the routes served by the dedicated League listener.
pub fn private_router(pool: PgPool, config: Config) -> Router {
    let surface = Surface {
        pool,
        config: Arc::new(config),
        rate: Arc::new(Mutex::new(VecDeque::new())),
    };
    let mut app = Router::new();
    for path in [admission::EVENT, admission::SEASON, admission::WATERMARK] {
        app = app.route(path, post(ingest));
    }
    app.fallback(|| async { response(StatusCode::BAD_REQUEST) })
        .method_not_allowed_fallback(|| async { response(StatusCode::BAD_REQUEST) })
        .with_state(surface)
}
async fn start(
    pool: PgPool,
    c: Config,
) -> std::result::Result<JoinHandle<()>, Box<dyn std::error::Error>> {
    let connection_limit = c.connections()?;
    let load = |p: &std::path::Path| std::fs::read(p).map_err(|_| Error::Unavailable);
    let mut key = Vec::new();
    std::io::Read::read_to_end(
        &mut oteryn_core::secret_file::open("OTERYN_LEAGUE_PRIVATE_KEY_DER", &c.private_key)?,
        &mut key,
    )
    .map_err(|_| "could not read OTERYN_LEAGUE_PRIVATE_KEY_DER")?;
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from(load(&c.ca)?))
        .map_err(|_| Error::Invalid)?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
        Arc::new(roots),
        provider.clone(),
    )
    .build()
    .map_err(|_| Error::Invalid)?;
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| Error::Invalid)?
        .with_client_cert_verifier(verifier)
        .with_single_cert(
            vec![CertificateDer::from(load(&c.certificate)?)],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)),
        )
        .map_err(|_| Error::Invalid)?;
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let listener = tokio::net::TcpListener::bind(&c.bind)
        .await
        .map_err(|_| Error::Unavailable)?;
    let expected = c.client_spki_sha256.clone();
    let app = private_router(pool, c);
    let limit = Arc::new(tokio::sync::Semaphore::new(connection_limit));
    Ok(tokio::spawn(async move {
        loop {
            let (tcp, _) = match accept_with_retry(
                || listener.accept(),
                |error| eprintln!("league private listener accept failed: {error}"),
            )
            .await
            {
                Ok(connection) => connection,
                Err(_) => return,
            };
            let Ok(permit) = limit.clone().try_acquire_owned() else {
                continue;
            };
            let acceptor = acceptor.clone();
            let app = app.clone();
            let expected = expected.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let Ok(Ok(tls)) =
                    tokio::time::timeout(std::time::Duration::from_secs(2), acceptor.accept(tcp))
                        .await
                else {
                    return;
                };
                let (_, connection) = tls.get_ref();
                if connection.protocol_version() != Some(rustls::ProtocolVersion::TLSv1_3)
                    || connection.alpn_protocol() != Some(b"http/1.1".as_slice())
                {
                    return;
                }
                let Some(peer) = connection
                    .peer_certificates()
                    .and_then(|c| c.first())
                    .and_then(|cert| certificate_identity(cert.as_ref()).ok())
                else {
                    return;
                };
                // Only this listener can inject VerifiedPeer, after WebPKI verifies
                // chain, validity and clientAuth EKU. Headers never establish it.
                let authorized = peer == expected;
                let io = hyper_util::rt::TokioIo::new(tls);
                let service = hyper::service::service_fn(
                    move |mut request: hyper::Request<hyper::body::Incoming>| {
                        let peer = peer.clone();
                        let app = app.clone();
                        async move {
                            if !authorized {
                                return Ok(response(StatusCode::UNAUTHORIZED));
                            }
                            request.extensions_mut().insert(VerifiedPeer(peer));
                            app.oneshot(request.map(Body::new)).await
                        }
                    },
                );
                let mut builder = hyper::server::conn::http1::Builder::new();
                builder.keep_alive(false).max_buf_size(65536);
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    builder.serve_connection(io, service),
                )
                .await;
            });
        }
    }))
}

#[derive(Clone)]
struct VerifiedPeer(String);
fn certificate_identity(der: &[u8]) -> Result<String> {
    use x509_parser::prelude::FromDer;
    let (rest, certificate) =
        x509_parser::certificate::X509Certificate::from_der(der).map_err(|_| Error::Invalid)?;
    schema::ensure(rest.is_empty())?;
    Ok(format!(
        "sha256:{}",
        schema::hash(certificate.public_key().raw)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::league::tests::{Db, real_config, wire, write_recovery};

    #[tokio::test]
    async fn game_json_without_headers_is_admitted_only_for_verified_pinned_peer()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let Some(db) = Db::new().await? else {
            return Ok(());
        };
        let dir = tempfile::tempdir()?;
        let config = real_config(dir.path());
        write_recovery(&config, "1")?;
        let peer = config.client_spki_sha256.clone();
        let app = Router::new()
            .route(admission::EVENT, post(ingest))
            .with_state(Surface {
                pool: db.pool.clone(),
                config: Arc::new(config.clone()),
                rate: Arc::new(Mutex::new(VecDeque::new())),
            });
        let raw = wire("settlement")?;
        let request = |identity: Option<&str>| -> std::result::Result<_, axum::http::Error> {
            let mut req = axum::http::Request::builder()
                .method("POST")
                .uri(admission::EVENT)
                .version(axum::http::Version::HTTP_11)
                .header("content-type", "application/json")
                .body(Body::from(raw.clone()))?;
            if let Some(identity) = identity {
                req.extensions_mut()
                    .insert(VerifiedPeer(identity.to_owned()));
            }
            Ok(req)
        };
        for identity in [None, Some("sha256:another-purpose")] {
            let reply = app.clone().oneshot(request(identity)?).await?;
            assert_eq!(reply.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(reply.headers()[header::CACHE_CONTROL], "no-store");
            assert!(to_bytes(reply.into_body(), 256).await?.is_empty());
        }
        // Initial 503 asks Game to retry retained bytes until the worker commits.
        assert_eq!(
            app.clone().oneshot(request(Some(&peer))?).await?.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        runtime::FeedJob {
            pool: db.pool.clone(),
        }
        .run_config(config)
        .await?;
        let reply = app.oneshot(request(Some(&peer))?).await?;
        assert_eq!(reply.status(), StatusCode::OK);
        assert_eq!(reply.headers()[header::CACHE_CONTROL], "no-store");
        assert!(to_bytes(reply.into_body(), 256).await?.len() <= 256);
        db.close().await
    }
    #[tokio::test]
    async fn postgres_older_same_epoch_revision_has_a_durable_superseded_acknowledgement()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let Some(db) = Db::new().await? else {
            return Ok(());
        };
        let dir = tempfile::tempdir()?;
        let config = real_config(dir.path());
        write_recovery(&config, "1")?;
        let app = private_router(db.pool.clone(), config.clone());
        let job = runtime::FeedJob {
            pool: db.pool.clone(),
        };
        let current = String::from_utf8(wire("settlement")?)?;
        let older = current.replace(
            "\"projection_revision\":\"2\"",
            "\"projection_revision\":\"1\"",
        );
        assert_ne!(older, current);
        let send = |body: &str| {
            let app = app.clone();
            let peer = config.client_spki_sha256.clone();
            let body = body.to_owned();
            async move {
                let mut request = Request::builder()
                    .method("POST")
                    .uri(admission::EVENT)
                    .version(axum::http::Version::HTTP_11)
                    .body(Body::from(body))?;
                request.extensions_mut().insert(VerifiedPeer(peer));
                Ok::<_, Box<dyn std::error::Error>>(app.oneshot(request).await?)
            }
        };
        assert_eq!(
            send(&current).await?.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        job.run_config(config.clone()).await?;
        let reply = send(&current).await?;
        assert_eq!(reply.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(reply.into_body(), 256).await?.as_ref(),
            br#"{"contract_version":1,"result":"accepted"}"#
        );
        assert_eq!(
            send(&older).await?.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        job.run_config(config.clone()).await?;
        let reply = send(&older).await?;
        assert_eq!(reply.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(reply.into_body(), 256).await?.as_ref(),
            br#"{"contract_version":1,"result":"superseded"}"#
        );
        let conflicted: bool = sqlx::query_scalar("SELECT conflicted FROM league_feed_state")
            .fetch_one(&db.pool)
            .await?;
        assert!(!conflicted);
        let projection: Vec<u8> = sqlx::query_scalar("SELECT wire FROM league_subjects")
            .fetch_one(&db.pool)
            .await?;
        assert_eq!(projection, current.as_bytes());
        sqlx::query("DELETE FROM league_feed_inbox WHERE body=$1")
            .bind(older.as_bytes())
            .execute(&db.pool)
            .await?;
        let reply = send(&older).await?;
        assert_eq!(reply.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(reply.into_body(), 256).await?.as_ref(),
            br#"{"contract_version":1,"result":"superseded"}"#
        );
        db.close().await
    }
}

// Accept failures (including descriptor exhaustion) must not silently remove a
// private surface. Retry with capped backoff; sustained failure completes the
// task so the process supervisor can fail the process.
async fn accept_with_retry<T, F, Fut, Report>(
    mut accept: F,
    mut report: Report,
) -> std::io::Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::io::Result<T>>,
    Report: FnMut(&std::io::Error),
{
    let mut delay = std::time::Duration::from_millis(25);
    for attempt in 0..8 {
        match accept().await {
            Ok(connection) => return Ok(connection),
            Err(error) => {
                report(&error);
                if attempt == 7 {
                    return Err(error);
                }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(std::time::Duration::from_secs(1));
            }
        }
    }
    unreachable!("accept loop returns on its final attempt")
}

#[cfg(test)]
mod accept_tests {
    use super::accept_with_retry;

    #[tokio::test]
    async fn recoverable_accept_error_is_recorded_and_next_connection_is_served()
    -> Result<(), Box<dyn std::error::Error>> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let client = tokio::net::TcpStream::connect(listener.local_addr()?).await?;
        let mut first = true;
        let mut recorded = Vec::new();
        let (mut socket, _) = accept_with_retry(
            || {
                let fail = std::mem::take(&mut first);
                let listener = &listener;
                async move {
                    if fail {
                        Err(std::io::Error::from(std::io::ErrorKind::ConnectionAborted))
                    } else {
                        listener.accept().await
                    }
                }
            },
            |error| recorded.push(error.kind()),
        )
        .await?;
        assert_eq!(recorded, [std::io::ErrorKind::ConnectionAborted]);
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        socket.write_all(b"served").await?;
        let mut bytes = [0; 6];
        let mut client = client;
        client.read_exact(&mut bytes).await?;
        assert_eq!(&bytes, b"served");
        Ok(())
    }

    #[tokio::test]
    async fn sustained_accept_failure_returns_to_supervisor() {
        let mut recorded = 0;
        let result = accept_with_retry(
            || async { Err::<(), _>(std::io::Error::from(std::io::ErrorKind::PermissionDenied)) },
            |_| recorded += 1,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(recorded, 8);
    }
}
