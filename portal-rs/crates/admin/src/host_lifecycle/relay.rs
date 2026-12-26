//! The two routes of the host relay, which only calls out. Peer admission is the
//! verified certificate SAN, bound to exactly one host id.
use super::{Error, config::Config, store, wire};
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use oteryn_internal_api::guard::{
    Binding, ConfigError, IdentityMap, JsonRule, RoutePolicy, protect,
};
use serde::Deserialize;
use sqlx::PgPool;
use std::sync::Arc;

pub const PENDING_PATH: &str = "/internal/v1/host-commands/pending";
pub const RECEIPTS_PATH: &str = "/internal/v1/host-commands/receipts";
const GROUP: &str = "admin-host-lifecycle-relay";
const PENDING_BYTES: usize = 1024;

#[derive(Clone)]
struct Relay {
    pool: PgPool,
    config: Config,
}

pub(super) fn routes(pool: PgPool, config: Config) -> Result<Router, ConfigError> {
    let identities = Arc::new(IdentityMap::new(
        config
            .ready()
            .map(|settings| Binding {
                identity: settings.relay.clone(),
                group: GROUP.into(),
            })
            .into_iter()
            .collect(),
    )?);
    let policy = |max_body_bytes, max_json_depth| RoutePolicy {
        enabled: config.ready().is_some(),
        group: GROUP.into(),
        max_body_bytes,
        max_json_depth,
        json: JsonRule::Object,
    };
    let state = Relay {
        pool,
        config: config.clone(),
    };
    let pending = protect(
        Router::new().route(PENDING_PATH, post(pending)),
        identities.clone(),
        policy(PENDING_BYTES, 4),
    );
    let receipts = protect(
        Router::new().route(RECEIPTS_PATH, post(receipts)),
        identities,
        // receipt > impact > action > arguments, plus the scalar level.
        policy(wire::MAX_FRAME, 5),
    );
    Ok(pending.merge(receipts).with_state(state))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingRequest {
    host_id: String,
}

async fn pending(State(relay): State<Relay>, body: Bytes) -> Response {
    let Some(settings) = relay.config.ready() else {
        return Error::Unavailable.status().into_response();
    };
    let Ok(request) = serde_json::from_slice::<PendingRequest>(&body) else {
        return Error::Malformed.status().into_response();
    };
    if request.host_id != settings.host_id {
        return Error::Denied.status().into_response();
    }
    match store::pending(&relay.pool, settings).await {
        Ok(Some(envelope)) => (
            [
                (header::CONTENT_TYPE, "application/json"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            envelope,
        )
            .into_response(),
        Ok(None) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => error.status().into_response(),
    }
}

async fn receipts(State(relay): State<Relay>, body: Bytes) -> Response {
    let Some(settings) = relay.config.ready() else {
        return Error::Unavailable.status().into_response();
    };
    match store::receive(&relay.pool, settings, &body).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => error.status().into_response(),
    }
}
