#![allow(clippy::unwrap_used)]
use super::*;
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

#[test]
fn device_tls_supports_x25519_mlkem768() {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let config = server_config(
        vec![cert.der().clone()],
        PrivateKeyDer::Pkcs8(signing_key.serialize_der().into()),
    )
    .unwrap();

    assert!(
        config
            .crypto_provider()
            .kx_groups
            .iter()
            .any(|group| group.name() == rustls::NamedGroup::X25519MLKEM768)
    );
}

pub(crate) struct Harness {
    pub address: SocketAddr,
    connector: tokio_rustls::TlsConnector,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Harness {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Harness {
    pub async fn new(app: Router) -> Self {
        Self::with_limit(app, DEFAULT_MAX_CONNECTIONS).await
    }
    async fn with_limit(app: Router, max_connections: usize) -> Self {
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let config = server_config(
            vec![cert.der().clone()],
            PrivateKeyDer::Pkcs8(signing_key.serialize_der().into()),
        )
        .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert.der().clone()).unwrap();
        let client = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(serve(listener, config, max_connections, app));
        Self {
            address,
            connector,
            task,
        }
    }
    pub async fn raw(&self, request: &str) -> String {
        let tcp = tokio::net::TcpStream::connect(self.address).await.unwrap();
        let mut stream = self
            .connector
            .connect(
                rustls::pki_types::ServerName::try_from("localhost").unwrap(),
                tcp,
            )
            .await
            .unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response))
            .await
            .unwrap()
            .unwrap();
        String::from_utf8(response).unwrap()
    }
    pub async fn post(
        &self,
        suffix: &str,
        authorization: &str,
        body: &serde_json::Value,
    ) -> (u16, serde_json::Value) {
        let body = body.to_string();
        self.post_body(suffix, authorization, &body).await
    }
    pub async fn post_body(
        &self,
        suffix: &str,
        authorization: &str,
        body: &str,
    ) -> (u16, serde_json::Value) {
        let response = self.raw(&format!("POST /api/v1/game-auth/device-sessions{suffix} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nAuthorization: {authorization}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())).await;
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        if status == 200 {
            use crate::devices::wire::{CredentialResponse, TicketResponse};
            let ordered = match suffix {
                "" => Some(
                    serde_json::to_string(
                        &serde_json::from_str::<CredentialResponse>(body).unwrap(),
                    )
                    .unwrap(),
                ),
                "/tickets" => Some(
                    serde_json::to_string(&serde_json::from_str::<TicketResponse>(body).unwrap())
                        .unwrap(),
                ),
                _ => None,
            };
            if let Some(ordered) = ordered {
                assert!(
                    body == ordered,
                    "device response member order differs from wire type"
                );
            }
        }
        (status, serde_json::from_str(body).unwrap())
    }
}
fn enabled_router() -> Router {
    use crate::devices::*;
    let pool = sqlx::PgPool::connect_lazy("postgres://unused@127.0.0.1:1/unused").unwrap();
    router(Sessions::new(
        pool,
        Settings {
            enabled: true,
            environment: "testing".into(),
            ..Settings::default()
        },
        Arc::new(super::super::UnavailableAuthority),
    ))
}
#[tokio::test]
async fn devices_m2_plain_http_refused() {
    let response = enabled_router()
        .oneshot(
            Request::post("/api/v1/game-auth/device-sessions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}
#[tokio::test]
async fn devices_m2_forwarded_proto_ignored() {
    let app = enabled_router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream.write_all(b"POST https://localhost/api/v1/game-auth/device-sessions HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-Proto: https\r\nX-Forwarded-For: 203.0.113.1\r\nForwarded: proto=https;for=203.0.113.1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 503"));
    task.abort();
}
#[tokio::test]
async fn devices_m2_tls_listener_marks_verified() {
    let app = Router::new().route(
        "/probe",
        axum::routing::get(|request: axum::extract::Request| async move {
            assert!(request.extensions().get::<VerifiedHttps>().is_some());
            let peer = request
                .extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .unwrap()
                .0;
            assert!(peer.ip().is_loopback());
            assert_ne!(peer.port(), 0);
            "verified"
        }),
    );
    let server = Harness::new(app).await;
    let response = server.raw("GET /probe HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-For: 203.0.113.1\r\nX-Forwarded-Proto: http\r\nConnection: close\r\n\r\n").await;
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.ends_with("verified"));
    let mut plain = tokio::net::TcpStream::connect(server.address)
        .await
        .unwrap();
    plain
        .write_all(b"GET /probe HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut bytes = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(6), plain.read_to_end(&mut bytes))
        .await
        .unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains("verified"));
}

#[test]
fn device_tls_connection_limit_is_optional_and_bounded() {
    let read = |limit: Option<&str>, listener: bool| {
        Settings::configured(|key| match key {
            MAX_CONNECTIONS => limit.map(str::to_owned),
            BIND if listener => Some("127.0.0.1:0".into()),
            CERT_FILE | KEY_FILE if listener => Some("unused.pem".into()),
            _ => None,
        })
    };
    for (raw, expected) in [
        (None, 64),
        (Some(""), 64),
        (Some("1"), 1),
        (Some("512"), 512),
        (Some("4096"), 4096),
    ] {
        let settings = read(raw, true).unwrap().unwrap();
        assert_eq!(settings.max_connections, expected, "{raw:?}");
    }
    for raw in [
        "0",
        "4097",
        "-1",
        "+64",
        "064",
        " 64",
        "64 ",
        "1.5",
        "many",
        "99999999999999999999999",
    ] {
        for listener in [true, false] {
            let error = read(Some(raw), listener).err().unwrap().to_string();
            assert!(error.contains(MAX_CONNECTIONS), "{raw:?}: {error}");
        }
    }
    assert!(read(Some("512"), false).unwrap().is_none());
}

#[tokio::test]
async fn device_tls_connection_over_the_limit_is_closed_and_counted() {
    let server = Harness::with_limit(Router::new(), 1).await;
    // The first connection takes the only slot before the second is accepted.
    let held = tokio::net::TcpStream::connect(server.address)
        .await
        .unwrap();
    let before = connections_refused();
    let mut refused = tokio::net::TcpStream::connect(server.address)
        .await
        .unwrap();
    let mut byte = [0; 1];
    // Well under the 5 s handshake deadline that would free the slot.
    let read = tokio::time::timeout(Duration::from_secs(3), refused.read(&mut byte))
        .await
        .unwrap();
    assert!(matches!(read, Ok(0) | Err(_)));
    assert!(connections_refused() > before);

    drop(held);
    // The slot is free once the server sees the closed connection.
    let served = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let tcp = tokio::net::TcpStream::connect(server.address)
                .await
                .unwrap();
            let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
            if server.connector.connect(name, tcp).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(served.is_ok(), "the freed slot was not reused");
}

#[tokio::test]
async fn devices_m2_tls_listener_closes_incomplete_headers_at_deadline() {
    let server = Harness::new(Router::new()).await;
    let tcp = tokio::net::TcpStream::connect(server.address)
        .await
        .unwrap();
    let mut stream = server
        .connector
        .connect(
            rustls::pki_types::ServerName::try_from("localhost").unwrap(),
            tcp,
        )
        .await
        .unwrap();
    stream
        .write_all(b"GET /probe HTTP/1.1\r\nHost: localhost")
        .await
        .unwrap();

    let disconnected = tokio::time::timeout(Duration::from_secs(6), async {
        let mut bytes = [0; 1024];
        loop {
            match stream.read(&mut bytes).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
    })
    .await;
    assert!(
        disconnected.is_ok(),
        "incomplete headers remained connected past the header deadline"
    );
}
