//! Only mount this router on the internal TLS listener. Headers never establish
//! peer identity; the listener must supply the shared VerifiedClient extension.
use super::*;
use ::http::{StatusCode, header};
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    middleware::{self, Next},
    response::Response,
    routing::post,
};
use oteryn_internal_api::guard::{
    self, Binding, Identity, IdentityMap, JsonRule, PublisherKey, RoutePolicy, VerifiedClient,
};
use oteryn_wallet::{AccountStateReader, AuditHook, TransferBlockCheck, native_intent};
use std::sync::Arc;
use tower::ServiceExt;

pub const GROUP: &str = "products-entitlements-store";
pub const BALANCE_PATH: &str = "/internal/v1/products-entitlements/store/balance/read";
pub const HISTORY_PATH: &str = "/internal/v1/products-entitlements/store/history/read";
pub const PURCHASE_PATH: &str = "/internal/v1/products-entitlements/store/purchases";

pub const PURCHASE_V2_PATH: &str = "/internal/v2/products-entitlements/store/purchases";
pub const INTENT_V2_PATH: &str = "/internal/v2/products-entitlements/store/intents";
const PURCHASE_V2_LIMIT: usize = 1536;

#[derive(Clone)]
struct PurchaseCatalog(String);

struct HttpState<A, B, H, C> {
    purchases: Arc<Purchases<A, B, H, C>>,
    authenticate: Router,
    native_wire: bool,
}
impl<A, B, H, C> Clone for HttpState<A, B, H, C> {
    fn clone(&self) -> Self {
        Self {
            purchases: self.purchases.clone(),
            authenticate: self.authenticate.clone(),
            native_wire: self.native_wire,
        }
    }
}
/// Supply every other configured internal-purpose binding, excluding Store.
/// This factory adds the single configured Store identity and fails closed on
/// overlaps, including another identity registered under the Store group.
pub fn router<A, B, H, C>(purchases: Purchases<A, B, H, C>, others: Vec<Binding>) -> Router
where
    A: AccountStateReader + 'static,
    B: TransferBlockCheck + 'static,
    H: AuditHook + 'static,
    C: Accounts + 'static,
{
    routes(purchases, others, false, |_, _, _| Router::new()).0
}

pub async fn router_with_native<A, B, H, C>(
    purchases: Purchases<A, B, H, C>,
    others: Vec<Binding>,
    wire_enabled: bool,
    auth: impl native_intent::Authenticator,
) -> Router
where
    A: AccountStateReader + 'static,
    B: TransferBlockCheck + 'static,
    H: AuditHook + 'static,
    C: Accounts + 'static,
{
    let (router, state) = routes(
        purchases,
        others,
        wire_enabled,
        |purchases, identities, enabled| {
            native_intent::issuer(
                INTENT_V2_PATH,
                GROUP,
                enabled,
                identities,
                auth,
                move |auth, req| {
                    let purchases = purchases.clone();
                    async move {
                        if let Err(error) = purchases.peer_limit().await {
                            return failure(error);
                        }
                        match purchases.issue_native(auth, req).await {
                            Ok(response) => response,
                            Err(error) => failure(error),
                        }
                    }
                },
            )
        },
    );
    // Pin while idle as well as during requests. A listener started before
    // its revision is active can acquire the pin on its first fresh request.
    if state.native_wire
        && state.purchases.settings().selected_v2().is_some()
        && state.purchases.ensure_native_catalog().await.is_err()
    {
        tracing::warn!("native Store catalog pin unavailable at listener setup");
    }
    router
}

