//! Active event instances observed by Game (GPO-11 §10.1).
//!
//! The route reuses the runtime-status peer identities, scopes and budget. An
//! observation counts only inside the current scope assignment and the ready
//! runtime status revision it names; every reader repeats that check.
use crate::runtime::{
    self, EvidenceState, Failure, Peer, Runtime, Settings, Throttle, bad, bounded_text, decimal,
    json, number, object, string, text, unavailable, uuid,
};
use axum::{
    Extension, Router,
    extract::Request,
    http::StatusCode,
    middleware::{self, Next},
    response::Response,
    routing::post,
};
use oteryn_internal_api::{
    canonical::{self, Value},
    guard::{self, IdentityMap},
};
use sqlx::{PgPool, Row, types::Uuid};
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

pub const PATH: &str = "/internal/v1/game-auth/native-event-instances";
/// Off by default; also requires the runtime status ingress.
pub const ENABLED: &str = "GAME_AUTH_NATIVE_EVENT_INSTANCES_ENABLED";
/// A view expires this long after Game observed it.
pub const EXPIRES_AFTER_MS: i64 = 15_000;

const MAX_BODY_BYTES: usize = 24 * 1024;
/// Report, instance array and instance.
const MAX_JSON_DEPTH: usize = 4;
const MAX_INSTANCES: usize = 32;
const CHANNEL_LIMIT: usize = 256;

pub(crate) fn enabled(lookup: impl Fn(&str) -> Option<String>) -> bool {
    lookup(ENABLED).as_deref() == Some("true")
}

/// The runtime-status settings, disabled while the event-instance flag is off.
pub fn configured_settings(lookup: impl Fn(&str) -> Option<String>) -> Settings {
    let events_enabled = enabled(&lookup);
    let mut settings = runtime::configured_settings(lookup);
    settings.enabled &= events_enabled;
    settings
}

/// One committed raid firing that was active when Game observed the Channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instance {
    pub event_instance_id: Uuid,
    pub event_definition_id: String,
    pub bundle_digest: String,
    pub fired_at_ms: i64,
    pub deadline_ms: i64,
}

/// A validated observation. `content` is the body in contract member order.
#[derive(Debug, Clone)]
pub struct Report {
    pub world_id: Uuid,
    pub channel_id: Uuid,
    pub assignment_epoch: u64,
    pub ownership_generation: u64,
    pub readiness_source_revision: u64,
    pub observed_at_ms: i64,
    pub instances: Vec<Instance>,
    content: String,
}

fn milliseconds(value: &Value, key: &str) -> Result<i64, Failure> {
    decimal(text(value, key)?, false)?
        .try_into()
        .map_err(|_| bad())
}

/// The value with exactly `fields`, in that order.
fn closed(value: &Value, fields: &[&'static str]) -> Result<Vec<(String, Value)>, Failure> {
    let Value::Object(members) = value else {
        return Err(bad());
    };
    if members.len() != fields.len() {
        return Err(bad());
    }
    fields
        .iter()
        .map(|field| {
            let member = value.get(field).ok_or_else(bad)?;
            Ok(((*field).to_owned(), member.clone()))
        })
        .collect()
}

impl Instance {
    const FIELDS: &'static [&'static str] = &[
        "event_instance_id",
        "event_definition_id",
        "bundle_digest",
        "fired_at_ms",
        "deadline_ms",
    ];

    fn decode(value: &Value, observed_at_ms: i64) -> Result<Self, Failure> {
        let definition = text(value, "event_definition_id")?;
        let digest = text(value, "bundle_digest")?;
        let fired_at_ms = milliseconds(value, "fired_at_ms")?;
        let deadline_ms = milliseconds(value, "deadline_ms")?;
        if !bounded_text(definition, 512, |b| {
            b.is_ascii_alphanumeric() || b".:_-/".contains(&b)
        }) || digest.len() != 64
            || !bounded_text(digest, 64, |b| {
                b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
            })
            || fired_at_ms > observed_at_ms
            || observed_at_ms >= deadline_ms
        {
            return Err(bad());
        }
        Ok(Self {
            event_instance_id: uuid(text(value, "event_instance_id")?, true)?,
            event_definition_id: definition.to_owned(),
            bundle_digest: digest.to_owned(),
            fired_at_ms,
            deadline_ms,
        })
    }
}

