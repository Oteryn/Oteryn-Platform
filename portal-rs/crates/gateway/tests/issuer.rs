#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use axum::{
    Router,
    body::{Bytes, to_bytes},
    extract::State,
    http::{Request, StatusCode},
    response::IntoResponse,
    routing::{any, get},
};
use oteryn_gateway::{
    config::Config,
    errors::Code,
    issuer::{ISSUER_PATH, IssuerClient},
    wire::{self, Request as LoginRequest},
};
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair, KeyUsagePurpose};
use rustls::pki_types::PrivatePkcs8KeyDer;
use serde_json::Value;
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::task::JoinHandle;
use tower::ServiceExt;

fn request() -> LoginRequest {
    include_str!("fixtures/go_vectors.jsonl")
        .lines()
        .map(|s| serde_json::from_str::<Value>(s).unwrap())
        .find_map(|v| {
            (v["kind"] == "request" && v.get("code").is_none())
                .then(|| wire::parse_request(v["input"].as_str().unwrap().as_bytes()).unwrap())
        })
        .unwrap()
}
struct Server {
    url: String,
    task: JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn serve(app: Router) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Server { url, task }
}
fn client(url: &str) -> IssuerClient {
    IssuerClient::new(
        url,
        "synthetic-gateway-service-token".into(),
        Duration::from_millis(150),
        Duration::from_millis(150),
    )
    .unwrap()
}
#[derive(Clone)]
struct Reply {
    status: u16,
    body: String,
    calls: Arc<AtomicUsize>,
    expected: Vec<u8>,
}
async fn reply(State(s): State<Reply>, r: Request<axum::body::Body>) -> impl IntoResponse {
    s.calls.fetch_add(1, Ordering::SeqCst);
    assert_eq!(r.method(), "POST");
    assert_eq!(r.uri().path(), ISSUER_PATH);
    assert!(r.uri().query().is_none());
    assert_eq!(
        r.headers()["authorization"],
        "Bearer synthetic-gateway-service-token"
    );
    assert_eq!(r.headers()["content-type"], "application/json");
    assert_eq!(r.headers()["accept"], "application/json");
    assert_eq!(
        to_bytes(r.into_body(), 2048).await.unwrap().as_ref(),
        s.expected
    );
    (
        StatusCode::from_u16(s.status).unwrap(),
        [("retry-after", "17")],
        s.body,
    )
}
#[tokio::test]
async fn all_go_issuer_reply_vectors_over_real_http() {
    let mut count = 0;
    for v in include_str!("fixtures/go_vectors.jsonl")
        .lines()
        .map(|s| serde_json::from_str::<Value>(s).unwrap())
        .filter(|v| v["kind"] == "success" || v["kind"] == "error")
    {
        let r: LoginRequest = serde_json::from_value(v["request"].clone()).unwrap();
        let status = if v["kind"] == "success" {
            200
        } else {
            v["status"].as_u64().unwrap() as u16
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let server = serve(
            Router::new()
                .route(ISSUER_PATH, any(reply))
                .with_state(Reply {
                    status,
                    body: v["input"].as_str().unwrap().to_owned(),
                    calls: calls.clone(),
                    expected: wire::encode_request(&r).unwrap(),
                }),
        )
        .await;
        let result = client(&server.url).admit(&r).await;
        if v["valid"] == true && status == 200 {
            let s = result.unwrap();
            assert_eq!(s.attempt_ref, r.attempt_ref);
        } else {
            let expected = if v["valid"] == true {
                v["code"].as_str().unwrap()
            } else if status == 200 {
                Code::ReconciliationRequired.name()
            } else {
                Code::Unavailable.name()
            };
            let refusal = result.unwrap_err();
            assert_eq!(refusal.code.name(), expected, "{v}");
            if refusal.code == Code::RateLimited {
                assert_eq!(refusal.retry_after, 17);
            }
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        count += 1;
    }
    println!("{count} Go issuer replies verified over real HTTP");
}
#[tokio::test]
async fn upstream_down_is_unavailable_but_written_timeout_requires_reconciliation() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    assert_eq!(
        client(&url).admit(&request()).await.unwrap_err().code,
        Code::Unavailable
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let server = serve(Router::new().route(
        ISSUER_PATH,
        any(move |body: Bytes| {
            let c = c.clone();
            async move {
                assert!(!body.is_empty());
                c.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(2)).await;
                ""
            }
        }),
    ))
    .await;
    assert_eq!(
        client(&server.url)
            .admit(&request())
            .await
            .unwrap_err()
            .code,
        Code::ReconciliationRequired
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn redirects_are_not_followed_and_error_size_is_bounded() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let target = serve(Router::new().fallback(move || {
        let c = c.clone();
        async move {
            c.fetch_add(1, Ordering::SeqCst);
            ""
        }
    }))
    .await;
    let location = format!("{}{ISSUER_PATH}", target.url);
    let redirect = serve(Router::new().route(
        ISSUER_PATH,
        any(move || {
            let l = location.clone();
            async move { (StatusCode::TEMPORARY_REDIRECT, [("location", l)]) }
        }),
    ))
    .await;
    assert_eq!(
        client(&redirect.url)
            .admit(&request())
            .await
            .unwrap_err()
            .code,
        Code::Unavailable
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let oversized = serve(Router::new().route(
        ISSUER_PATH,
        any(|| async { (StatusCode::SERVICE_UNAVAILABLE, "x".repeat(4097)) }),
    ))
    .await;
    assert_eq!(
        client(&oversized.url)
            .admit(&request())
            .await
            .unwrap_err()
            .code,
        Code::Unavailable
    );
}

#[tokio::test]
async fn readiness_requires_a_bounded_body() {
    for (size, ready) in [(4096, true), (4097, false)] {
        let upstream =
            serve(Router::new().route("/health", get(move || async move { "x".repeat(size) })))
                .await;
        assert_eq!(client(&upstream.url).ready().await, ready, "{size} bytes");
    }
}

#[tokio::test]
async fn readiness_refuses_an_oversized_redirect_body() {
    let upstream = serve(
        Router::new()
            .route(
                "/health",
                get(|| async {
                    (
                        StatusCode::FOUND,
                        [("location", "/ready")],
                        "x".repeat(4097),
                    )
                }),
            )
            .route("/ready", get(|| async { StatusCode::OK })),
    )
    .await;
    assert!(!client(&upstream.url).ready().await);
}

#[tokio::test]
async fn readiness_follows_valid_same_origin_redirects_without_authorization() {
    let upstream = serve(
        Router::new()
            .route(
                "/prefix/health",
                get(|| async { (StatusCode::FOUND, [("location", "status")]) }),
            )
            .route(
                "/prefix/status",
                get(|headers: axum::http::HeaderMap| async move {
                    assert!(!headers.contains_key("authorization"));
                    StatusCode::OK
                }),
            ),
    )
    .await;
    assert!(client(&format!("{}/prefix", upstream.url)).ready().await);
}

#[tokio::test]
async fn readiness_refuses_cross_origin_redirects_before_sending() {
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let other = serve(Router::new().fallback(move || async move {
        observed.fetch_add(1, Ordering::SeqCst);
        StatusCode::OK
    }))
    .await;
    let location = format!("{}/health", other.url);
    let upstream = serve(Router::new().route(
        "/health",
        get(move || async move { (StatusCode::FOUND, [("location", location)]) }),
    ))
    .await;
    let ready = client(&upstream.url).ready().await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(!ready);
}

#[tokio::test]
async fn readiness_refuses_invalid_same_origin_redirects_before_sending() {
    for suffix in ["?query=1", "#fragment", "@userinfo"] {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let upstream = serve(
            Router::new()
                .route(
                    "/health",
                    get(move |headers: axum::http::HeaderMap| async move {
                        let host = headers["host"].to_str().unwrap();
                        let location = if suffix == "@userinfo" {
                            format!("http://synthetic@{host}/status")
                        } else {
                            format!("/status{suffix}")
                        };
                        (StatusCode::FOUND, [("location", location)])
                    }),
                )
                .route(
                    "/status",
                    get(move || async move {
                        observed.fetch_add(1, Ordering::SeqCst);
                        StatusCode::OK
                    }),
                ),
        )
        .await;
        let ready = client(&upstream.url).ready().await;
        assert_eq!(calls.load(Ordering::SeqCst), 0, "{suffix}");
        assert!(!ready, "{suffix}");
    }
}

#[tokio::test]
async fn readiness_refuses_ambiguous_redirects() {
    let upstream = serve(
        Router::new()
            .route(
                "/health",
                get(|| async {
                    let mut headers = axum::http::HeaderMap::new();
                    headers.append("location", axum::http::HeaderValue::from_static("/status"));
                    headers.append(
                        "location",
                        axum::http::HeaderValue::from_static("/other-status"),
                    );
                    (StatusCode::FOUND, headers)
                }),
            )
            .route("/status", get(|| async { StatusCode::OK }))
            .route("/other-status", get(|| async { StatusCode::OK })),
    )
    .await;
    assert!(!client(&upstream.url).ready().await);
}

#[tokio::test]
async fn outer_router_preserves_gating_and_cache_headers() {
    let upstream = serve(
        Router::new()
            .route("/health", get(|| async { "ok" }))
            .route("/release/health", get(|| async { StatusCode::OK })),
    )
    .await;
    for enabled in [false, true] {
        let app = oteryn_gateway::router(client(&upstream.url), enabled, "v1.2.3".into());
        for (path, expected) in [
            ("/health", "{\"status\":\"ok\"}\n"),
            ("/ready", "{\"status\":\"ready\"}\n"),
            (
                "/version",
                "{\"service\":\"oteryn-game-gateway\",\"version\":\"v1.2.3\"}\n",
            ),
        ] {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .header("x-request-id", "safe-id")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), 200);
            assert_eq!(r.headers()["x-request-id"], "safe-id");
            assert_eq!(
                to_bytes(r.into_body(), 8192).await.unwrap().as_ref(),
                expected.as_bytes()
            );
        }
        for input in [
            b"".to_vec(),
            b"not json".to_vec(),
            b"{\"protocol_version\":2.0}".to_vec(),
            b"x".repeat(16385),
            wire::encode_request(&request()).unwrap(),
        ] {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/login?ticket=not-forwarded")
                        .body(axum::body::Body::from(input))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), 400);
            assert_eq!(
                r.headers()["cache-control"],
                "no-store, no-cache, must-revalidate, private"
            );
            assert_eq!(r.headers()["pragma"], "no-cache");
            assert_eq!(r.headers()["expires"], "0");
            assert_eq!(
                to_bytes(r.into_body(), 8192).await.unwrap().as_ref(),
                b"{\"error\":\"invalid_request\"}\n"
            );
        }
        if !enabled {
            let r = app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/login")
                        .body(axum::body::Body::from(
                            wire::encode_request(&request()).unwrap(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), 400);
        }
    }
}
#[test]
fn config_is_default_off_and_refuses_bad_upstreams_flags_and_timeouts() {
    let base = [
        ("OTERYN_PLATFORM_BASE_URL", "http://127.0.0.1:8080"),
        ("OTERYN_PLATFORM_SERVICE_TOKEN_FILE", "/tmp/synthetic-token"),
    ];
    let config = |extra: Option<(&str, &str)>| {
        Config::from_lookup(|key| {
            extra
                .filter(|(k, _)| *k == key)
                .map(|(_, v)| v.to_owned())
                .or_else(|| {
                    base.iter()
                        .find(|(k, _)| *k == key)
                        .map(|(_, v)| v.to_string())
                })
        })
    };
    let c = config(None).unwrap();
    assert!(!c.enabled);
    assert_eq!(c.timeout, Duration::from_secs(5));
    assert!(
        config(Some(("GATEWAY_NATIVE_LOGIN_ENABLED", "true")))
            .unwrap()
            .enabled
    );
    for pair in [
        ("OTERYN_PLATFORM_BASE_URL", "http://example.test"),
        ("OTERYN_PLATFORM_BASE_URL", "https://user:pass@example.test"),
        ("OTERYN_PLATFORM_BASE_URL", "https://example.test?q=1"),
        ("OTERYN_PLATFORM_BASE_URL", "https://example.test#f"),
        ("GATEWAY_NATIVE_LOGIN_ENABLED", "1"),
        ("GATEWAY_NATIVE_ADMISSION_TIMEOUT", "9s"),
        ("GATEWAY_REQUEST_TIMEOUT", "0s"),
        ("GATEWAY_REQUEST_TIMEOUT", "-1s"),
    ] {
        assert!(config(Some(pair)).is_err(), "{pair:?}");
    }
    assert!(oteryn_gateway::config::validate_url("http://[::1]:8080").is_ok());
    assert!(oteryn_gateway::config::validate_url("https://example.test/prefix").is_ok());
}

