//! Transport of a publication over the internal mTLS listener: identity, headers,
//! size and concurrency. The decisions are in the parent module.
use super::{ConfigError, Declared, Error, GROUP, Refusal, Settings, publish_artifact, world};
use axum::{
    Router,
    body::to_bytes,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use oteryn_internal_api::guard::{
    self, Binding, IdentityMap, JsonRule, RoutePolicy, VerifiedClient,
};
use serde_json::json;
use sqlx::PgPool;
use std::{sync::Arc, time::Duration};
use tokio::sync::Mutex;

pub const ROUTE: &str = "/internal/v1/world-catalog/publications";
const SHA256: &str = "x-oteryn-artifact-sha256";
const REVISION: &str = "x-oteryn-game-revision";
const SEQUENCE: &str = "x-oteryn-deployment-sequence";
const WORLDS: &str = "x-oteryn-world-ids";
const RETRY_AFTER_SECONDS: &str = "30";
const BODY_DEADLINE: Duration = Duration::from_secs(30);

struct Server {
    db: PgPool,
    settings: Settings,
    /// One map per publisher, in settings order: which entry the peer is.
    peers: Vec<IdentityMap>,
    policy: RoutePolicy,
    /// One body per publisher, in settings order, from before it is read until
    /// its publication ends: each holds a whole artifact in memory.
    reading: Vec<Arc<Mutex<()>>>,
    /// One publication is verified and stored at a time.
    busy: Arc<Mutex<()>>,
    body_deadline: Duration,
}

/// Absent (no route at all) unless the push is configured and allowed here.
pub fn configured_router(db: PgPool) -> Result<Router, ConfigError> {
    Ok(match Settings::configured()? {
        Some(settings) => router(db, settings)?,
        None => Router::new(),
    })
}

pub(super) fn router(db: PgPool, settings: Settings) -> Result<Router, ConfigError> {
    router_with_body_deadline(db, settings, BODY_DEADLINE)
}

pub(super) fn router_with_body_deadline(
    db: PgPool,
    settings: Settings,
    body_deadline: Duration,
) -> Result<Router, ConfigError> {
    let invalid = |_| ConfigError("the publisher identities overlap");
    let binding = |publisher: &super::Publisher| Binding {
        identity: publisher.identity(),
        group: GROUP.into(),
    };
    let identities =
        IdentityMap::new(settings.publishers().iter().map(binding).collect()).map_err(invalid)?;
    let peers = settings
        .publishers()
        .iter()
        .map(|publisher| IdentityMap::new(vec![binding(publisher)]).map_err(invalid))
        .collect::<Result<Vec<_>, _>>()?;
    let policy = RoutePolicy {
        enabled: true,
        group: GROUP.into(),
        max_body_bytes: settings.max_bytes,
        max_json_depth: 4,
        json: JsonRule::Object,
    };
    let reading = settings
        .publishers()
        .iter()
        .map(|_| Arc::new(Mutex::new(())))
        .collect();
    let server = Arc::new(Server {
        db,
        settings,
        peers,
        policy: policy.clone(),
        reading,
        busy: Arc::new(Mutex::new(())),
        body_deadline,
    });
    // Only the peer guard: the body is not the internal canonical JSON form.
    Ok(guard::protect_peer(
        Router::new().route(ROUTE, post(publish)).with_state(server),
        Arc::new(identities),
        policy,
    ))
}

fn single<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?;
    if values.next().is_some() {
        return None;
    }
    first.to_str().ok()
}

fn declared(headers: &HeaderMap) -> Option<Declared> {
    let sequence = single(headers, SEQUENCE)?;
    if sequence.starts_with('0') || !sequence.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(Declared {
        worlds: single(headers, WORLDS)?
            .split(',')
            .map(world)
            .collect::<Option<_>>()?,
        source_revision: single(headers, REVISION)?.to_owned(),
        artifact_sha256: single(headers, SHA256)?.to_owned(),
        sequence: sequence.parse().ok()?,
    })
}

/// A `503` that the publisher repeats as it is.
fn retry_later() -> Response {
    let mut response = guard::failure(StatusCode::SERVICE_UNAVAILABLE);
    response.headers_mut().insert(
        header::RETRY_AFTER,
        HeaderValue::from_static(RETRY_AFTER_SECONDS),
    );
    response
}

fn status(error: Error) -> StatusCode {
    match error {
        Error::ProvenanceConflict => StatusCode::CONFLICT,
        Error::CapacityExceeded => StatusCode::PAYLOAD_TOO_LARGE,
        Error::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        Error::InvalidInput
        | Error::UnsupportedCapability
        | Error::IntegrityMismatch
        | Error::PublicationKeyCollision => StatusCode::BAD_REQUEST,
    }
}

async fn publish(State(server): State<Arc<Server>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let Some((index, publisher)) = parts
        .extensions
        .get::<VerifiedClient>()
        .and_then(|client| {
            server
                .peers
                .iter()
                .position(|peer| peer.peer_in_group(client, GROUP))
        })
        .and_then(|index| {
            let publisher = server.settings.publishers().get(index);
            publisher.map(|publisher| (index, publisher))
        })
    else {
        return guard::failure(StatusCode::UNAUTHORIZED);
    };
    if let Err(status) = guard::transport(&parts.headers, &server.policy) {
        return guard::failure(status);
    }
    let Some(declared) = declared(&parts.headers) else {
        return guard::failure(StatusCode::BAD_REQUEST);
    };
    match declared.admit(publisher) {
        Ok(()) => {}
        Err(Refusal::Invalid) => return guard::failure(StatusCode::BAD_REQUEST),
        Err(Refusal::ForeignWorld) => return guard::failure(StatusCode::FORBIDDEN),
    }
    let Some(Ok(reading)) = server
        .reading
        .get(index)
        .map(|lock| lock.clone().try_lock_owned())
    else {
        return retry_later();
    };
    let read = to_bytes(body, server.policy.max_body_bytes);
    let Ok(read) = tokio::time::timeout(server.body_deadline, read).await else {
        return retry_later();
    };
    let bytes = match read {
        Ok(bytes) => bytes,
        Err(error) => {
            let too_large = std::error::Error::source(&error)
                .is_some_and(|source| source.is::<http_body_util::LengthLimitError>());
            return guard::failure(if too_large {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::BAD_REQUEST
            });
        }
    };
    let Ok(permit) = server.busy.clone().try_lock_owned() else {
        return retry_later();
    };
    let artifact = Vec::from(bytes);
    // Detached: a connection that times out does not abandon the publication.
    let task = tokio::spawn(async move {
        let _permits = (reading, permit);
        let publisher = server
            .settings
            .publishers()
            .get(index)
            .ok_or(Error::Unavailable)?;
        publish_artifact(&server.db, &server.settings, publisher, artifact, &declared).await
    });
    match task.await.unwrap_or(Err(Error::Unavailable)) {
        Ok((outcome, snapshot_id)) => (
            [(header::CACHE_CONTROL, "no-store, private")],
            axum::Json(json!({"contract_version":1,"result":outcome.as_str(),
                              "snapshot_id":snapshot_id})),
        )
            .into_response(),
        Err(error) => match status(error) {
            StatusCode::SERVICE_UNAVAILABLE => retry_later(),
            status => guard::failure(status),
        },
    }
}
