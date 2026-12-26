use super::*;
use axum::{body::Body, http::Request as HttpRequest};
use tower::ServiceExt;

const NATIVE: &str = "login.example.test";
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn settings<'a>(
    host: &'a str,
    origin: &'a str,
    staff: &'a str,
) -> impl Fn(&str) -> Option<String> + 'a {
    move |key| {
        let value = match key {
            HOST => host,
            PUBLIC_ORIGIN => origin,
            "OTERYN_ADMIN_HOST" => staff,
            _ => return None,
        };
        (!value.is_empty()).then(|| value.to_owned())
    }
}

fn app() -> TestResult<Router> {
    let native = NativeHost::parse(settings(
        NATIVE,
        "https://www.example.test",
        "staff.example.test",
    ))?;
    assert!(native.is_some());
    Ok(apply(Router::new().fallback(|| async { "portal" }), native))
}

async fn answer(
    method: &str,
    target: &str,
    hosts: &[&str],
) -> TestResult<(StatusCode, Option<String>)> {
    let mut request = HttpRequest::builder().method(method).uri(target);
    for host in hosts {
        request = request.header(header::HOST, *host);
    }
    let response = app()?.oneshot(request.body(Body::empty())?).await?;
    let location = response
        .headers()
        .get(header::LOCATION)
        .map(|value| value.to_str().map(str::to_owned))
        .transpose()?;
    Ok((response.status(), location))
}

#[tokio::test]
async fn machine_paths_reach_the_portal_only_under_the_native_name() -> TestResult {
    for (method, path) in [
        ("POST", "/oauth/token"),
        ("POST", "/api/v1/game-auth/device-sessions"),
        ("POST", "/api/v1/game-auth/tickets"),
        ("GET", "/api/v1/native-account/premium"),
        ("GET", "/v1/client/directory"),
        ("POST", "/v1/client/channel-probes"),
        ("GET", "/updates/test/root.json"),
        ("GET", "/healthz"),
    ] {
        for host in [NATIVE, "login.example.test:443", "LOGIN.example.test"] {
            assert_eq!(
                answer(method, path, &[host]).await?,
                (StatusCode::OK, None),
                "{path}"
            );
        }
        for hosts in [
            &["staff.example.test"][..],
            &["www.example.test"],
            &["login.example.test:8443"],
            &["127.0.0.1"],
            &[NATIVE, "staff.example.test"],
            &[],
        ] {
            assert_eq!(
                answer(method, path, hosts).await?,
                (StatusCode::MISDIRECTED_REQUEST, None),
                "{path} {hosts:?}"
            );
        }
    }
    assert_eq!(
        answer("GET", "https://staff.example.test/healthz", &[NATIVE])
            .await?
            .0,
        StatusCode::MISDIRECTED_REQUEST
    );
    Ok(())
}

#[tokio::test]
async fn browser_pages_go_to_the_website_and_keep_path_and_query() -> TestResult {
    for target in [
        "/oauth/authorize?client_id=a&state=b%20c",
        "/oauth/challenge?id=1",
        "/pl/account/characters/create",
        "/",
        "//evil.example/x",
        "/admin",
    ] {
        for method in ["GET", "HEAD"] {
            assert_eq!(
                answer(method, target, &[NATIVE]).await?,
                (
                    StatusCode::TEMPORARY_REDIRECT,
                    Some(format!("https://www.example.test{target}"))
                )
            );
        }
        assert_eq!(
            answer("POST", target, &[NATIVE]).await?,
            (StatusCode::NOT_FOUND, None)
        );
    }
    Ok(())
}

#[tokio::test]
async fn private_paths_are_never_answered() -> TestResult {
    for path in [
        "/metrics",
        "/metrics/x",
        "/release/worker",
        "/internal",
        "/internal/v1/game-auth/native-admissions",
        "/internal/v2/game-public/watermark",
    ] {
        for method in ["GET", "POST"] {
            assert_eq!(
                answer(method, path, &[NATIVE]).await?,
                (StatusCode::NOT_FOUND, None),
                "{path}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn without_a_name_the_listener_is_unchanged() -> TestResult {
    assert_eq!(NativeHost::parse(settings("", "", ""))?, None);
    let response = apply(Router::new().fallback(|| async { "portal" }), None)
        .oneshot(HttpRequest::get("/metrics").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    Ok(())
}

#[test]
fn a_malformed_or_shared_name_is_refused() {
    let origin = "https://www.example.test";
    for host in [
        "https://login.example.test",
        "Login.example.test",
        "login.example.test:443",
        "login.example.test/x",
        "a b",
        "www.example.test",
        "staff.example.test",
    ] {
        assert!(
            NativeHost::parse(settings(host, origin, "staff.example.test")).is_err(),
            "{host}"
        );
    }
    for origin in [
        "",
        "http://www.example.test",
        "https://www.example.test/x",
        "https://www.example.test/#x",
        "https://user@www.example.test",
    ] {
        assert!(
            NativeHost::parse(settings(NATIVE, origin, "")).is_err(),
            "{origin}"
        );
    }
}

#[test]
fn serve_applies_the_name_to_the_native_listener_only() -> Result<(), &'static str> {
    let (before, after) = include_str!("../main.rs")
        .split_once("devices::tls::start(app.clone())")
        .ok_or("missing native listener")?;
    let (_, native) = before
        .rsplit_once("let native_listener = {")
        .ok_or("missing native block")?;
    assert!(native.contains("native_host::apply(native.track(app.clone()), native_host)"));
    assert!(!after.contains("native_host::apply("));
    Ok(())
}

#[tokio::test]
async fn machine_requests_carry_the_native_origin() -> TestResult {
    let native = NativeHost::parse(settings(NATIVE, "https://www.example.test", ""))?;
    let app = apply(
        Router::new().fallback(|origin: Option<axum::Extension<NativeOrigin>>| async move {
            origin.map_or_else(String::new, |origin| origin.0.0.to_string())
        }),
        native,
    );
    let request = HttpRequest::builder()
        .uri("/api/v1/native-account/coin-purchases/orders")
        .header(header::HOST, NATIVE)
        .body(Body::empty())?;
    let response = app.oneshot(request).await?;
    let body = axum::body::to_bytes(response.into_body(), 256).await?;
    assert_eq!(&body[..], b"https://login.example.test");
    Ok(())
}
