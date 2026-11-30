//! Private v2 market restore transport. Wallet owns scope and effect checks.
use crate::{
    canonical::{self, Value},
    coins_v2,
    guard::{self, IdentityMap, JsonRule, PublisherKey, RoutePolicy},
};
use axum::{
    Router,
    body::to_bytes,
    extract::Request,
    http::{Method, StatusCode},
    response::Response,
    routing::{get, post},
};
use std::{future::Future, sync::Arc};

const MAX_BODY: usize = 8192;
const MAX_FENCE_BODY: usize = 128 * 1024;
const DEPTH: usize = 4;

#[derive(Clone, Copy, Debug)]
pub enum Route {
    Inventory,
    Intent,
    ReserveTake,
    Outcome,
    Fence,
    Reopen,
    NoSettlement,
    Reverse,
}

#[derive(Debug)]
pub struct Call {
    pub route: Route,
    pub publisher: PublisherKey,
    pub query: Option<String>,
    pub body: Option<Value>,
}

pub fn router<F, Fut>(enabled: bool, identities: IdentityMap, execute: F) -> Router
where
    F: Fn(Call) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Response> + Send + 'static,
{
    let policy = RoutePolicy {
        enabled,
        group: coins_v2::GROUP.into(),
        max_body_bytes: MAX_BODY,
        max_json_depth: DEPTH,
        json: JsonRule::Object,
    };
    let mut app = Router::new();
    for (route, path) in [
        (Route::Inventory, "inventory"),
        (Route::Intent, "inventory/gold-intent"),
        (Route::ReserveTake, "inventory/reserve-take"),
        (Route::Outcome, "inventory/gold-outcome"),
        (Route::Fence, "inventory/fence"),
        (Route::Reopen, "inventory/reopen"),
        (Route::NoSettlement, "inventory/no-settlement"),
        (Route::Reverse, "inventory/reverse"),
    ] {
        let run = execute.clone();
        let max_body_bytes = if matches!(route, Route::Fence) {
            MAX_FENCE_BODY
        } else {
            MAX_BODY
        };
        let handler = move |request| dispatch(route, request, max_body_bytes, run);
        let path = format!("/internal/v2/coins/market/{path}");
        let route = if matches!(route, Route::Inventory) {
            Router::new().route(&path, get(handler))
        } else {
            guard::validate_body(
                Router::new().route(&path, post(handler)),
                RoutePolicy {
                    max_body_bytes,
                    ..policy.clone()
                },
            )
        };
        app = app.merge(route);
    }
    coins_v2::unavailable_adapter(guard::protect_peer(app, Arc::new(identities), policy))
}

async fn dispatch<F, Fut>(
    route: Route,
    request: Request,
    max_body_bytes: usize,
    execute: F,
) -> Response
where
    F: Fn(Call) -> Fut,
    Fut: Future<Output = Response>,
{
    let (mut parts, body) = request.into_parts();
    let Some(publisher) = parts.extensions.remove::<PublisherKey>() else {
        return guard::failure(StatusCode::UNAUTHORIZED);
    };
    let query = parts.uri.query().map(str::to_owned);
    let body = if parts.method == Method::GET {
        if !to_bytes(body, 1).await.is_ok_and(|bytes| bytes.is_empty()) {
            return coins_v2::invalid();
        }
        None
    } else {
        let Ok(bytes) = to_bytes(body, max_body_bytes).await else {
            return coins_v2::invalid();
        };
        let Some(value) = parts.extensions.remove::<Value>() else {
            return coins_v2::invalid();
        };
        if query.is_some()
            || !canonical::encode(&value).is_ok_and(|encoded| encoded.as_slice() == bytes)
        {
            return coins_v2::invalid();
        }
        Some(value)
    };
    execute(Call {
        route,
        publisher,
        query,
        body,
    })
    .await
}