#[test]
fn protocol3_requires_both_environment_and_flag() {
    for (environment, allowed) in [
        (Some("testing"), true),
        (Some("preprod"), true),
        (Some("production"), false),
        (Some("unknown"), false),
        (None, false),
    ] {
        for flag in [None, Some("false"), Some("true")] {
            let config = Config::from_lookup(|key| {
                match key {
                    "OTERYN_PLATFORM_BASE_URL" => Some("http://127.0.0.1:8080"),
                    "OTERYN_PLATFORM_SERVICE_TOKEN_FILE" => Some("/tmp/synthetic-token"),
                    "GATEWAY_NATIVE_LOGIN_ENABLED" => Some("true"),
                    "GATEWAY_NATIVE_PROTOCOL3_ENABLED" => flag,
                    "OTERYN_ENV" => environment,
                    _ => None,
                }
                .map(str::to_owned)
            })
            .unwrap();
            assert_eq!(
                config.protocol3,
                allowed && flag == Some("true"),
                "{environment:?}, {flag:?}"
            );
            assert!(config.enabled);
        }
    }
}

#[tokio::test]
async fn production_config_refuses_protocol3_and_preserves_protocol2() {
    let login = request();
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let refused = Code::AuthenticationRequired;
    let refusal_body = serde_json::to_string(&refused.body(Some(&login.attempt_ref))).unwrap();
    let upstream = serve(Router::new().route(
        ISSUER_PATH,
        any(move || async move {
            observed.fetch_add(1, Ordering::SeqCst);
            (StatusCode::UNAUTHORIZED, refusal_body)
        }),
    ))
    .await;
    let config = Config::from_lookup(|key| match key {
        "OTERYN_PLATFORM_BASE_URL" => Some(upstream.url.clone()),
        "OTERYN_PLATFORM_SERVICE_TOKEN_FILE" => Some("/tmp/synthetic-token".into()),
        "GATEWAY_NATIVE_LOGIN_ENABLED" | "GATEWAY_NATIVE_PROTOCOL3_ENABLED" => Some("true".into()),
        "OTERYN_ENV" => Some("production".into()),
        _ => None,
    })
    .unwrap();
    let app = oteryn_gateway::router_with(
        client(&config.base_url),
        oteryn_gateway::Options {
            enabled: config.enabled,
            protocol3: config.protocol3,
            version: config.version,
        },
    );
    for (body, code, expected_calls) in [
        (
            include_bytes!(
                "../../../../docs/contracts/fixtures/native-gateway-protocol3-v1/login-request.json"
            )
            .to_vec(),
            Code::UnsupportedVersion,
            0,
        ),
        (wire::encode_request(&login).unwrap(), refused, 1),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::post("/v1/login")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), code.status());
        let body = to_bytes(response.into_body(), 8192).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap()["error"]["code"],
            code.name()
        );
        assert_eq!(calls.load(Ordering::SeqCst), expected_calls);
    }
}

