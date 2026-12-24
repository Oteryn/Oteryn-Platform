use super::*;
use axum::{
    Router,
    body::Bytes,
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
};
use oteryn_internal_api::guard::{self, IdentityMap, JsonRule, PublisherKey, RoutePolicy};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};
#[derive(Debug)]
struct Rate {
    window: Instant,
    used: u32,
}
#[derive(Debug, Clone)]
pub(crate) struct HttpState {
    commands: Commands,
}
/// Mount only on the private TLS listener. Dedicated identity, body bounds and
/// independent per-route, per-publisher request budgets apply.
pub fn router(commands: Commands, identities: Arc<IdentityMap>) -> Router {
    router_with_inner(commands, identities, |route| route)
}
pub(crate) fn router_with_inner(
    commands: Commands,
    identities: Arc<IdentityMap>,
    inner: impl Fn(Router<HttpState>) -> Router<HttpState>,
) -> Router {
    let state = HttpState {
        commands: commands.clone(),
    };
    let mut router = Router::new();
    let available = commands.settings.available();
    let policies = available && commands.settings.vocationless_enabled;
    for (path, handler, limit, enabled) in [
        ("pending", post(pending), 512, available),
        ("read", post(read), 512, available),
        ("receipt", post(receipt), 1024, available),
        ("world-policy", post(world_policy), 512, policies),
    ] {
        let policy = RoutePolicy {
            enabled,
            group: GROUP.into(),
            max_body_bytes: limit,
            max_json_depth: 4,
            json: JsonRule::Object,
        };
        let budget = Budget {
            rates: Default::default(),
            limit: commands.settings.requests_per_minute,
        };
        let route = inner(Router::new().route(
            &format!("/internal/v1/game-auth/character-commands/{path}"),
            handler,
        ))
        .route_layer(middleware::from_fn_with_state(
            policy.clone(),
            guard::check_body,
        ))
        .route_layer(middleware::from_fn_with_state(budget, rate_limit));
        router = router.merge(guard::protect_peer(route, identities.clone(), policy));
    }
    router
        .with_state(state)
        .layer(middleware::from_fn(no_cache))
}
async fn no_cache(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    if response.status() == StatusCode::PAYLOAD_TOO_LARGE {
        response = guard::failure(StatusCode::BAD_REQUEST);
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store, private"),
    );
    response
}
#[derive(Clone)]
struct Budget {
    rates: Arc<Mutex<HashMap<Vec<u8>, Rate>>>,
    limit: u32,
}
async fn rate_limit(State(budget): State<Budget>, request: Request, next: Next) -> Response {
    let Some(peer) = request.extensions().get::<PublisherKey>() else {
        return guard::failure(StatusCode::UNAUTHORIZED);
    };
    let allowed = if let Ok(mut rates) = budget.rates.lock() {
        let rate = rates
            .entry(peer.as_bytes().to_vec())
            .or_insert_with(|| Rate {
                window: Instant::now(),
                used: 0,
            });
        if rate.window.elapsed() >= Duration::from_secs(60) {
            rate.window = Instant::now();
            rate.used = 0;
        }
        if rate.used < budget.limit {
            rate.used += 1;
            true
        } else {
            false
        }
    } else {
        false
    };
    if !allowed {
        let mut response = guard::failure(StatusCode::TOO_MANY_REQUESTS);
        response.headers_mut().insert(
            header::RETRY_AFTER,
            axum::http::HeaderValue::from_static("60"),
        );
        return response;
    }
    next.run(request).await
}
fn answer(result: Result<String, Error>) -> Response {
    match result {
        Ok(raw) => ([(header::CONTENT_TYPE, "application/json")], raw).into_response(),
        Err(error) => guard::failure(match error {
            Error::BadInput => StatusCode::BAD_REQUEST,
            Error::NameNotAllowed => StatusCode::UNPROCESSABLE_ENTITY,
            Error::Unauthorized => StatusCode::UNAUTHORIZED,
            Error::Denied => StatusCode::FORBIDDEN,
            Error::Conflict => StatusCode::CONFLICT,
            Error::NotFound => StatusCode::NOT_FOUND,
            Error::Unavailable | Error::BacklogFull => StatusCode::SERVICE_UNAVAILABLE,
        }),
    }
}
async fn pending(State(state): State<HttpState>, body: Bytes) -> Response {
    answer(state.commands.pending(&body).await)
}
async fn read(State(state): State<HttpState>, body: Bytes) -> Response {
    answer(state.commands.read(&body).await)
}
async fn world_policy(State(state): State<HttpState>, body: Bytes) -> Response {
    match state.commands.publish_policy(&body).await {
        Ok((true, raw)) => answer(Ok(raw)),
        Ok((false, raw)) => (StatusCode::CONFLICT, answer(Ok(raw))).into_response(),
        Err(error) => answer(Err(error)),
    }
}
async fn receipt(State(state): State<HttpState>, body: Bytes) -> Response {
    answer(
        state
            .commands
            .publish(&body)
            .await
            .map(|()| "{\"contract_version\":1,\"result\":\"accepted\"}".into()),
    )
}
