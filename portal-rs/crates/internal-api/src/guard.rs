//! Route-local Axum middleware; transport provenance never comes from headers.
use crate::canonical::{self, Shape};
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::Response,
};
use std::sync::Arc;
use subtle::{Choice, ConstantTimeEq};

const MAX_DNS_SAN_BYTES: usize = 253;
const MAX_OPAQUE_SAN_BYTES: usize = 128;

/// Validate the ASCII DNS presentation without a trailing root dot.
fn valid_dns_san(san: &str) -> bool {
    (1..=MAX_DNS_SAN_BYTES).contains(&san.len())
        && san.split('.').all(|label| {
            let label = label.as_bytes();
            (1..=63).contains(&label.len())
                && label[0].is_ascii_alphanumeric()
                && label[label.len() - 1].is_ascii_alphanumeric()
                && label
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        })
}

/// SPKI SHA-256 or an exact SAN from a verified certificate.
#[derive(Debug, Clone)]
pub struct Identity {
    kind: u8,
    bytes: [u8; MAX_DNS_SAN_BYTES],
    len: u8,
}
impl Identity {
    pub fn spki_sha256(fingerprint: [u8; 32]) -> Self {
        let mut bytes = [0; MAX_DNS_SAN_BYTES];
        bytes[..32].copy_from_slice(&fingerprint);
        Self {
            kind: 0,
            bytes,
            len: 32,
        }
    }
    /// Exact SAN text for callers that also support opaque identities.
    pub fn san(san: &str) -> Result<Self, ConfigError> {
        if san.len() > MAX_DNS_SAN_BYTES {
            return Err(ConfigError);
        }
        if san
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
        {
            return Self::dns_san(san);
        }
        if san.len() > MAX_OPAQUE_SAN_BYTES || !san.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
            return Err(ConfigError);
        }
        Ok(Self::san_bytes(san))
    }

    /// Exact identity of a DNS SAN, validated at the certificate boundary.
    pub fn dns_san(san: &str) -> Result<Self, ConfigError> {
        if !valid_dns_san(san) {
            return Err(ConfigError);
        }
        Ok(Self::san_bytes(san))
    }

    fn san_bytes(san: &str) -> Self {
        let mut bytes = [0; MAX_DNS_SAN_BYTES];
        bytes[..san.len()].copy_from_slice(san.as_bytes());
        Self {
            kind: 1,
            bytes,
            len: san.len() as u8,
        }
    }
    fn matches(&self, other: &Self) -> Choice {
        self.kind.ct_eq(&other.kind) & self.len.ct_eq(&other.len) & self.bytes.ct_eq(&other.bytes)
    }
}
/// Constant-time: kind, length and padded bytes are always all compared.
impl PartialEq for Identity {
    fn eq(&self, other: &Self) -> bool {
        bool::from(self.matches(other))
    }
}
impl Eq for Identity {}
/// Only the trusted connection adapter may insert this extension, after verifying
/// the certificate chain, TLS 1.3 and HTTP/1.1. Never populate from public headers.
#[derive(Debug, Clone)]
pub struct VerifiedClient(Option<Identity>);
impl VerifiedClient {
    /// Trusted composition refusal, carried through route-local admission probes.
    /// This sentinel never grants peer provenance or permission.
    pub fn invalid_configuration() -> Self {
        Self(None)
    }

