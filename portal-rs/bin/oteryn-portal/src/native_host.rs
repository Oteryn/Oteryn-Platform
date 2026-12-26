//! The direct TLS listener of native clients, when it has its own public name.
//!
//! With `OTERYN_NATIVE_TLS_HOST` the listener answers only that name. It serves
//! the machine paths of native clients itself and sends browser pages to the
//! public website, so a client needs one platform address. Without the variable
//! the listener is unchanged and must stay private.
use axum::{
    Router,
    extract::{Request, State},
    http::{HeaderValue, Method, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use oteryn_web::staff_host::{NativeOrigin, canonical_authority, matches};

const HOST: &str = "OTERYN_NATIVE_TLS_HOST";
const PUBLIC_ORIGIN: &str = "OTERYN_PUBLIC_ORIGIN";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NativeHost {
    host: String,
    website: String,
}

impl NativeHost {
    /// `None` when the listener has no public name of its own.
    pub(crate) fn parse(lookup: impl Fn(&str) -> Option<String>) -> Result<Option<Self>, String> {
        let Some(raw) = lookup(HOST).filter(|value| !value.trim().is_empty()) else {
            return Ok(None);
        };
        let host = canonical_authority(&raw)
            .filter(|host| *host == raw)
            .ok_or_else(|| format!("{HOST} must be one lower-case host name"))?;
        // Uri discards fragments when parsing, so reject those from the raw origin.
        let public = lookup(PUBLIC_ORIGIN)
            .filter(|origin| !origin.contains('#'))
            .and_then(|origin| origin.parse::<Uri>().ok())
            .filter(|origin| {
                origin.scheme_str() == Some("https")
                    && origin.path() == "/"
                    && origin.query().is_none()
            })
            .and_then(|origin| canonical_authority(origin.authority()?.as_str()))
            .ok_or_else(|| format!("{HOST} needs an https {PUBLIC_ORIGIN}"))?;
        let staff = lookup("OTERYN_ADMIN_HOST").and_then(|host| canonical_authority(&host));
        if host == public || staff.as_ref() == Some(&host) {
            return Err(format!(
                "{HOST} must differ from the website and staff hosts"
            ));
        }
        Ok(Some(Self {
            host,
            website: format!("https://{public}"),
        }))
    }

    pub(crate) fn from_env() -> Result<Option<Self>, String> {
        Self::parse(|key| std::env::var(key).ok())
    }
}

pub(crate) fn apply(app: Router, host: Option<NativeHost>) -> Router {
    match host {
        Some(host) => app.layer(middleware::from_fn_with_state(host, boundary)),
        None => app,
    }
}

/// The paths the edge also serves on the machine host, plus the liveness probe.
fn machine_path(path: &str) -> bool {
    matches!(
        path,
        "/oauth/token" | "/v1/client/directory" | "/v1/client/channel-probes" | "/healthz"
    ) || path.starts_with("/api/v1/")
        || path.starts_with("/updates/")
}

/// Never answered here, not even with a redirect.
fn private_path(path: &str) -> bool {
    ["/internal", "/metrics", "/release"].iter().any(|root| {
        path.strip_prefix(root)
            .is_some_and(|tail| tail.is_empty() || tail.starts_with('/'))
    })
}

async fn boundary(State(native): State<NativeHost>, mut request: Request, next: Next) -> Response {
    let uri = request.uri();
    // Absolute-form targets name a second authority; clients send origin-form.
    if uri.authority().is_some() || !matches(request.headers(), &native.host) {
        return StatusCode::MISDIRECTED_REQUEST.into_response();
    }
    let path = uri.path();
    if machine_path(path) {
        request
            .extensions_mut()
            .insert(NativeOrigin(format!("https://{}", native.host).into()));
        return next.run(request).await;
    }
    if private_path(path) || !matches!(*request.method(), Method::GET | Method::HEAD) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let target = uri.path_and_query().map_or("/", |target| target.as_str());
    let Ok(location) = HeaderValue::from_str(&format!("{}{target}", native.website)) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        StatusCode::TEMPORARY_REDIRECT,
        [
            (header::LOCATION, location),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            (
                header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            ),
        ],
    )
        .into_response()
}

#[cfg(test)]
mod tests;
