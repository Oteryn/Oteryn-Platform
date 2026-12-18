//! Synchronizer tokens for browser mutations, with independent origin checks.
use crate::session::BrowserSession;
use axum::{
    body::{Body, to_bytes},
    extract::Request,
    http::{Method, StatusCode, header},
};
use subtle::ConstantTimeEq;

/// Empty API exemptions by default. Entries match exact method and path and require JSON.
/// Origins are deployment-configured HTTP(S) origins (scheme, host, optional port).
#[derive(Clone, Debug, Default)]
pub struct CsrfConfig {
    pub trusted_origins: Vec<String>,
    pub api_allow_list: Vec<(Method, String)>,
}

/// Normalize an HTTPS host and optional port for routing and serialized origins.
pub fn https_authority(value: &str) -> Option<String> {
    let url = parse_origin_url("https", value)?;
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    })
}

fn parse_origin_url(scheme: &str, value: &str) -> Option<url::Url> {
    let authority: axum::http::uri::Authority = value.parse().ok()?;
    if authority.host().is_empty()
        || value.contains('@')
        || (authority.port().is_none() && value != authority.host())
    {
        return None;
    }
    url::Url::parse(&format!("{scheme}://{authority}")).ok()
}

fn normalize_configured_origin(value: &str) -> Option<String> {
    let (scheme, authority) = value.split_once("://")?;
    let scheme: axum::http::uri::Scheme = scheme.parse().ok()?;
    if !matches!(scheme.as_str(), "http" | "https") {
        return None;
    }
    let authority = authority.strip_suffix('/').unwrap_or(authority);
    let url = parse_origin_url(scheme.as_str(), authority)?;
    Some(url.origin().ascii_serialization())
}