#[test]
fn readme_describes_the_client_fixture_suite_and_source_budget() {
    let readme = include_str!("../README.md");
    assert!(
        readme.contains("tests/fixtures/game_client_native_login/SOURCE.md"),
        "document the provenance of the checked-in client fixtures"
    );
    assert!(
        readme.contains("30 requests per resolved source IP")
            && readme.contains("A trusted peer may supply exactly one IP in `X-Forwarded-For`")
            && !readme.contains("Forwarding headers never"),
        "describe both the rate limit and how its source is resolved"
    );
}

#[tokio::test]
async fn health_stays_ok_when_upstream_readiness_fails() {
    let app = oteryn_gateway::router(client("http://127.0.0.1:1"), false, "test".into());
    for (path, status, body) in [
        ("/health", 200, "{\"status\":\"ok\"}\n"),
        ("/ready", 503, "{\"status\":\"not_ready\"}\n"),
    ] {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(path)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), status);
        assert_eq!(
            to_bytes(r.into_body(), 8192).await.unwrap().as_ref(),
            body.as_bytes()
        );
    }
}

#[tokio::test]
async fn version_uses_the_go_outer_encoder_escaping() {
    let app = oteryn_gateway::router(client("http://127.0.0.1:1"), false, "<v>&".into());
    let r = app
        .oneshot(
            Request::builder()
                .uri("/version")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        to_bytes(r.into_body(), 8192).await.unwrap().as_ref(),
        b"{\"service\":\"oteryn-game-gateway\",\"version\":\"\\u003cv\\u003e\\u0026\"}\n"
    );
}