fn routes<A, B, H, C>(
    purchases: Purchases<A, B, H, C>,
    mut others: Vec<Binding>,
    wire_enabled: bool,
    issuer: impl FnOnce(Arc<Purchases<A, B, H, C>>, IdentityMap, bool) -> Router,
) -> (Router, HttpState<A, B, H, C>)
where
    A: AccountStateReader + 'static,
    B: TransferBlockCheck + 'static,
    H: AuditHook + 'static,
    C: Accounts + 'static,
{
    let settings = purchases.settings();
    let identity = Identity::san(&settings.peer_identity);
    let valid = settings.valid() && identity.is_ok() && others.iter().all(|b| b.group != GROUP);
    if let Ok(identity) = identity {
        others.push(Binding {
            identity,
            group: GROUP.into(),
        });
    }
    let map = IdentityMap::new(others);
    let enabled = valid && map.is_ok();
    let identities = Arc::new(map.unwrap_or_default());
    // A body-independent authentication probe uses the shared public guard API.
    // It copies only trusted TLS provenance. This lets the peer budget precede
    // transport/canonical validation without consuming the actual request body.
    let authenticate = guard::protect(
        Router::new().route("/", post(|| async { StatusCode::NO_CONTENT })),
        identities.clone(),
        RoutePolicy {
            enabled,
            group: GROUP.into(),
            max_body_bytes: 2,
            max_json_depth: 4,
            json: JsonRule::Object,
        },
    );
    let state = HttpState {
        purchases: Arc::new(purchases.with_native_wire(enabled && wire_enabled)),
        authenticate,
        native_wire: enabled && wire_enabled,
    };
    let issuer = issuer(
        state.purchases.clone(),
        (*identities).clone(),
        enabled && wire_enabled,
    );
    let mut routes = Router::new();
    for (path, max, enabled) in [
        (BALANCE_PATH, 512, enabled),
        (HISTORY_PATH, 512, enabled),
        (PURCHASE_PATH, 1024, enabled),
        (PURCHASE_V2_PATH, PURCHASE_V2_LIMIT, enabled && wire_enabled),
    ] {
        let route = guard::protect(
            Router::new().route(path, post(handle::<A, B, H, C>)),
            identities.clone(),
            RoutePolicy {
                enabled,
                group: GROUP.into(),
                max_body_bytes: max,
                max_json_depth: 4,
                json: JsonRule::Object,
            },
        );
        routes = routes.merge(route);
    }
    let routes = routes
        .with_state(state.clone())
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            peer::<A, B, H, C>,
        ))
        .layer(middleware::from_fn(no_store))
        .merge(issuer.layer(middleware::from_fn_with_state(
            state.clone(),
            peer::<A, B, H, C>,
        )));
    (routes, state)
}
async fn peer<A, B, H, C>(
    State(state): State<HttpState<A, B, H, C>>,
    mut request: Request,
    next: Next,
) -> Response
where
    A: AccountStateReader + 'static,
    B: TransferBlockCheck + 'static,
    H: AuditHook + 'static,
    C: Accounts + 'static,
{
    let issuer = request.uri().path() == INTENT_V2_PATH;
    let v2 = issuer || request.uri().path() == PURCHASE_V2_PATH;
    if v2 && !state.native_wire {
        return guard::failure(StatusCode::SERVICE_UNAVAILABLE);
    }
    let mut probe = Request::new(Body::from("{}"));
    *probe.method_mut() = ::http::Method::POST;
    probe.headers_mut().insert(
        header::CONTENT_TYPE,
        ::http::HeaderValue::from_static("application/json"),
    );
    if let Some(client) = request.extensions().get::<VerifiedClient>() {
        probe.extensions_mut().insert(client.clone());
    }
    let auth = match state.authenticate.oneshot(probe).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    if auth.status() != StatusCode::NO_CONTENT {
        return auth;
    }
    if v2 {
        let Some(capability) = state.purchases.settings().selected_v2() else {
            return failure(Error::Unavailable);
        };
        if issuer {
            return match capability.verify_header(request.headers()) {
                Ok(()) => next.run(request).await,
                Err(error) => failure(error),
            };
        }
        let catalog = match capability.header_catalog(request.headers()) {
            Ok(catalog) => PurchaseCatalog(catalog.to_owned()),
            Err(error) => return failure(error),
        };
        request.extensions_mut().insert(catalog);
    }
    if let Err(error) = state.purchases.peer_limit().await {
        return failure(error);
    }
    if let Err(error) = normalize_transport(&mut request) {
        return guard::failure(error);
    }
    let mut response = next.run(request).await;
    // Only an oversized Content-Length is 413. A collected body over its bound
    // is a malformed message, including a stream without Content-Length.
    if response.status() == StatusCode::PAYLOAD_TOO_LARGE {
        *response.status_mut() = StatusCode::BAD_REQUEST;
    }
    response
}
fn normalize_transport(request: &mut Request) -> Result<(), StatusCode> {
    let max = body_limit(request.uri().path());
    let headers = request.headers_mut();
    if headers.get_all(header::CONTENT_LENGTH).iter().count() > 1 {
        return Err(StatusCode::BAD_REQUEST);
    }
    if let Some(length) = headers.get(header::CONTENT_LENGTH) {
        let length = length.to_str().map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
        if !(length == "0"
            || (length.len() <= 10
                && !length.starts_with('0')
                && length.bytes().all(|b| b.is_ascii_digit())))
            || length.parse::<usize>().map_or(true, |n| n > max)
        {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
    }
    // Match the reference's media-type parameters and case-insensitive identity
    // encoding. Ambiguous duplicate headers remain errors in the shared guard.
    for name in [header::CONTENT_TYPE, header::CONTENT_ENCODING] {
        if headers.get_all(&name).iter().count() == 1
            && let Some(value) = headers.get(&name).and_then(|v| v.to_str().ok())
        {
            let normalized = if name == header::CONTENT_TYPE {
                value
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase()
            } else {
                value.trim().to_ascii_lowercase()
            };
            if let Ok(value) = ::http::HeaderValue::from_str(&normalized) {
                headers.insert(name, value);
            }
        }
    }
    Ok(())
}
fn body_limit(path: &str) -> usize {
    match path {
        PURCHASE_PATH => 1024,
        PURCHASE_V2_PATH => PURCHASE_V2_LIMIT,
        _ => 512,
    }
}

async fn no_store(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    if response.status() != StatusCode::OK {
        *response.body_mut() = Body::empty();
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        ::http::HeaderValue::from_static("no-store"),
    );
    response
}
fn failure(error: Error) -> Response {
    let status = match error {
        Error::Invalid => StatusCode::BAD_REQUEST,
        Error::Unauthorized => StatusCode::UNAUTHORIZED,
        Error::UnknownAccount => StatusCode::NOT_FOUND,
        Error::Conflict => StatusCode::CONFLICT,
        Error::Limited(_) => StatusCode::TOO_MANY_REQUESTS,
        Error::Unavailable | Error::Funding(_) => StatusCode::SERVICE_UNAVAILABLE,
    };
    let mut response = guard::failure(status);
    if let Error::Limited(seconds) = error
        && let Ok(value) = ::http::HeaderValue::from_str(&seconds.max(1).to_string())
    {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}
async fn handle<A, B, H, C>(
    State(state): State<HttpState<A, B, H, C>>,
    request: Request,
) -> Response
where
    A: AccountStateReader + 'static,
    B: TransferBlockCheck + 'static,
    H: AuditHook + 'static,
    C: Accounts + 'static,
{
    let path = request.uri().path().to_owned();
    let publisher = request.extensions().get::<PublisherKey>().cloned();
    if path == PURCHASE_V2_PATH && request.uri().query().is_some() {
        return failure(Error::Invalid);
    }
    let (mut parts, body) = request.into_parts();
    let catalog = parts.extensions.remove::<PurchaseCatalog>();
    let max = body_limit(&path);
    let raw = match to_bytes(body, max).await {
        Ok(raw) => raw,
        Err(_) => return failure(Error::Invalid),
    };
    let result = match path.as_str() {
        PURCHASE_PATH => state.purchases.purchase(&raw).await,
        PURCHASE_V2_PATH => match (publisher, catalog) {
            (Some(publisher), Some(PurchaseCatalog(catalog))) => {
                state
                    .purchases
                    .purchase_native(&raw, publisher.as_bytes(), &catalog)
                    .await
            }
            _ => Err(Error::Unauthorized),
        },
        _ => state.purchases.read(&raw, path == HISTORY_PATH).await,
    };
    match result {
        Ok(bytes) => {
            let mut response = Response::new(Body::from(bytes));
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                ::http::HeaderValue::from_static("application/json"),
            );
            response
        }
        Err(error) => failure(error),
    }
}
