use super::*;
use axum::{
    body::to_bytes,
    http::{HeaderName, Request as HttpRequest},
    response::{AppendHeaders, IntoResponse},
    routing::get,
};
use tower::ServiceExt;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const PL: &str = "Serwer testowy. Płatności są na niby, a konta i postacie mogą zostać usunięte w każdej chwili.";
const EN: &str =
    "Test server. Payments are not real, and accounts and characters can be deleted at any time.";
const HTML: &str = "text/html; charset=utf-8";
const PAGE: &str = "<!doctype html><html><head><title>T</title></head><body class=\"op-theme\"><a class=\"op-skip\" href=\"#main\">Skip</a><main id=\"main\">x</main></body></html>";

fn page(status: StatusCode, content_type: &'static str, body: &'static str) -> Response {
    (status, [(header::CONTENT_TYPE, content_type)], body).into_response()
}

fn router() -> Router {
    let robots = HeaderName::from_static(ROBOTS);
    let (double, strict) = (robots.clone(), robots);
    Router::new()
        .route("/", get(|| async { page(StatusCode::OK, HTML, PAGE) }))
        .route(
            "/english",
            get(|| async {
                (
                    [
                        (header::CONTENT_TYPE, HTML),
                        (header::CONTENT_LANGUAGE, "en"),
                    ],
                    PAGE,
                )
            }),
        )
        .route(
            "/account",
            get(|| async { page(StatusCode::OK, HTML, PAGE) }),
        )
        .route(
            "/admin",
            get(|| async { page(StatusCode::FORBIDDEN, HTML, PAGE) }),
        )
        .route(
            "/broken",
            get(|| async { page(StatusCode::INTERNAL_SERVER_ERROR, HTML, PAGE) }),
        )
        .route(
            "/api",
            get(|| async { page(StatusCode::OK, "application/json", "{\"a\":\"<body>\"}") }),
        )
        .route(
            "/fragment",
            get(|| async { page(StatusCode::OK, HTML, "<div>fragment</div>") }),
        )
        .route(
            "/moved",
            get(|| async { page(StatusCode::SEE_OTHER, HTML, PAGE) }),
        )
        .route(
            "/encoded",
            get(|| async {
                (
                    [
                        (header::CONTENT_TYPE, HTML),
                        (header::CONTENT_ENCODING, "gzip"),
                    ],
                    PAGE,
                )
            }),
        )
        .route(
            "/large",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, HTML)],
                    format!("<body>{}", "x".repeat(BUFFER_LIMIT)),
                )
            }),
        )
        .route(
            "/double",
            get(move || {
                let robots = double.clone();
                async move {
                    (
                        AppendHeaders([(robots.clone(), "index, follow"), (robots, "nofollow")]),
                        "ok",
                    )
                }
            }),
        )
        .route(
            "/strict",
            get(move || {
                let robots = strict.clone();
                async move { ([(robots, "noindex, nofollow")], "ok") }
            }),
        )
}

async fn read(enabled: bool, path: &str) -> Result<(StatusCode, HeaderMap, String)> {
    let response = apply(router(), enabled)
        .oneshot(HttpRequest::get(path).body(Body::empty())?)
        .await?;
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, 2 * BUFFER_LIMIT).await?;
    Ok((
        parts.status,
        parts.headers,
        String::from_utf8(bytes.to_vec())?,
    ))
}

fn robots(headers: &HeaderMap) -> Vec<&str> {
    headers
        .get_all(ROBOTS)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect()
}

const PATHS: [&str; 13] = [
    "/",
    "/english",
    "/account",
    "/admin",
    "/broken",
    "/api",
    "/fragment",
    "/moved",
    "/encoded",
    "/large",
    "/double",
    "/strict",
    "/missing",
];

#[tokio::test]
async fn off_leaves_bodies_and_headers_unchanged() -> Result {
    for path in PATHS {
        let response = router()
            .oneshot(HttpRequest::get(path).body(Body::empty())?)
            .await?;
        let (parts, body) = response.into_parts();
        let body = to_bytes(body, 2 * BUFFER_LIMIT).await?;
        let (status, headers, off) = read(false, path).await?;
        assert_eq!(status, parts.status, "{path}");
        assert_eq!(headers, parts.headers, "{path}");
        assert_eq!(off.as_bytes(), body.as_ref(), "{path}");
    }
    Ok(())
}

#[tokio::test]
async fn on_marks_every_response_with_one_noindex_header() -> Result {
    for path in PATHS {
        let (_, headers, _) = read(true, path).await?;
        let values = robots(&headers);
        assert_eq!(values.len(), 1, "{path}");
        assert!(
            values.iter().all(|value| value.contains("noindex")),
            "{path}"
        );
    }
    for path in ["/double", "/strict"] {
        let (_, headers, _) = read(true, path).await?;
        assert_eq!(robots(&headers), ["noindex, nofollow"], "{path}");
    }
    Ok(())
}

#[tokio::test]
async fn on_puts_the_strip_first_in_the_body_of_every_document() -> Result {
    for (path, status, text) in [
        ("/", StatusCode::OK, PL),
        ("/english", StatusCode::OK, EN),
        ("/account", StatusCode::OK, PL),
        ("/admin", StatusCode::FORBIDDEN, PL),
        ("/broken", StatusCode::INTERNAL_SERVER_ERROR, PL),
    ] {
        let (actual, headers, body) = read(true, path).await?;
        assert_eq!(actual, status, "{path}");
        let strip = format!(
            "<body class=\"op-theme\"><div class=\"op-test-notice\" role=\"note\">{text}</div><a class=\"op-skip\""
        );
        assert!(body.contains(&strip), "{path}: {body}");
        assert_eq!(body.matches("op-test-notice\" role").count(), 1, "{path}");
        assert!(body.contains(&format!("{STYLESHEET}</head>")), "{path}");
        if let Some(length) = headers.get(header::CONTENT_LENGTH) {
            assert_eq!(length.to_str()?.parse::<usize>()?, body.len(), "{path}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn on_leaves_other_bodies_alone() -> Result {
    for path in [
        "/api",
        "/fragment",
        "/moved",
        "/encoded",
        "/large",
        "/double",
        "/strict",
        "/missing",
    ] {
        let (_, _, off) = read(false, path).await?;
        let (_, _, on) = read(true, path).await?;
        assert_eq!(on, off, "{path}");
    }
    Ok(())
}

#[test]
fn the_body_tag_is_found_past_quoted_text_and_without_a_head() {
    let inserted = insert("<bodyguard></bodyguard><BODY data-a='x>y'>z", "en");
    assert!(inserted.is_some_and(|page| {
        page.starts_with("<bodyguard></bodyguard><link ")
            && page.ends_with(&format!(
                "<BODY data-a='x>y'><div class=\"op-test-notice\" role=\"note\">{EN}</div>z"
            ))
    }));
    assert!(insert("<bodyguard>", "en").is_none());
    assert!(include_str!("../../../static/css/test-notice.css").contains(".op-test-notice {"));
}