impl Report {
    const FIELDS: &'static [&'static str] = &[
        "contract_version",
        "operation",
        "world_id",
        "channel_id",
        "node_id",
        "assignment_epoch",
        "scope_ownership_generation",
        "readiness_source_revision",
        "reset_epoch",
        "observed_at_ms",
        "active_instances",
    ];

    pub fn decode(value: &Value) -> Result<Self, Failure> {
        let mut content = closed(value, Self::FIELDS)?;
        if !number(value, "contract_version", 1)
            || text(value, "operation")? != "ReportEventInstancesV1"
        {
            return Err(bad());
        }
        uuid(text(value, "node_id")?, true)?;
        decimal(text(value, "reset_epoch")?, true)?;
        let observed_at_ms = milliseconds(value, "observed_at_ms")?;
        let Some(Value::Array(listed)) = value.get("active_instances") else {
            return Err(bad());
        };
        if listed.len() > MAX_INSTANCES {
            return Err(bad());
        }
        let mut instances: Vec<Instance> = Vec::with_capacity(listed.len());
        let mut ordered = Vec::with_capacity(listed.len());
        for value in listed {
            ordered.push(Value::Object(closed(value, Instance::FIELDS)?));
            let instance = Instance::decode(value, observed_at_ms)?;
            if instances
                .last()
                .is_some_and(|last| last.event_instance_id >= instance.event_instance_id)
            {
                return Err(bad());
            }
            instances.push(instance);
        }
        if let Some((_, member)) = content.last_mut() {
            *member = Value::Array(ordered);
        }
        Ok(Self {
            world_id: uuid(text(value, "world_id")?, true)?,
            channel_id: uuid(text(value, "channel_id")?, true)?,
            assignment_epoch: decimal(text(value, "assignment_epoch")?, true)?,
            ownership_generation: decimal(text(value, "scope_ownership_generation")?, true)?,
            readiness_source_revision: decimal(text(value, "readiness_source_revision")?, true)?,
            observed_at_ms,
            instances,
            content: String::from_utf8(
                canonical::encode(&Value::Object(content)).map_err(|_| bad())?,
            )
            .map_err(|_| bad())?,
        })
    }

    fn fence(&self) -> [String; 3] {
        [
            self.assignment_epoch.to_string(),
            self.ownership_generation.to_string(),
            self.readiness_source_revision.to_string(),
        ]
    }
}

/// The epoch, generation and revision of the scope's current ready runtime
/// status, or `None` when it is stale, withdrawn, invalid or not ready.
async fn ready_fence(
    tx: &mut sqlx::PgConnection,
    settings: &Settings,
    world: Uuid,
    channel: Uuid,
) -> Result<Option<[String; 3]>, Failure> {
    let status = runtime::read_in(tx, settings, world, channel, 0).await?;
    let (EvidenceState::Fresh, Some(content)) = (status.state, status.content) else {
        return Ok(None);
    };
    if !matches!(content.get("ready"), Some(Value::Bool(true))) {
        return Ok(None);
    }
    let member = |key: &str| {
        text(&content, key)
            .map(str::to_owned)
            .map_err(|_| unavailable())
    };
    Ok(Some([
        member("assignment_epoch")?,
        member("scope_ownership_generation")?,
        member("source_revision")?,
    ]))
}