    pub fn from_verified_tls13_http11(identity: Identity) -> Self {
        Self(Some(identity))
    }
}
/// Authenticated publisher key, inserted only after all existing guard checks pass.
#[derive(Clone, Debug)]
pub struct PublisherKey(Vec<u8>);
impl PublisherKey {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}
/// Purpose-specific group; Store and Premium must use distinct names even though
/// both URLs share the products-entitlements prefix.
#[derive(Debug, Clone)]
pub struct Binding {
    pub identity: Identity,
    pub group: String,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigError;
impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid or overlapping internal identity configuration")
    }
}
impl std::error::Error for ConfigError {}
/// Duplicate identities fail closed, including duplicates within one purpose.
#[derive(Debug, Clone, Default)]
pub struct IdentityMap(Vec<Binding>);
impl IdentityMap {
    pub fn new(bindings: Vec<Binding>) -> Result<Self, ConfigError> {
        for (index, binding) in bindings.iter().enumerate() {
            if binding.group.is_empty() || binding.group.len() > 128 || !binding.group.is_ascii() {
                return Err(ConfigError);
            }
            for previous in &bindings[..index] {
                if bool::from(binding.identity.matches(&previous.identity)) {
                    return Err(ConfigError);
                }
            }
        }
        Ok(Self(bindings))
    }
    /// Routing hint only. The destination guard must still check configuration
    /// and authorize the peer before consuming a body or invoking a handler.
    pub fn peer_in_group(&self, client: &VerifiedClient, group: &str) -> bool {
        client
            .0
            .as_ref()
            .is_some_and(|identity| self.permits(identity, group))
    }
    fn has_group(&self, group: &str) -> bool {
        self.0.iter().any(|binding| binding.group == group)
    }
    fn permits(&self, identity: &Identity, group: &str) -> bool {
        // Scan every binding: identity bytes and match position never cause an
        // early exit. Fixed-size padded inputs include kind and original length.
        let mut allowed = Choice::from(0);
        for binding in &self.0 {
            allowed |= identity.matches(&binding.identity)
                & Choice::from(u8::from(binding.group == group));
        }
        bool::from(allowed)
    }
}
#[derive(Debug, Clone, Copy)]
pub enum JsonRule {
    /// Premium requests permit member order and insignificant whitespace.
    Object,
    Canonical(&'static Shape),
    /// Route-specific object decoder that enforces uniqueness and the supplied depth bound.
    ValidatedObject(fn(&[u8], usize) -> bool),
}
/// Flags default off; group configuration and positive body bounds are required.
#[derive(Debug, Clone)]
pub struct RoutePolicy {
    pub enabled: bool,
    pub group: String,
    pub max_body_bytes: usize,
    pub max_json_depth: usize,
    pub json: JsonRule,
}
impl Default for RoutePolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            group: String::new(),
            max_body_bytes: 0,
            max_json_depth: 4,
            json: JsonRule::Object,
        }
    }
}
#[derive(Debug, Clone)]
struct Guard {
    identities: Arc<IdentityMap>,
    policy: RoutePolicy,
}
/// Mount separately for routes with different purpose, limit, shape or flag.
pub fn protect<S: Clone + Send + Sync + 'static>(
    router: Router<S>,
    identities: Arc<IdentityMap>,
    policy: RoutePolicy,
) -> Router<S> {
    protect_peer(validate_body(router, policy.clone()), identities, policy)
}
/// Internal router-composition probe: stop after configuration and peer checks.
/// Never inserted from wire input; lets a version selector reuse the facility's
/// exact admission policy without decoding a body or invoking its handler.
#[derive(Clone, Debug)]
pub struct PeerAdmissionProbe;
/// Apply configuration and peer refusals before caller middleware and body work.
pub fn protect_peer<S: Clone + Send + Sync + 'static>(
    router: Router<S>,
    identities: Arc<IdentityMap>,
    policy: RoutePolicy,
) -> Router<S> {
    router.route_layer(middleware::from_fn_with_state(
        Guard { identities, policy },
        check_peer,
    ))
}
/// Validate encoding after caller admission middleware.
pub fn validate_body<S: Clone + Send + Sync + 'static>(
    router: Router<S>,
    policy: RoutePolicy,
) -> Router<S> {
    router.route_layer(middleware::from_fn_with_state(policy, check_body))
}
/// Peer failures: empty body, no challenge, diagnostics or application headers.
pub fn failure(status: StatusCode) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    response
}
fn single_header(
    headers: &HeaderMap,
    name: header::HeaderName,
) -> Result<Option<&str>, StatusCode> {
    let mut values = headers.get_all(name).iter();
    let first = values.next();
    if values.next().is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    first
        .map(|v| v.to_str().map_err(|_| StatusCode::BAD_REQUEST))
        .transpose()
}
/// Check HTTP framing and the declared length before polling the request body.
pub fn transport(headers: &HeaderMap, policy: &RoutePolicy) -> Result<(), StatusCode> {
    if single_header(headers, header::CONTENT_TYPE)? != Some("application/json")
        || headers.contains_key(header::TRANSFER_ENCODING)
        || !matches!(
            single_header(headers, header::CONTENT_ENCODING)?,
            None | Some("identity")
        )
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    if let Some(length) = single_header(headers, header::CONTENT_LENGTH)? {
        if matches!(
            policy.group.as_str(),
            crate::playerdata::PROGRESS_GROUP
                | crate::playerdata::ITEMS_GROUP
                | crate::playerdata::sessions::GROUP
        ) && (length.is_empty()
            || !length.bytes().all(|b| b.is_ascii_digit())
            || (length.len() > 1 && length.starts_with('0')))
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        let valid = length == "0"
            || (length.len() <= 10
                && !length.starts_with('0')
                && length.bytes().all(|b| b.is_ascii_digit()));
        if !valid
            || length
                .parse::<usize>()
                .map_or(true, |n| n > policy.max_body_bytes)
        {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
    }
    Ok(())
}
async fn check_peer(State(guard): State<Guard>, request: Request, next: Next) -> Response {
    let policy = &guard.policy;
    if request
        .extensions()
        .get::<VerifiedClient>()
        .is_some_and(|client| client.0.is_none())
        || !policy.enabled
        || policy.max_body_bytes == 0
        || !(2..=128).contains(&policy.max_json_depth)
        || !guard.identities.has_group(&policy.group)
    {
        return failure(StatusCode::SERVICE_UNAVAILABLE);
    }
    if !request
        .extensions()
        .get::<VerifiedClient>()
        .is_some_and(|client| guard.identities.peer_in_group(client, &policy.group))
    {
        return failure(StatusCode::UNAUTHORIZED);
    }
    if request.extensions().get::<PeerAdmissionProbe>().is_some() {
        return failure(StatusCode::NO_CONTENT);
    }
    let (mut parts, body) = request.into_parts();
    if let Some(identity) = parts
        .extensions
        .get::<VerifiedClient>()
        .and_then(|client| client.0.as_ref())
    {
        let mut key = vec![identity.kind, identity.len];
        key.extend_from_slice(&identity.bytes[..usize::from(identity.len)]);
        parts.extensions.insert(PublisherKey(key));
    }
    next.run(Request::from_parts(parts, body)).await
}
pub async fn check_body(
    State(policy): State<RoutePolicy>,
    request: Request,
    next: Next,
) -> Response {
    if let Err(status) = transport(request.headers(), &policy) {
        return failure(status);
    }
    let (mut parts, body) = request.into_parts();
    // Limit collection itself, including streams without Content-Length.
    let bytes = match to_bytes(body, policy.max_body_bytes).await {
        Ok(bytes) => bytes,
        Err(error) => {
            use std::error::Error;
            let too_large = error
                .source()
                .is_some_and(|source| source.is::<http_body_util::LengthLimitError>());
            return failure(if too_large {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::BAD_REQUEST
            });
        }
    };
    let decoded = match policy.json {
        JsonRule::Object => {
            canonical::decode(&bytes, policy.max_body_bytes, policy.max_json_depth).map(Some)
        }
        JsonRule::Canonical(shape) => {
            canonical::decode_canonical(&bytes, policy.max_body_bytes, policy.max_json_depth, shape)
                .map(Some)
        }
        JsonRule::ValidatedObject(validate) => {
            if !validate(&bytes, policy.max_json_depth) {
                return failure(StatusCode::BAD_REQUEST);
            }
            Ok(None)
        }
    };
    match decoded {
        Ok(Some(value)) => {
            parts.extensions.insert(value);
        }
        Ok(None) => {}
        Err(_) => return failure(StatusCode::BAD_REQUEST),
    }
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_lengths_distinguish_bad_syntax_from_oversize()
    -> Result<(), axum::http::header::InvalidHeaderValue> {
        for group in [
            "playerdata-journal-sessions",
            "playerdata-journal-items",
            "playerdata-journal-progress",
        ] {
            let policy = RoutePolicy {
                enabled: true,
                group: group.into(),
                max_body_bytes: 1024,
                max_json_depth: 9,
                json: JsonRule::Object,
            };
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, "application/json".parse()?);
            for (length, expected) in [
                ("2", Ok(())),
                ("1024", Ok(())),
                ("02", Err(StatusCode::BAD_REQUEST)),
                ("+2", Err(StatusCode::BAD_REQUEST)),
                ("", Err(StatusCode::BAD_REQUEST)),
                ("1025", Err(StatusCode::PAYLOAD_TOO_LARGE)),
                (
                    "99999999999999999999999",
                    Err(StatusCode::PAYLOAD_TOO_LARGE),
                ),
            ] {
                headers.insert(header::CONTENT_LENGTH, length.parse()?);
                assert_eq!(
                    transport(&headers, &policy),
                    expected,
                    "{group}: {length:?}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn dns_san_boundaries() -> Result<(), ConfigError> {
        let prefix = format!("{}.{}.{}", "a".repeat(63), "b".repeat(63), "c".repeat(63));
        let max = format!("{prefix}.{}", "d".repeat(61));
        assert_eq!(max.len(), 253);
        let san = Identity::dns_san(&max)?;
        assert_eq!(san, Identity::san(&max)?);
        let different = format!("{prefix}.{}e", "d".repeat(60));
        assert_ne!(san, Identity::san(&different)?);
        let too_long = format!("{max}d");
        assert_eq!(too_long.len(), 254);
        let long_label = format!("{}.test", "a".repeat(64));
        for invalid in [&too_long, &long_label] {
            assert!(Identity::san(invalid).is_err());
            assert!(Identity::dns_san(invalid).is_err());
        }
        for invalid in [
            "a..test", "a.test.", ".test", "-a.test", "a-.test", "a_b.test", "*.test", "a b.test",
        ] {
            assert!(Identity::dns_san(invalid).is_err(), "{invalid}");
        }
        assert!(Identity::dns_san("urn:test:peer").is_err());
        assert!(Identity::san("urn:test:peer").is_ok());
        Ok(())
    }
}