/// Apply the origin and fetch-metadata checks without reading a body.
pub fn verify_origin(
    headers: &axum::http::HeaderMap,
    trusted_origins: &[String],
) -> Result<(), StatusCode> {
    if let Some(site) = headers.get("sec-fetch-site") {
        match site.to_str() {
            Ok("same-origin" | "none") => {}
            _ => return Err(StatusCode::FORBIDDEN),
        }
    }
    if headers.get_all(header::ORIGIN).iter().count() > 1 {
        return Err(StatusCode::FORBIDDEN);
    }
    if let Some(origin) = headers.get(header::ORIGIN) {
        let origin = origin.to_str().map_err(|_| StatusCode::FORBIDDEN)?;
        let uri: axum::http::Uri = origin.parse().map_err(|_| StatusCode::FORBIDDEN)?;
        if !matches!(uri.scheme_str(), Some("https" | "http"))
            || uri.authority().is_none()
            || uri.path() != "/"
            || uri.query().is_some()
            || !trusted_origins.iter().any(|configured| {
                normalize_configured_origin(configured).as_deref() == Some(origin)
            })
        {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    Ok(())
}

/// Request evidence emitted after a browser mutation passes token and origin verification.
#[derive(Clone, Copy)]
pub struct Verified([u8; 32]);

impl Verified {
    pub fn matches_session(self, session_hash: &[u8; 32]) -> bool {
        bool::from(self.0.ct_eq(session_hash))
    }
}

impl std::fmt::Debug for Verified {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Verified").finish_non_exhaustive()
    }
}

/// Opt a browser route into localized CSRF refusal pages.
#[derive(Clone, Copy, Debug)]
pub struct LocalizedRefusal;
/// Maximum bytes the CSRF verifier may buffer from a URL-encoded form.
/// A route can set this extension before session middleware and give its
/// form extractor the same limit. Other routes use the shared default.
#[derive(Clone, Copy, Debug)]
pub struct FormBodyLimit(pub usize);

pub async fn verify(
    config: &CsrfConfig,
    session: &BrowserSession,
    request: &mut Request,
) -> Result<(), StatusCode> {
    request.extensions_mut().remove::<Verified>();
    if matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS | Method::TRACE
    ) {
        return Ok(());
    }
    let json = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(';').next() == Some("application/json"));
    if request.uri().path().starts_with("/api/")
        && json
        && config
            .api_allow_list
            .iter()
            .any(|(method, path)| method == request.method() && path == request.uri().path())
    {
        return Ok(());
    }
    let mut sites = request.headers().get_all("sec-fetch-site").iter();
    let site = sites.next();
    if sites.next().is_some()
        || site.is_some_and(|value| !matches!(value.to_str(), Ok("same-origin" | "none")))
    {
        return Err(StatusCode::FORBIDDEN);
    }
    if request.headers().get_all(header::ORIGIN).iter().count() > 1 {
        return Err(StatusCode::FORBIDDEN);
    }
    // Verification pages suppress the bearer URL with Referrer-Policy: no-referrer.
    // Browsers then send a null Origin even for the same-origin confirmation form.
    // Require browser-confirmed same-origin provenance and the usual CSRF token.
    if let Some(origin) = request.headers().get(header::ORIGIN)
        && !(origin == "null"
            && request.method() == Method::POST
            && site.is_some_and(|value| value == "same-origin")
            && crate::verify::is_verification_path(request.uri().path()))
    {
        let origin = origin.to_str().map_err(|_| StatusCode::FORBIDDEN)?;
        let uri: axum::http::Uri = origin.parse().map_err(|_| StatusCode::FORBIDDEN)?;
        if !matches!(uri.scheme_str(), Some("https" | "http"))
            || uri.authority().is_none()
            || uri.path() != "/"
            || uri.query().is_some()
            || !config.trusted_origins.iter().any(|configured| {
                normalize_configured_origin(configured).as_deref() == Some(origin)
            })
        {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    let (expected, session_hash) = session.csrf_proof().await.ok_or(StatusCode::FORBIDDEN)?;
    let headers = request.headers().get_all("x-csrf-token");
    if headers.iter().count() > 1 {
        return Err(StatusCode::FORBIDDEN);
    }
    let supplied = if let Some(value) = headers.iter().next() {
        value
            .to_str()
            .map_err(|_| StatusCode::FORBIDDEN)?
            .to_owned()
    } else {
        let form = request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.split(';').next() == Some("application/x-www-form-urlencoded"));
        if !form {
            return Err(StatusCode::FORBIDDEN);
        }
        let limit = request
            .extensions()
            .get::<FormBodyLimit>()
            .map_or(crate::MAX_BODY_BYTES, |limit| limit.0);
        let body = std::mem::replace(request.body_mut(), Body::empty());
        let bytes = to_bytes(body, limit)
            .await
            .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
        let fields: Vec<(String, String)> =
            serde_urlencoded::from_bytes(&bytes).map_err(|_| StatusCode::BAD_REQUEST)?;
        *request.body_mut() = Body::from(bytes);
        let mut tokens = fields.iter().filter(|(key, _)| key == "_csrf");
        let token = tokens.next().ok_or(StatusCode::FORBIDDEN)?.1.clone();
        if tokens.next().is_some() {
            return Err(StatusCode::FORBIDDEN);
        }
        token
    };
    if supplied.len() != 64 || !bool::from(expected.as_bytes().ct_eq(supplied.as_bytes())) {
        return Err(StatusCode::FORBIDDEN);
    }
    request.extensions_mut().insert(Verified(session_hash));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{https_authority, verify_origin};
    use axum::http::{HeaderMap, HeaderValue, StatusCode, header};

    const BROWSER_ORIGIN: HeaderValue = HeaderValue::from_static("https://portal.example.test");

    #[test]
    fn configured_origins_match_browser_serialization() {
        for (configured, browser) in [
            (
                "https://portal.example.test:443",
                "https://portal.example.test",
            ),
            ("http://localhost:80", "http://localhost"),
            (
                "https://Portal.Example.test:8443/",
                "https://portal.example.test:8443",
            ),
            ("http://localhost:443", "http://localhost:443"),
            ("https://[0:0:0:0:0:0:0:1]:443", "https://[::1]"),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::ORIGIN, HeaderValue::from_static(browser));
            assert_eq!(
                verify_origin(&headers, &[configured.into()]),
                Ok(()),
                "{configured}"
            );
        }
    }

    #[test]
    fn configured_origin_normalization_preserves_refusals() {
        let mut headers = HeaderMap::new();
        headers.insert(header::ORIGIN, BROWSER_ORIGIN);
        for configured in [
            "http://portal.example.test:80",
            "https://other.example.test:443",
            "https://portal.example.test:8443",
            "https://portal.example.test:",
            "https://portal.example.test:65536",
            "https://user@portal.example.test:443",
            "https://@portal.example.test:443",
            "https://portal.example.test:443/path",
            "https://portal.example.test:443/a/..",
            "https://portal.example.test:443/?",
            "https://portal.example.test:443/#fragment",
        ] {
            assert_eq!(
                verify_origin(&headers, &[configured.into()]),
                Err(StatusCode::FORBIDDEN),
                "{configured}"
            );
        }

        let trusted = ["https://portal.example.test:443".to_owned()];
        for origin in [
            "null",
            "https://portal.example.test/",
            "https://portal.example.test/#fragment",
            "https://portal.example.test:443",
            "https://portal.example.test https://other.example.test",
        ] {
            headers.insert(header::ORIGIN, HeaderValue::from_static(origin));
            assert_eq!(
                verify_origin(&headers, &trusted),
                Err(StatusCode::FORBIDDEN),
                "{origin}"
            );
        }

        headers.insert(header::ORIGIN, BROWSER_ORIGIN);
        headers.insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        assert_eq!(verify_origin(&headers, &trusted), Ok(()));
        headers.append(header::ORIGIN, BROWSER_ORIGIN);
        assert_eq!(
            verify_origin(&headers, &trusted),
            Err(StatusCode::FORBIDDEN)
        );
        headers.insert(header::ORIGIN, BROWSER_ORIGIN);
        headers.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        assert_eq!(
            verify_origin(&headers, &trusted),
            Err(StatusCode::FORBIDDEN)
        );
    }

    #[test]
    fn https_authority_matches_browser_serialization() {
        for (configured, browser) in [
            ("Staff.Example.test:443", "staff.example.test"),
            ("[0:0:0:0:0:0:0:1]:443", "[::1]"),
            ("[::ffff:192.0.2.1]:8443", "[::ffff:c000:201]:8443"),
        ] {
            assert_eq!(https_authority(configured).as_deref(), Some(browser));
            assert_eq!(https_authority(browser).as_deref(), Some(browser));
        }
        for invalid in [
            "staff.example.test:",
            "user@staff.example.test",
            "staff.example.test:65536",
        ] {
            assert_eq!(https_authority(invalid), None);
        }
    }
}