/// Stores an observation from the node that owns the scope.
pub async fn ingest(
    pool: &PgPool,
    settings: &Settings,
    peer: &str,
    report: &Report,
) -> Result<&'static str, Failure> {
    let mut tx = pool.begin().await.map_err(|_| unavailable())?;
    // The shared lock order is epoch, assignment, report. The exclusive
    // assignment lock also orders two observations of one scope.
    let lock: Option<i16> =
        sqlx::query_scalar("SELECT id FROM native_assignment_epoch_locks WHERE id = 1 FOR SHARE")
            .fetch_optional(&mut *tx)
            .await
            .map_err(|_| unavailable())?;
    if lock.is_none() {
        return Err(unavailable());
    }
    let owner: Option<Option<String>> = sqlx::query_scalar(
        "SELECT node_identity FROM native_scope_assignments
         WHERE world_id = $1 AND channel_id = $2 FOR UPDATE",
    )
    .bind(report.world_id)
    .bind(report.channel_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    if owner.flatten().as_deref() != Some(peer) {
        return Err(StatusCode::CONFLICT);
    }
    let fence = ready_fence(&mut tx, settings, report.world_id, report.channel_id).await?;
    if fence != Some(report.fence()) {
        return Err(StatusCode::CONFLICT);
    }
    let stored = sqlx::query(
        "SELECT assignment_epoch::text AS epoch, scope_ownership_generation::text AS generation,
                readiness_source_revision::text AS revision, node_identity, observed_at_ms,
                observation_json
         FROM native_event_instance_observations
         WHERE world_id = $1 AND channel_id = $2 FOR UPDATE",
    )
    .bind(report.world_id)
    .bind(report.channel_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    if let Some(row) = stored {
        let member = |key: &str| row.try_get::<String, _>(key).map_err(|_| unavailable());
        let same_source = [member("epoch")?, member("generation")?, member("revision")?]
            == report.fence()
            && member("node_identity")? == peer;
        let observed: i64 = row.try_get("observed_at_ms").map_err(|_| unavailable())?;
        if same_source && report.observed_at_ms < observed {
            return Ok("superseded");
        }
        if same_source && report.observed_at_ms == observed {
            return if member("observation_json")? == report.content {
                Ok("refreshed")
            } else {
                Err(StatusCode::CONFLICT)
            };
        }
    }
    let [epoch, generation, revision] = report.fence();
    sqlx::query(
        "INSERT INTO native_event_instance_observations
             (world_id, channel_id, assignment_epoch, scope_ownership_generation,
              readiness_source_revision, node_identity, observed_at_ms, observation_json)
         VALUES ($1, $2, $3::text::numeric, $4::text::numeric, $5::text::numeric, $6, $7, $8)
         ON CONFLICT (world_id, channel_id) DO UPDATE SET
             assignment_epoch = EXCLUDED.assignment_epoch,
             scope_ownership_generation = EXCLUDED.scope_ownership_generation,
             readiness_source_revision = EXCLUDED.readiness_source_revision,
             node_identity = EXCLUDED.node_identity,
             observed_at_ms = EXCLUDED.observed_at_ms,
             observation_json = EXCLUDED.observation_json,
             updated_at = now()",
    )
    .bind(report.world_id)
    .bind(report.channel_id)
    .bind(epoch)
    .bind(generation)
    .bind(revision)
    .bind(peer)
    .bind(report.observed_at_ms)
    .bind(&report.content)
    .execute(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    tx.commit().await.map_err(|_| unavailable())?;
    Ok("accepted")
}

/// What Platform can say about one Channel. An empty list is an observed
/// absence; it is never used in place of missing or expired evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum View {
    Observed {
        observed_at_ms: i64,
        instances: Vec<Instance>,
    },
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelView {
    pub world_id: Uuid,
    pub channel_id: Uuid,
    /// The client directory name, when the registry has one.
    pub name: Option<String>,
    pub view: View,
}

/// The current view of every registered Channel, in World and Channel order.
pub async fn read(pool: &PgPool, settings: &Settings) -> Result<Vec<ChannelView>, Failure> {
    // READ COMMITTED lets each check after a fence wait see what the writer committed.
    let mut tx = pool.begin().await.map_err(|_| unavailable())?;
    sqlx::raw_sql(
        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED;
         SET LOCAL lock_timeout = '500ms';
         SET LOCAL statement_timeout = '2s'",
    )
    .execute(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    let channels: Vec<(Uuid, Uuid, Option<String>)> = sqlx::query_as(
        "SELECT world_id, channel_id, directory_name FROM game_channels
         ORDER BY world_id, channel_id LIMIT $1",
    )
    .bind((CHANNEL_LIMIT + 1) as i64)
    .fetch_all(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    if channels.len() > CHANNEL_LIMIT {
        // A partial list would hide Channels without saying so.
        return Err(unavailable());
    }
    let mut reports = Vec::with_capacity(channels.len());
    for (world, channel, _) in &channels {
        reports.push(current(&mut tx, settings, *world, *channel).await?);
    }
    // Ages are judged after every fence wait, on the database clock.
    let now_ms: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint")
            .fetch_one(&mut *tx)
            .await
            .map_err(|_| unavailable())?;
    tx.commit().await.map_err(|_| unavailable())?;
    let uncertainty_ms = i64::from(settings.clock_uncertainty_seconds) * 1000;
    Ok(channels
        .into_iter()
        .zip(reports)
        .map(|((world_id, channel_id, name), report)| ChannelView {
            world_id,
            channel_id,
            name,
            view: report.map_or(View::Unavailable, |report| {
                view(report, now_ms, uncertainty_ms)
            }),
        })
        .collect())
}

fn view(report: Report, now_ms: i64, uncertainty_ms: i64) -> View {
    let age = now_ms.saturating_sub(report.observed_at_ms);
    if age < -uncertainty_ms || age.saturating_add(uncertainty_ms) >= EXPIRES_AFTER_MS {
        return View::Unavailable;
    }
    View::Observed {
        observed_at_ms: report.observed_at_ms,
        instances: report.instances,
    }
}

/// The stored observation, when its fence still is the scope's ready status.
async fn current(
    tx: &mut sqlx::PgConnection,
    settings: &Settings,
    world: Uuid,
    channel: Uuid,
) -> Result<Option<Report>, Failure> {
    let Some(fence) = ready_fence(&mut *tx, settings, world, channel).await? else {
        return Ok(None);
    };
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT o.observation_json FROM native_event_instance_observations o
         JOIN native_scope_assignments a
             ON a.world_id = o.world_id AND a.channel_id = o.channel_id
             AND a.node_identity = o.node_identity
         WHERE o.world_id = $1 AND o.channel_id = $2",
    )
    .bind(world)
    .bind(channel)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    let Some(stored) = stored else {
        return Ok(None);
    };
    let value = canonical::decode(stored.as_bytes(), MAX_BODY_BYTES, MAX_JSON_DEPTH)
        .map_err(|_| unavailable())?;
    let report = Report::decode(&value).map_err(|_| unavailable())?;
    Ok((report.fence() == fence).then_some(report))
}

pub(crate) fn router<S: Clone + Send + Sync + 'static>(
    pool: PgPool,
    settings: Settings,
    identities: Arc<IdentityMap>,
    throttle: Arc<Throttle>,
) -> Router<S> {
    let routes = Router::new().route(PATH, post(handle));
    runtime::guarded(
        routes,
        pool,
        settings,
        identities,
        throttle,
        (MAX_BODY_BYTES, MAX_JSON_DEPTH),
    )
    .route_layer(middleware::from_fn(closed_refusals))
}

/// The contract lists five refusals. An envelope the shared guard refuses with
/// another client error, such as an oversized body, is a malformed observation.
async fn closed_refusals(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let status = response.status();
    if status.is_client_error()
        && !matches!(
            status,
            StatusCode::BAD_REQUEST
                | StatusCode::UNAUTHORIZED
                | StatusCode::CONFLICT
                | StatusCode::TOO_MANY_REQUESTS
        )
    {
        *response.status_mut() = StatusCode::BAD_REQUEST;
    }
    response
}

fn now_ms() -> Result<i64, Failure> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| unavailable())?
        .as_millis()
        .try_into()
        .map_err(|_| unavailable())
}

async fn handle(
    Extension(state): Extension<Runtime>,
    Extension(peer): Extension<Peer>,
    Extension(value): Extension<Value>,
) -> Response {
    let result = async {
        let report = Report::decode(&value)?;
        if !peer.scopes.contains(&(report.world_id, report.channel_id)) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        let latest =
            now_ms()?.saturating_add(i64::from(state.settings.clock_uncertainty_seconds) * 1000);
        if report.observed_at_ms > latest {
            return Err(bad());
        }
        ingest(&state.pool, &state.settings, &peer.name, &report).await
    }
    .await;
    match result {
        Ok(result) => json(&object([
            ("contract_version", Value::Unsigned(1)),
            ("result", string(result)),
        ])),
        Err(status) => guard::failure(status),
    }
}

#[cfg(test)]
#[path = "event_instances_tests.rs"]
mod tests;
