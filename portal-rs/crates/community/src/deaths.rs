//! Default-off V2 deaths ingestion and privacy-gated public presentation.
use crate::v2_watermark::Part;
use axum::{
    Extension, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use oteryn_internal_api::{
    canonical::{self, Value},
    guard::{self, IdentityMap, JsonRule, PublisherKey, RoutePolicy},
};
use sqlx::PgPool;
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
mod storage;
mod web;
mod wire;
pub use storage::Cleanup;
pub use web::{Config, FailClosed, Privacy, PrivacyFuture, Unavailable, router};
pub use wire::V2Family;

#[derive(Clone, Debug)]
pub struct IngestConfig {
    pub requests_per_minute: u16,
    pub enabled: bool,
    pub source_authority: String,
}
impl Default for IngestConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            source_authority: String::new(),
            requests_per_minute: 6000,
        }
    }
}
#[derive(Clone)]
struct Ingest {
    db: PgPool,
    config: IngestConfig,
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
/// Only verified TLS metadata supplied by the trusted adapter establishes identity.
pub fn ingest_router(db: PgPool, identities: Arc<IdentityMap>, config: IngestConfig) -> Router {
    ingest_routes(db, identities, config, Part::All)
}
fn ingest_routes(
    db: PgPool,
    identities: Arc<IdentityMap>,
    config: IngestConfig,
    part: Part,
) -> Router {
    let mut routes = Router::new();
    for (path, handler, limit) in [
        ("character-deaths", post(snapshot), 32768),
        ("watermark", post(watermark), 512),
    ] {
        if !part.includes(path) {
            continue;
        }
        let route = Router::new()
            .route(&format!("/internal/v2/game-public/{path}"), handler)
            .with_state(Ingest {
                db: db.clone(),
                config: config.clone(),
            });
        routes = routes.merge(guard::protect(
            route,
            identities.clone(),
            RoutePolicy {
                enabled: config.enabled
                    && wire::authority(&config.source_authority)
                    && (1..=6000).contains(&config.requests_per_minute),
                group: "game-public".into(),
                max_body_bytes: limit,
                max_json_depth: 6,
                json: JsonRule::Object,
            },
        ));
    }
    routes.layer(axum::middleware::from_fn(headers))
}
async fn headers(mut request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    for name in ["content-type", "content-encoding"] {
        if request.headers().get_all(name).iter().count() == 1 {
            let normalized = request
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(|v| {
                    if name == "content-type" {
                        v.split(';')
                            .next()
                            .unwrap_or("")
                            .trim()
                            .to_ascii_lowercase()
                    } else {
                        v.trim().to_ascii_lowercase()
                    }
                });
            if let Some(value) = normalized.and_then(|v| axum::http::HeaderValue::from_str(&v).ok())
            {
                request
                    .headers_mut()
                    .insert(axum::http::HeaderName::from_static(name), value);
            }
        }
    }
    let mut response = next.run(request).await;
    if response.status() == StatusCode::PAYLOAD_TOO_LARGE {
        *response.status_mut() = StatusCode::BAD_REQUEST;
    }
    response.headers_mut().insert(
        "cache-control",
        axum::http::HeaderValue::from_static("no-store, private"),
    );
    response
        .headers_mut()
        .insert("pragma", axum::http::HeaderValue::from_static("no-cache"));
    response
}
fn decode<T: serde::de::DeserializeOwned + serde::Serialize>(
    v: &Value,
    body: &[u8],
) -> Result<T, ()> {
    if canonical::encode(v).ok().as_deref() != Some(body) {
        return Err(());
    }
    let decoded: T = serde_json::from_slice(body).map_err(|_| ())?;
    // Struct declaration order is the exact wire member order, including inner records.
    let bytes = serde_json::to_vec(&decoded).map_err(|_| ())?;
    let ordered = canonical::decode(&bytes, 32768, 6).map_err(|_| ())?;
    if canonical::encode(&ordered).ok().as_deref() != Some(body) {
        return Err(());
    }
    Ok(decoded)
}
async fn snapshot(
    State(s): State<Ingest>,
    Extension(v): Extension<Value>,
    Extension(publisher): Extension<PublisherKey>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if headers
        .get("content-length")
        .is_some_and(|h| h.to_str().ok().and_then(|v| v.parse::<usize>().ok()) != Some(body.len()))
    {
        return guard::failure(StatusCode::BAD_REQUEST);
    }
    let Ok(value) = decode::<wire::Snapshot>(&v, &body) else {
        return guard::failure(StatusCode::BAD_REQUEST);
    };
    if value.validate(now()).is_err() {
        return guard::failure(StatusCode::BAD_REQUEST);
    }
    if value.source_authority != s.config.source_authority {
        return guard::failure(StatusCode::UNAUTHORIZED);
    }
    if let Err(denial) = crate::ingest::budget::check(
        &s.db,
        &publisher,
        "v2/character-deaths",
        s.config.requests_per_minute,
    )
    .await
    {
        return denial.response();
    }
    result(storage::snapshot(&s.db, &value).await)
}
async fn watermark(
    State(s): State<Ingest>,
    Extension(v): Extension<Value>,
    Extension(publisher): Extension<PublisherKey>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if headers
        .get("content-length")
        .is_some_and(|h| h.to_str().ok().and_then(|v| v.parse::<usize>().ok()) != Some(body.len()))
    {
        return guard::failure(StatusCode::BAD_REQUEST);
    }
    let Ok(value) = decode::<wire::Watermark>(&v, &body) else {
        return guard::failure(StatusCode::BAD_REQUEST);
    };
    if value.validate(now()).is_err() {
        return guard::failure(StatusCode::BAD_REQUEST);
    }
    if value.source_authority != s.config.source_authority {
        return guard::failure(StatusCode::UNAUTHORIZED);
    }
    if let Err(denial) = crate::ingest::budget::check(
        &s.db,
        &publisher,
        "v2/watermark",
        s.config.requests_per_minute,
    )
    .await
    {
        return denial.response();
    }
    result(storage::watermark(&s.db, &value).await)
}
fn result(result: Result<&'static str, storage::Error>) -> Response {
    match result {
        Ok(result) => {
            axum::Json(serde_json::json!({"contract_version":2,"result":result})).into_response()
        }
        Err(storage::Error::Conflict) => guard::failure(StatusCode::CONFLICT),
        Err(storage::Error::Database) => guard::failure(StatusCode::SERVICE_UNAVAILABLE),
    }
}
/// Is the localized deaths page exposed in this process?
pub(crate) fn serving_requested() -> bool {
    oteryn_core::restricted_environment(|key| std::env::var(key).ok())
        && std::env::var("PORTAL_PUBLIC_PROJECTIONS_ENABLED").as_deref() == Ok("true")
        && std::env::var("PORTAL_DEATHS_ENABLED").as_deref() == Ok("true")
}

pub(crate) fn web_link(en: bool, name: &str) -> String {
    format!(
        "/{}/characters/{}/deaths",
        if en { "en" } else { "pl" },
        percent_encoding::utf8_percent_encode(name, percent_encoding::NON_ALPHANUMERIC),
    )
}

/// The accepted G-4 rev 4 readers require an explicit qualification decision
/// for the enabled families. The disposable testing feed keeps its own opt-in.
pub(crate) fn g4_public_serving_qualified(get: impl Fn(&str) -> Option<String>) -> bool {
    get("PORTAL_PUBLIC_PROJECTIONS_ENABLED").as_deref() == Some("true")
        && (get("PORTAL_G4_PUBLIC_SERVING_QUALIFIED").as_deref() == Some("true")
            || crate::sample_public_feed(get))
}

/// The shared V2 watermark is mounted once by [`crate::v2_watermark`].
pub fn configured_router(db: PgPool) -> Router {
    configured(db, Part::Payload)
}
/// Only the guarded watermark route, for [`crate::v2_watermark::router`].
pub fn configured_watermark_router(db: PgPool) -> Router {
    configured(db, Part::Watermark)
}
fn configured(db: PgPool, part: Part) -> Router {
    let env_allowed = oteryn_core::restricted_environment(|key| std::env::var(key).ok());
    let base =
        env_allowed && std::env::var("PORTAL_PUBLIC_PROJECTIONS_ENABLED").as_deref() == Ok("true");
    let authority = std::env::var("PORTAL_PUBLIC_PROJECTIONS_AUTHORITY").unwrap_or_default();
    let identities = std::env::var("PORTAL_PUBLIC_PROJECTIONS_SAN")
        .ok()
        .and_then(|s| guard::Identity::san(&s).ok())
        .and_then(|identity| {
            IdentityMap::new(vec![guard::Binding {
                identity,
                group: "game-public".into(),
            }])
            .ok()
        })
        .unwrap_or_default();
    let ingest = ingest_routes(
        db.clone(),
        Arc::new(identities),
        IngestConfig {
            requests_per_minute: std::env::var("PORTAL_DEATHS_INGEST_REQUESTS_PER_MINUTE")
                .map_or(6000, |s| s.parse().unwrap_or(0)),
            enabled: base
                && std::env::var("PORTAL_DEATHS_V2_INGEST_ENABLED").as_deref() == Ok("true"),
            source_authority: authority.clone(),
        },
        part,
    );
    if part == Part::Watermark {
        return ingest;
    }
    ingest.merge(web::router_with_qualification(
        db.clone(),
        Arc::new(crate::privacy::Authority::configured(db)),
        Config {
            enabled: serving_requested(),
            source_authority: authority,
        },
        g4_public_serving_qualified(|key| std::env::var(key).ok()),
    ))
}
#[cfg(test)]
mod tests;
