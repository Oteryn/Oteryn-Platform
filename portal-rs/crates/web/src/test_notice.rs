//! `OTERYN_TEST_SERVER_NOTICE=true`: every response is `noindex`, and every HTML
//! document starts its body with a strip that says this is a test server.

use axum::{
    Router,
    body::Body,
    extract::Request,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::Response,
};

/// Larger documents keep their body and receive the header only.
const BUFFER_LIMIT: usize = 2 * 1024 * 1024;
const ROBOTS: &str = "x-robots-tag";
const STYLESHEET: &str = "<link rel=\"stylesheet\" href=\"/static/css/test-notice.css\">";

/// Adds the notice to every route and fallback of `router`. When not `enabled`
/// the router is returned untouched, so nothing is buffered or changed.
pub fn apply(router: Router, enabled: bool) -> Router {
    if enabled {
        router.layer(middleware::from_fn(notice))
    } else {
        router
    }
}

async fn notice(request: Request, next: Next) -> Response {
    let fallback = crate::document_language(request.uri(), request.headers()).code();
    let mut response = next.run(request).await;
    forbid_indexing(response.headers_mut());
    if !is_document(&response) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let bytes = match crate::decoration::buffer(body, BUFFER_LIMIT, None).await {
        Ok(bytes) => bytes,
        Err(body) => return Response::from_parts(parts, body),
    };
    let lang = match parts
        .headers
        .get(header::CONTENT_LANGUAGE)
        .map(HeaderValue::as_bytes)
    {
        Some(b"en") => "en",
        Some(b"pl") => "pl",
        _ => fallback,
    };
    match std::str::from_utf8(&bytes)
        .ok()
        .and_then(|page| insert(page, lang))
    {
        Some(page) => {
            parts.headers.remove(header::CONTENT_LENGTH);
            Response::from_parts(parts, Body::from(page))
        }
        None => Response::from_parts(parts, Body::from(bytes)),
    }
}

/// Leaves exactly one `X-Robots-Tag` that says `noindex`.
fn forbid_indexing(headers: &mut HeaderMap) {
    let says = |value: &str, wanted: &str| {
        value
            .split(',')
            .any(|directive| directive.trim().eq_ignore_ascii_case(wanted))
    };
    let count = headers.get_all(ROBOTS).iter().count();
    let values: Vec<&str> = headers
        .get_all(ROBOTS)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect();
    if count == 1 && values.iter().any(|value| says(value, "noindex")) {
        return;
    }
    let value = if values
        .iter()
        .any(|value| says(value, "nofollow") || says(value, "none"))
    {
        "noindex, nofollow"
    } else {
        "noindex"
    };
    headers.insert(ROBOTS, HeaderValue::from_static(value));
}

/// A complete (not partial or redirected) HTML response whose body can be read.
fn is_document(response: &Response) -> bool {
    let status = response.status();
    (status.is_success() || status.is_client_error() || status.is_server_error())
        && status != StatusCode::PARTIAL_CONTENT
        && !response.headers().contains_key(header::CONTENT_ENCODING)
        && response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|value| value.as_bytes().starts_with(b"text/html"))
}

/// Puts the strip first in the body. `None` for fragments without a `<body` tag.
fn insert(page: &str, lang: &str) -> Option<String> {
    // ASCII lowercasing keeps every byte offset.
    let lower = page.to_ascii_lowercase();
    let (body, after) = body_tag(&lower)?;
    let styles = lower[..body].find("</head>").unwrap_or(body);
    let text = oteryn_ui::text(lang, "test-server-notice");
    Some(format!(
        "{}{STYLESHEET}{}<div class=\"op-test-notice\" role=\"note\">{text}</div>{}",
        &page[..styles],
        &page[styles..after],
        &page[after..]
    ))
}

/// Start of the opening body tag and the offset just past its closing `>`.
fn body_tag(lower: &str) -> Option<(usize, usize)> {
    let start = lower.match_indices("<body").map(|(at, _)| at).find(|at| {
        lower[at + "<body".len()..]
            .starts_with(|next: char| next.is_ascii_whitespace() || next == '>' || next == '/')
    })?;
    let mut quote = None;
    for (at, byte) in lower.bytes().enumerate().skip(start) {
        match (quote, byte) {
            (Some(open), _) if byte == open => quote = None,
            (Some(_), _) => {}
            (None, b'"' | b'\'') => quote = Some(byte),
            (None, b'>') => return Some((start, at + 1)),
            (None, _) => {}
        }
    }
    None
}

#[cfg(test)]
#[path = "test_notice_tests.rs"]
mod tests;