fn issuer_config(
    base_url: &str,
    token_file: &Path,
    ca_file: Option<&str>,
) -> Result<Config, String> {
    Config::from_lookup(|key| match key {
        "OTERYN_PLATFORM_BASE_URL" => Some(base_url.into()),
        "OTERYN_PLATFORM_SERVICE_TOKEN_FILE" => Some(token_file.to_str().unwrap().into()),
        "OTERYN_PLATFORM_ISSUER_CA_FILE" => ca_file.map(str::to_owned),
        _ => None,
    })
}

fn ca() -> CertifiedIssuer<'static, KeyPair> {
    let key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::new(Vec::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    CertifiedIssuer::self_signed(params, key).unwrap()
}

async fn serve_tls(app: Router, ca: &CertifiedIssuer<'_, KeyPair>) -> Server {
    let key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec!["localhost".into()])
        .unwrap()
        .signed_by(&key, ca)
        .unwrap();
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![leaf.der().clone()],
        PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
    )
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "https://localhost:{}",
        listener.local_addr().unwrap().port()
    );
    let task = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let Ok(stream) = acceptor.accept(stream).await else {
                continue;
            };
            let service = hyper_util::service::TowerToHyperService::new(app.clone());
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                .await;
        }
    });
    Server { url, task }
}

