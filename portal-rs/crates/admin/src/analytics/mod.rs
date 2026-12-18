//! Purpose-isolated T10b aggregate consumer. Export has no route.
mod audit_retention;
pub mod purchased;
pub mod store;
pub mod web;
pub mod wire;
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
};
use oteryn_internal_api::guard::{self, IdentityMap, JsonRule, RoutePolicy};
use std::sync::Arc;
#[derive(Debug, Clone, Default)]
pub struct Config {
    pub ingest: bool,
    pub present: bool,
    pub authority: String,
    pub privacy: String,
    pub requests_per_minute: u32,
    pub max_staging_bytes: u64,
}
impl Config {
    pub fn from_env() -> Result<Self, guard::ConfigError> {
        Self::from_lookup(&|key| std::env::var(key).ok())
    }

    fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Result<Self, guard::ConfigError> {
        let ingest = lookup("OTERYN_ADMIN_ANALYTICS_INGEST").as_deref() == Some("true");
        let present = lookup("OTERYN_ADMIN_ANALYTICS_PRESENT").as_deref() == Some("true");
        if !ingest && !present {
            return Ok(Self::default());
        }
        let (requests_per_minute, max_staging_bytes) = if ingest {
            ingest_limits(lookup)?
        } else {
            (1200, 268_435_456)
        };
        let config = Self {
            ingest,
            present,
            authority: lookup("OTERYN_ADMIN_ANALYTICS_AUTHORITY").unwrap_or_default(),
            privacy: lookup("OTERYN_ADMIN_ANALYTICS_PRIVACY").unwrap_or_default(),
            requests_per_minute,
            max_staging_bytes,
        };
        if config.authority.is_empty() || config.privacy.is_empty() {
            return Err(guard::ConfigError);
        }
        Ok(config)
    }
}
fn ingest_limits(
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<(u32, u64), guard::ConfigError> {
    let rate = lookup("OTERYN_ADMIN_ANALYTICS_RATE")
        .map_or(Ok(1200), |value| value.parse())
        .map_err(|_| guard::ConfigError)?;
    let bytes = lookup("OTERYN_ADMIN_ANALYTICS_STAGING_BYTES")
        .map_or(Ok(268_435_456), |value| value.parse())
        .map_err(|_| guard::ConfigError)?;
    if !(1..=6000).contains(&rate) || bytes < 8_388_608 {
        return Err(guard::ConfigError);
    }
    Ok((rate, bytes))
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |v| v.as_secs())
}
#[derive(Clone)]
struct Ingest {
    store: store::Store,
    exchanges: Arc<tokio::sync::Semaphore>,
}
pub fn router(pool: sqlx::PgPool, config: Config, identities: Arc<IdentityMap>) -> Router {
    let state = Ingest {
        exchanges: Arc::new(tokio::sync::Semaphore::new(4)),
        store: store::Store {
            pool,
            authority: config.authority,
            privacy: config.privacy,
            rate: config.requests_per_minute,
            max_staging_bytes: config.max_staging_bytes,
        },
    };
    let mut router = Router::new();
    for (operation, ceiling) in [("page", 131072), ("commit", 8192), ("watermark", 1024)] {
        let path = format!("/internal/v1/admin-analytics/{operation}");
        let op = operation.to_owned();
        let route = Router::new().route(
            &path,
            post(move |s: State<Ingest>, h: HeaderMap, b: Bytes| {
                let op = op.clone();
                async move { ingest(s, h, op, b).await }
            }),
        );
        router = router.merge(guard::protect(
            route,
            identities.clone(),
            RoutePolicy {
                enabled: config.ingest,
                group: "game-admin-analytics".into(),
                max_body_bytes: ceiling,
                max_json_depth: 6,
                json: JsonRule::Object,
            },
        ));
    }
    router
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(
            state.exchanges,
            exchange_limit,
        ))
        .layer(middleware::from_fn(status_and_cache))
}
async fn exchange_limit(
    State(exchanges): State<Arc<tokio::sync::Semaphore>>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let Ok(_permit) = exchanges.try_acquire() else {
        return guard::failure(StatusCode::SERVICE_UNAVAILABLE);
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), next.run(request))
        .await
        .unwrap_or_else(|_| guard::failure(StatusCode::SERVICE_UNAVAILABLE))
}
async fn status_and_cache(request: axum::extract::Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    if response.status() == StatusCode::PAYLOAD_TOO_LARGE {
        response = guard::failure(StatusCode::BAD_REQUEST)
    }
    response.headers_mut().insert(
        header::CONNECTION,
        axum::http::HeaderValue::from_static("close"),
    );
    response.headers_mut().insert(
        header::PRAGMA,
        axum::http::HeaderValue::from_static("no-cache"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store, private"),
    );
    response
}
async fn ingest(
    State(s): State<Ingest>,
    headers: HeaderMap,
    operation: String,
    raw: Bytes,
) -> Response {
    if headers
        .get(header::CONTENT_LENGTH)
        .is_some_and(|v| v.to_str().ok().and_then(|v| v.parse::<usize>().ok()) != Some(raw.len()))
    {
        return guard::failure(StatusCode::BAD_REQUEST);
    }
    let now = now();
    let message = match wire::parse(&operation, &raw, now) {
        Ok(m) => m,
        Err(_) => return guard::failure(StatusCode::BAD_REQUEST),
    };
    let authority = match &message {
        wire::Message::Page(p) => &p.source_authority,
        wire::Message::Commit(c) => &c.source_authority,
        wire::Message::Watermark(w) => &w.source_authority,
    };
    if authority != &s.store.authority {
        return guard::failure(StatusCode::UNAUTHORIZED);
    }
    let outcome = s.store.ingest(message, &raw, now).await;
    if let Some((envelopes, bytes)) = accepted_volume(&outcome, raw.len()) {
        tracing::info!(
            target: "admin_analytics_volume",
            operation,
            accepted_envelopes = envelopes,
            accepted_body_bytes = bytes,
            "admin analytics envelope accepted"
        );
    }
    match outcome {
        Ok("accepted") => (
            [(header::CONTENT_TYPE, "application/json")],
            "{\"contract_version\":1,\"result\":\"accepted\"}",
        )
            .into_response(),
        Ok(_) => (
            [(header::CONTENT_TYPE, "application/json")],
            "{\"contract_version\":1,\"result\":\"superseded\"}",
        )
            .into_response(),
        Err(store::Error::Invalid) => guard::failure(StatusCode::BAD_REQUEST),
        Err(store::Error::Conflict) => guard::failure(StatusCode::CONFLICT),
        Err(store::Error::Rate) => {
            let mut response = guard::failure(StatusCode::TOO_MANY_REQUESTS);
            response.headers_mut().insert(
                header::RETRY_AFTER,
                axum::http::HeaderValue::from_static("60"),
            );
            response
        }
        Err(_) => guard::failure(StatusCode::SERVICE_UNAVAILABLE),
    }
}
// Count accepted deliveries, including idempotent retries, at their actual body size.
fn accepted_volume(
    outcome: &Result<&'static str, store::Error>,
    body_bytes: usize,
) -> Option<(u64, usize)> {
    matches!(outcome, Ok("accepted")).then_some((1, body_bytes))
}

/// Startup status of the purpose-bound ingestion route.
#[derive(Clone, Copy, Debug)]
pub struct IngestAvailability(pub(crate) bool);

fn resolve_ingest(
    config: &Config,
    peer_san: Option<&str>,
) -> Result<(IdentityMap, IngestAvailability), guard::ConfigError> {
    let bindings = match peer_san {
        Some(san @ "game-admin-analytics") => vec![guard::Binding {
            identity: guard::Identity::san(san)?,
            group: "game-admin-analytics".into(),
        }],
        Some(_) => return Err(guard::ConfigError),
        None => Vec::new(),
    };
    let availability = IngestAvailability(config.ingest && !bindings.is_empty());
    Ok((IdentityMap::new(bindings)?, availability))
}

fn configured_ingest(
    config: &Config,
) -> Result<(IdentityMap, IngestAvailability), guard::ConfigError> {
    let peer_san = std::env::var("OTERYN_ADMIN_ANALYTICS_PEER_SAN").ok();
    resolve_ingest(config, peer_san.as_deref())
}

impl IngestAvailability {
    pub(crate) fn configured() -> Result<Self, guard::ConfigError> {
        configured_ingest(&Config::from_env()?).map(|(_, availability)| availability)
    }
}

/// The ingest wire of a container without analytics: every operation answers
/// as disabled and no analytics setting is read. Retention still runs.
pub fn disabled_router(pool: sqlx::PgPool) -> Result<Router, guard::ConfigError> {
    let identities = Arc::new(IdentityMap::new(Vec::new())?);
    start_retention(pool.clone());
    Ok(router(pool, Config::default(), identities))
}

/// The TLS adapter uses the same global IdentityMap as every other internal purpose.
/// Configuration here supplies only a SAN mapping, never a bearer credential.
pub fn configured_router(pool: sqlx::PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    router_from_lookup(pool, &|key| std::env::var(key).ok())
}

/// The staff presentation routes and, separately, the Game ingest wire, which
/// belongs on the internal listener only.
pub fn configured_routers(
    pool: sqlx::PgPool,
) -> Result<(Router, Router), Box<dyn std::error::Error>> {
    routers_from_lookup(pool, &|key| std::env::var(key).ok())
}

fn router_from_lookup(
    pool: sqlx::PgPool,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Router, Box<dyn std::error::Error>> {
    let (presentation, internal) = routers_from_lookup(pool, lookup)?;
    Ok(internal.merge(presentation))
}

fn routers_from_lookup(
    pool: sqlx::PgPool,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<(Router, Router), Box<dyn std::error::Error>> {
    let config = Config::from_lookup(lookup)?;
    // The combined deployment validates supplied ingest settings whenever
    // analytics is active, even if only the presentation routes are enabled.
    if config.present && !config.ingest {
        ingest_limits(lookup)?;
        ingest_binding(lookup)?;
    }
    let identities = ingest_identities(config.ingest, lookup)?;
    let internal = router(pool.clone(), config.clone(), Arc::new(identities));
    let presentation = web::configured_router(pool.clone(), config)?;
    start_retention(pool);
    Ok((presentation, internal))
}

/// Analytics and audit retention run in every serving container, with or
/// without the staff panel.
fn start_retention(pool: sqlx::PgPool) {
    let maintenance = pool.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(3600));
        loop {
            interval.tick().await;
            let _ = store::purge(&maintenance, now()).await;
        }
    });
    audit_retention::start(pool);
}

fn ingest_identities(
    enabled: bool,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<IdentityMap, guard::ConfigError> {
    if !enabled {
        return IdentityMap::new(Vec::new());
    }
    IdentityMap::new(ingest_binding(lookup)?.into_iter().collect())
}

fn ingest_binding(
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<guard::Binding>, guard::ConfigError> {
    match lookup("OTERYN_ADMIN_ANALYTICS_PEER_SAN") {
        Some(san) if san == "game-admin-analytics" => Ok(Some(guard::Binding {
            identity: guard::Identity::san(&san)?,
            group: "game-admin-analytics".into(),
        })),
        Some(_) => Err(guard::ConfigError),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod audit_retention_tests;
