//! Closed Game coin v2 transport. Wallet authorization and effects live in Wallet.
use crate::{
    canonical::{self, Value},
    guard::{self, IdentityMap, JsonRule, PublisherKey, RoutePolicy},
};
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Request,
    http::{Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use std::{future::Future, sync::Arc};

pub const GROUP: &str = "game-coins";
const MAX_REQUEST: usize = 1024;
const MAX_HISTORY: usize = 65_536;
const MAX_RESPONSE: usize = 2_048;
const DEPTH: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {
    Transfer,
    Offer,
    Settlement,
    Cancel,
}

impl Mutation {
    pub const fn suffix(self) -> &'static str {
        match self {
            Self::Transfer => "transfers",
            Self::Offer => "market/offers",
            Self::Settlement => "market/settlements",
            Self::Cancel => "market/cancellations",
        }
    }

    fn members(self) -> &'static [&'static str] {
        match self {
            Self::Transfer => &[
                "operation_id",
                "sender_account_id",
                "recipient_account_id",
                "amount",
                "intent_id",
                "session_id",
            ],
            Self::Offer => &[
                "operation_id",
                "seller_account_id",
                "amount",
                "gold_price",
                "intent_id",
                "session_id",
            ],
            Self::Settlement => &[
                "operation_id",
                "reservation_id",
                "buyer_account_id",
                "amount",
            ],
            Self::Cancel => &["operation_id", "seller_account_id", "reservation_id"],
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Route {
    Mutation(Mutation),
    Operation,
    Balance,
    History,
}

pub struct Call {
    pub route: Route,
    pub suffix: String,
    pub query: Option<String>,
    pub publisher: PublisherKey,
    pub bytes: Vec<u8>,
    pub value: Value,
}

impl std::fmt::Debug for Call {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Call")
            .field("route", &self.route)
            .finish_non_exhaustive()
    }
}

pub fn router<F, Fut>(enabled: bool, identities: IdentityMap, execute: F) -> Router
where
    F: Fn(Call) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Response> + Send + 'static,
{
    let policy = RoutePolicy {
        enabled,
        group: GROUP.into(),
        max_body_bytes: MAX_REQUEST,
        max_json_depth: DEPTH,
        json: JsonRule::Object,
    };
    let mut app = Router::new();
    for route in [
        Route::Mutation(Mutation::Transfer),
        Route::Mutation(Mutation::Offer),
        Route::Mutation(Mutation::Settlement),
        Route::Mutation(Mutation::Cancel),
        Route::Operation,
        Route::Balance,
        Route::History,
    ] {
        let run = execute.clone();
        let handler = move |request| dispatch(route, request, run);
        let (suffix, method) = match route {
            Route::Mutation(mutation) => (mutation.suffix(), post(handler)),
            Route::Operation => ("operations/{operation_id}", get(handler)),
            Route::Balance => ("accounts/{account_id}/balance", get(handler)),
            Route::History => ("accounts/{account_id}/history", get(handler)),
        };
        app = app.route(&format!("/internal/v2/coins/{suffix}"), method);
    }
    guard::protect(app, Arc::new(identities), policy).layer(middleware::from_fn(adapt))
}

#[derive(Clone)]
struct GetBody(Arc<std::sync::Mutex<Option<Body>>>);

async fn adapt(mut request: Request, next: Next) -> Response {
    if request.method() == Method::GET {
        let (parts, body) = request.into_parts();
        request = Request::from_parts(parts, Body::from("{}"));
        request
            .extensions_mut()
            .insert(GetBody(Arc::new(std::sync::Mutex::new(Some(body)))));
        request.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        request.headers_mut().remove(header::CONTENT_LENGTH);
    }
    let response = next.run(request).await;
    match response.status() {
        StatusCode::BAD_REQUEST
        | StatusCode::PAYLOAD_TOO_LARGE
        | StatusCode::UNSUPPORTED_MEDIA_TYPE => invalid(),
        _ => adapt_unavailable(response),
    }
}

pub fn unavailable_adapter(router: Router) -> Router {
    router.layer(middleware::from_fn(
        |request: Request, next: Next| async move { adapt_unavailable(next.run(request).await) },
    ))
}

fn adapt_unavailable(response: Response) -> Response {
    match response.status() {
        // The guard emits a bare refusal. Wallet replies already carry canonical JSON.
        StatusCode::SERVICE_UNAVAILABLE
            if !response.headers().contains_key(header::CONTENT_TYPE) =>
        {
            result(StatusCode::SERVICE_UNAVAILABLE, "unavailable")
        }
        _ => response,
    }
}

async fn dispatch<F, Fut>(route: Route, request: Request, execute: F) -> Response
where
    F: Fn(Call) -> Fut,
    Fut: Future<Output = Response>,
{
    match decode(route, request).await {
        Some(call) => execute(call).await,
        None => invalid(),
    }
}

async fn decode(route: Route, request: Request) -> Option<Call> {
    let (mut parts, body) = request.into_parts();
    let publisher = parts.extensions.remove::<PublisherKey>()?;
    let value = parts.extensions.remove::<Value>()?;
    let query = parts.uri.query().map(str::to_owned);
    let suffix = parts
        .uri
        .path()
        .strip_prefix("/internal/v2/coins/")?
        .to_owned();
    let bytes = if let Route::Mutation(mutation) = route {
        let Value::Object(members) = &value else {
            return None;
        };
        if query.is_some()
            || members
                .iter()
                .map(|(key, _)| key.as_str())
                .ne(mutation.members().iter().copied())
        {
            return None;
        }
        let bytes = to_bytes(body, MAX_REQUEST).await.ok()?;
        if bytes.contains(&b'\\') || canonical::encode(&value).ok()?.as_slice() != bytes {
            return None;
        }
        bytes.to_vec()
    } else {
        let original = parts.extensions.remove::<GetBody>()?;
        let body = original.0.lock().ok()?.take()?;
        if !to_bytes(body, 1).await.ok()?.is_empty()
            || (!matches!(route, Route::History) && query.is_some())
        {
            return None;
        }
        Vec::new()
    };
    Some(Call {
        route,
        suffix,
        query,
        publisher,
        bytes,
        value,
    })
}

pub fn text(value: impl ToString) -> Value {
    Value::String(value.to_string())
}

pub fn object(fields: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    Value::Object(
        fields
            .into_iter()
            .map(|(name, value)| (name.into(), value))
            .collect(),
    )
}

pub fn response(status: StatusCode, value: &Value, history: bool) -> Response {
    let limit = if history { MAX_HISTORY } else { MAX_RESPONSE };
    match canonical::encode(value) {
        Ok(bytes) if bytes.len() <= limit => raw_response(status, bytes),
        _ => raw_response(
            StatusCode::SERVICE_UNAVAILABLE,
            b"{\"result\":\"unavailable\"}".to_vec(),
        ),
    }
}

fn raw_response(status: StatusCode, bytes: Vec<u8>) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        bytes,
    )
        .into_response()
}

pub fn result(status: StatusCode, code: &str) -> Response {
    response(status, &object([("result", text(code))]), false)
}

pub fn indeterminate(operation_id: impl ToString) -> Response {
    response(
        StatusCode::SERVICE_UNAVAILABLE,
        &object([
            ("result", text("indeterminate")),
            ("operation_id", text(operation_id)),
        ]),
        false,
    )
}

pub fn invalid() -> Response {
    result(StatusCode::UNPROCESSABLE_ENTITY, "invalid")
}

/// Receipt bytes are committed with the mutation. Replay only changes the
/// outer result member, leaving the original receipt byte-for-byte intact.
pub fn receipt(bytes: Vec<u8>, replayed: bool) -> Response {
    if bytes.len() > MAX_RESPONSE - 30 {
        return result(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    }
    let mut body = if replayed {
        b"{\"result\":\"replay\",\"receipt\":".to_vec()
    } else {
        b"{\"result\":\"ok\",\"receipt\":".to_vec()
    };
    body.extend(bytes);
    body.push(b'}');
    raw_response(StatusCode::OK, body)
}
