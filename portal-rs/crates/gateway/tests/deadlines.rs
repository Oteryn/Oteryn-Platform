use oteryn_gateway::{BODY_DEADLINE, Options, SHUTDOWN_DEADLINE, issuer::IssuerClient};
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[tokio::test]
async fn incomplete_socket_bodies_expire_and_shutdown_drains_within_bound() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let issuer = IssuerClient::new(
        "http://127.0.0.1:1",
        "synthetic-test-service-token".into(),
        Duration::from_secs(20),
        Duration::from_secs(20),
    )?;
    let app = oteryn_gateway::router_with(
        issuer,
        Options {
            enabled: true,
            protocol3: true,
            version: "test".into(),
        },
    );
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(oteryn_gateway::serve_until(listener, app, async {
        let _ = stopped.await;
    }));
    let mut clients = vec![];
    for path in ["/v1/login", "/v1/recover", "/v1/recover/revoke"] {
        let mut client = TcpStream::connect(address).await?;
        client
            .write_all(
                format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 200\r\n\r\n{{\"protocol_version\":2")
                    .as_bytes(),
            )
            .await?;
        clients.push((path, client));
    }
    let started = std::time::Instant::now();
    for (path, mut client) in clients {
        let mut response = vec![];
        tokio::time::timeout(
            BODY_DEADLINE + Duration::from_secs(2),
            client.read_to_end(&mut response),
        )
        .await??;
        let response = String::from_utf8(response)?;
        let (headers, body) = response
            .split_once("\r\n\r\n")
            .ok_or("missing HTTP response header terminator")?;
        let mut headers = headers.split("\r\n");
        if path == "/v1/login" {
            assert_eq!(headers.next(), Some("HTTP/1.1 503 Service Unavailable"));
            assert_eq!(
                body,
                concat!(
                    r#"{"protocol_version":2,"error":{"code":"NATIVE_LOGIN_UNAVAILABLE","public_class":"TEMPORARILY_UNAVAILABLE"},"attempt_ref":null}"#,
                    "\n",
                )
            );
        } else {
            assert_eq!(headers.next(), Some("HTTP/1.1 408 Request Timeout"));
            assert_eq!(body, "");
        }
        let headers: Vec<_> = headers.collect();
        assert!(headers.contains(&"connection: close"));
        assert!(headers.contains(&"cache-control: no-store, no-cache, must-revalidate, private"));
    }
    assert!(started.elapsed() < BODY_DEADLINE + Duration::from_secs(2));
    // An incomplete header never reaches router middleware; it must not hold shutdown.
    let mut headers = TcpStream::connect(address).await?;
    headers
        .write_all(b"POST /v1/login HTTP/1.1\r\nHost:")
        .await?;
    let _ = stop.send(());
    tokio::time::timeout(SHUTDOWN_DEADLINE + Duration::from_secs(1), server).await???;
    Ok(())
}

#[tokio::test]
async fn shutdown_aborts_and_closes_stalled_connections() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let notify = entered.clone();
    let app = axum::Router::new().route(
        "/",
        axum::routing::get(move || {
            let notify = notify.clone();
            async move {
                notify.notify_one();
                std::future::pending::<axum::http::StatusCode>().await
            }
        }),
    );
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(oteryn_gateway::serve_until(listener, app, async {
        let _ = stopped.await;
    }));
    let mut client = TcpStream::connect(address).await?;
    client
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await?;
    tokio::time::timeout(Duration::from_secs(1), entered.notified()).await?;
    let _ = stop.send(());
    tokio::time::timeout(SHUTDOWN_DEADLINE + Duration::from_secs(1), server).await???;
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(1), client.read_to_end(&mut response)).await??;
    assert!(response.is_empty());
    Ok(())
}

#[tokio::test]
async fn full_request_deadline_bounds_a_stalled_upstream() -> TestResult {
    use tower::ServiceExt;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let upstream = tokio::spawn(async move {
        let (socket, _) = listener.accept().await?;
        let _socket = socket;
        std::future::pending::<std::io::Result<()>>().await
    });
    let issuer = IssuerClient::new(
        &format!("http://{address}"),
        "synthetic-test-service-token".into(),
        Duration::from_secs(20),
        Duration::from_secs(20),
    )?;
    let app = oteryn_gateway::router(issuer, true, "test".into());
    let result = tokio::time::timeout(
        oteryn_gateway::REQUEST_DEADLINE + Duration::from_secs(1),
        app.oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/login")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(include_str!(
                    "fixtures/game_client_native_login/request.json"
                )))?,
        ),
    )
    .await;
    upstream.abort();
    assert_eq!(result??.status(), axum::http::StatusCode::REQUEST_TIMEOUT);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn readiness_uses_its_configured_probe_budget() -> TestResult {
    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{Request, StatusCode},
        routing::get,
    };
    use tower::ServiceExt;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let upstream = Router::new().route(
        "/release/health",
        get({
            let entered = entered.clone();
            let release = release.clone();
            move || async move {
                entered.notify_one();
                release.notified().await;
                StatusCode::OK
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await });
    let issuer = IssuerClient::new(
        &format!("http://{address}"),
        "synthetic-test-service-token".into(),
        Duration::from_secs(5),
        Duration::from_secs(20),
    )?;
    let app = oteryn_gateway::router(issuer, true, "test".into());
    for (elapsed, expected, body) in [
        (15, StatusCode::OK, b"{\"status\":\"ready\"}\n".as_slice()),
        (
            21,
            StatusCode::SERVICE_UNAVAILABLE,
            b"{\"status\":\"not_ready\"}\n".as_slice(),
        ),
    ] {
        let request = app
            .clone()
            .oneshot(Request::builder().uri("/ready").body(Body::empty())?);
        let probe = tokio::spawn(request);
        entered.notified().await;
        tokio::time::advance(Duration::from_secs(elapsed)).await;
        // Let the deadline fire before the upstream is released or asserted.
        tokio::task::yield_now().await;
        if elapsed == 15 {
            release.notify_one();
        }
        let response = probe.await??;
        assert_eq!(response.status(), expected);
        assert_eq!(to_bytes(response.into_body(), 128).await?.as_ref(), body);
    }
    server.abort();
    Ok(())
}