#[tokio::test]
async fn private_issuer_ca_verifies_chain_and_hostname_before_sending_bearer() {
    let dir = tempfile::tempdir().unwrap();
    let token_file = dir.path().join("token");
    write_token(&token_file, "synthetic-gateway-service-token\n");
    let ca_file = dir.path().join("issuer-ca.pem");
    let wrong_ca_file = dir.path().join("unrelated-ca.pem");
    let ca_cert = ca();
    std::fs::write(&ca_file, ca_cert.pem()).unwrap();
    std::fs::write(&wrong_ca_file, ca().pem()).unwrap();
    let ca_file = ca_file.to_str().unwrap();
    let login = request();
    let calls = Arc::new(AtomicUsize::new(0));
    let code = Code::AuthenticationRequired;
    let plain = serve(Router::new().route("/health", get(|| async { StatusCode::OK }))).await;
    let insecure_location = format!("{}/health", plain.url);
    let app = Router::new()
        .route("/health", get(|| async { StatusCode::OK }))
        .route(
            "/downgrade/health",
            get(move || async move { (StatusCode::FOUND, [("location", insecure_location)]) }),
        )
        .route(ISSUER_PATH, any(reply))
        .with_state(Reply {
            status: code.status(),
            body: serde_json::to_string(&code.body(Some(&login.attempt_ref))).unwrap(),
            calls: calls.clone(),
            expected: wire::encode_request(&login).unwrap(),
        });
    let server = serve_tls(app, &ca_cert).await;
    let client = |url, ca_file| {
        IssuerClient::from_config(&issuer_config(url, &token_file, ca_file).unwrap()).unwrap()
    };
    let trusted = client(&server.url, Some(ca_file));
    assert!(trusted.ready().await);
    assert_eq!(trusted.admit(&login).await.unwrap_err().code, code);

    let wrong_host = server.url.replace("localhost", "127.0.0.1");
    for rejected in [
        client(&server.url, Some(wrong_ca_file.to_str().unwrap())),
        client(&wrong_host, Some(ca_file)),
        client(&server.url, None),
    ] {
        assert!(!rejected.ready().await);
        assert_eq!(
            rejected.admit(&login).await.unwrap_err().code,
            Code::Unavailable
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let downgrade = format!("{}/downgrade", server.url);
    assert!(!client(&downgrade, Some(ca_file)).ready().await);
    assert!(client(&plain.url, None).ready().await);
}

#[test]
fn explicit_issuer_ca_refuses_bad_input_and_plain_http() {
    let dir = tempfile::tempdir().unwrap();
    let token_file = dir.path().join("token");
    write_token(&token_file, "synthetic-gateway-service-token");
    let ca_file = dir.path().join("issuer-ca.pem");
    let ca_path = Some(ca_file.to_str().unwrap());
    let https = "https://localhost:8080";
    let http = "http://127.0.0.1:8080";

    for bad_path in ["", "   "] {
        assert!(issuer_config(https, &token_file, Some(bad_path)).is_err());
    }
    assert!(issuer_config(http, &token_file, ca_path).is_err());
    let config = issuer_config(https, &token_file, ca_path).unwrap();
    assert!(IssuerClient::from_config(&config).is_err()); // File does not exist.

    let leaf = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let key = KeyPair::generate().unwrap();
    let mut bad_usage = CertificateParams::new(Vec::new()).unwrap();
    bad_usage.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    bad_usage.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    let bad_usage = bad_usage.self_signed(&key).unwrap();
    for invalid in [
        "",
        "not a PEM certificate",
        "-----BEGIN CERTIFICATE-----\n!bad!\n-----END CERTIFICATE-----\n",
        "-----BEGIN CERTIFICATE-----\nYWJj\n-----END CERTIFICATE-----\n",
        &leaf.cert.pem(),
        &bad_usage.pem(),
    ] {
        std::fs::write(&ca_file, invalid).unwrap();
        assert!(IssuerClient::from_config(&config).is_err());
    }
}

fn write_token(path: &std::path::Path, token: &str) {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(token.as_bytes())
        .unwrap();
}

#[tokio::test]
async fn ready_requires_the_configured_peer_and_recovers() -> Result<(), Box<dyn std::error::Error>>
{
    let calls = Arc::new(AtomicUsize::new(0));
    let peer = serve(
        Router::new()
            .route("/health", get(|| async { "ok" }))
            .route(
                "/release-protocol3/health",
                get({
                    let calls = calls.clone();
                    move |headers: axum::http::HeaderMap| async move {
                        if headers.get("authorization").and_then(|v| v.to_str().ok())
                            != Some("Bearer synthetic-gateway-service-token")
                        {
                            return StatusCode::UNAUTHORIZED;
                        }
                        match calls.fetch_add(1, Ordering::SeqCst) {
                            0 => StatusCode::SERVICE_UNAVAILABLE,
                            _ => StatusCode::OK,
                        }
                    }
                }),
            ),
    )
    .await;
    let app = oteryn_gateway::router_with(
        client(&peer.url),
        oteryn_gateway::Options {
            enabled: true,
            protocol3: true,
            version: String::new(),
        },
    );
    for status in [503, 200, 200] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/ready")
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), status);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    Ok(())
}
