//! Agent-initiated control-plane transport. Only verified TLS extensions authenticate peers.
use crate::control::{canonical, catalog, dispatch, dispositions, result_schema, signer, store};
use axum::{
    Json, Router,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use oteryn_internal_api::guard::{self, Binding, Identity, IdentityMap, JsonRule, RoutePolicy};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{Acquire, PgPool, Postgres, Transaction};
use std::{sync::Arc, time::Duration};
use tokio::sync::Semaphore;
use uuid::Uuid;

mod stream_body;

const MIB: usize = 1024 * 1024;
/// Connection adapter evidence, populated only after certificate verification.
/// The adapter must pass the certificate subject CN, never an HTTP header.
#[derive(Debug, Clone)]
pub struct VerifiedAgent {
    id: String,
    // The TLS adapter creates one per connection and clones it for requests.
    stream_slot: Arc<Semaphore>,
}
impl VerifiedAgent {
    pub fn from_verified_certificate_cn(cn: &str) -> Result<Self, HttpError> {
        let id = cn
            .strip_prefix("oteryn-admin-agent/")
            .ok_or(HttpError::forbidden())?;
        if id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            return Err(HttpError::forbidden());
        }
        Ok(Self {
            id: id.to_owned(),
            stream_slot: Arc::new(Semaphore::new(1)),
        })
    }
    pub fn agent_id(&self) -> &str {
        &self.id
    }
}
/// Agent selection for the internal mTLS adapter (ADR 0047 §1). The verified
/// transport identity (DNS SAN) is the authority; the certificate CN only
/// names which configured agent that identity must match. Anything else,
/// including an SPKI-configured agent on a SAN-only listener, yields no agent.
#[derive(Debug, Clone)]
pub struct AgentIdentities(Vec<(String, Identity)>);
impl AgentIdentities {
    /// `None` when admin control is disabled, so no extension is ever inserted.
    pub fn new(enabled: bool, bindings: &[AgentBinding]) -> Option<Self> {
        enabled.then(|| {
            Self(
                bindings
                    .iter()
                    .map(|b| (b.agent_id.clone(), b.identity.clone()))
                    .collect(),
            )
        })
    }
    /// Reads `PORTAL_ADMIN_CONTROL_ENABLED` and `PORTAL_ADMIN_CONTROL_AGENTS_JSON`
    /// with the same validation as [`configured_router`].
    pub fn configured() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        if !store::Config::from_env().enabled {
            return Ok(None);
        }
        Ok(Self::new(true, &configured_bindings()?))
    }
    /// `cn` and `verified` must come from a leaf certificate the TLS stack verified.
    pub fn verify(&self, cn: &str, verified: &Identity) -> Option<VerifiedAgent> {
        let agent = VerifiedAgent::from_verified_certificate_cn(cn).ok()?;
        let mut entries = self.0.iter().filter(|(id, _)| id == agent.agent_id());
        let (_, identity) = entries.next()?;
        // A duplicate agent id is ambiguous and denied.
        if entries.next().is_some() {
            return None;
        }
        (identity == verified).then_some(agent)
    }
}
#[derive(Debug, Clone)]
pub struct AgentBinding {
    pub agent_id: String,
    pub identity: Identity,
    pub allowed_worlds: Vec<String>,
    pub allowed_nodes: Vec<String>,
    pub result_key: Option<(ed25519_dalek::VerifyingKey, signer::Validity)>,
}
impl AgentBinding {
    pub(crate) fn current_result_key(
        &self,
        now: i64,
    ) -> Option<(ed25519_dalek::VerifyingKey, signer::Validity)> {
        self.result_key
            .filter(|(key, window)| !key.is_weak() && window.contains(now))
    }

    pub(crate) fn allows_target(&self, target: &store::Target) -> bool {
        target
            .world_id
            .as_ref()
            .is_none_or(|id| self.allowed_worlds.contains(id))
            && target.node_id.as_ref().is_none_or(|id| {
                // No configured nodes means the live nodes of the configured Worlds.
                self.allowed_nodes.contains(id)
                    || (self.allowed_nodes.is_empty() && target.world_id.is_some())
            })
    }

    pub(crate) fn allows_agent_scope(&self, agent: &store::Agent) -> bool {
        agent
            .served_worlds
            .iter()
            .all(|id| self.allowed_worlds.contains(id))
            && agent
                .served_nodes
                .iter()
                .all(|id| self.allowed_nodes.contains(id))
    }
}
#[derive(Clone)]
struct Context {
    pool: PgPool,
    store: store::Store,
    binding: AgentBinding,
    registry: Option<Arc<dispatch::Registry>>,
}
#[derive(Debug)]
pub struct HttpError(pub(super) StatusCode, pub(super) &'static str);
impl HttpError {
    pub(super) fn invalid() -> Self {
        Self(StatusCode::BAD_REQUEST, "ADM_INVALID_PARAMS")
    }
    fn forbidden() -> Self {
        Self(StatusCode::FORBIDDEN, "ADM_FORBIDDEN")
    }
    fn untrusted_signer() -> Self {
        Self(StatusCode::FORBIDDEN, "ADM_SIGNER_UNTRUSTED")
    }
    fn limit() -> Self {
        Self(StatusCode::PAYLOAD_TOO_LARGE, "ADM_LIMIT_EXCEEDED")
    }
    fn unknown_operation() -> Self {
        Self(StatusCode::BAD_REQUEST, "ADM_UNKNOWN_OPERATION")
    }
}
impl From<sqlx::Error> for HttpError {
    fn from(_: sqlx::Error) -> Self {
        Self(StatusCode::SERVICE_UNAVAILABLE, "ADM_INTERNAL")
    }
}
impl From<store::Error> for HttpError {
    fn from(e: store::Error) -> Self {
        match e {
            store::Error::Disabled => Self(StatusCode::NOT_FOUND, "ADM_FORBIDDEN"),
            store::Error::InvalidInput => Self::invalid(),
            store::Error::Unavailable => Self(StatusCode::CONFLICT, "ADM_AGENT_SUPERSEDED"),
            store::Error::Conflict => Self(StatusCode::CONFLICT, "ADM_IDEMPOTENCY_CONFLICT"),
            store::Error::NotFound => Self(StatusCode::NOT_FOUND, "ADM_TARGET_NOT_FOUND"),
            store::Error::IllegalTransition => {
                Self(StatusCode::CONFLICT, "ADM_PRECONDITION_FAILED")
            }
            store::Error::SelfApproval | store::Error::DispatchForbidden => Self::forbidden(),
            store::Error::ResultSignerUntrusted => Self::untrusted_signer(),
            store::Error::Storage(e) => e.into(),
            store::Error::Audit(_) => Self(StatusCode::SERVICE_UNAVAILABLE, "ADM_INTERNAL"),
        }
    }
}
impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        (
            self.0,
            Json(json!({"error":{"code":self.1,"retryable": matches!(self.1, "ADM_INTERNAL" | "ADM_TARGET_UNAVAILABLE")}})),
        )
            .into_response()
    }
}
/// One router per configured identity. IdentityMap rejects duplicate transport identities.
/// A single dispatcher chooses the peer by the certificate CN extension, then the
/// existing internal guard verifies its SAN/SPKI binding before parsing any body.
pub fn router(
    pool: PgPool,
    enabled: bool,
    bindings: Vec<AgentBinding>,
) -> Result<Router, guard::ConfigError> {
    router_with_phase2(pool, enabled, bindings, store::Phase2Allowlist::default())
}

pub fn router_with_phase2(
    pool: PgPool,
    enabled: bool,
    bindings: Vec<AgentBinding>,
    phase2: store::Phase2Allowlist,
) -> Result<Router, guard::ConfigError> {
    Ok(router_with_dispatch(pool, enabled, bindings, phase2, None)?
        .merge(super::recovery::disabled_router()))
}

pub(crate) fn router_with_dispatch(
    pool: PgPool,
    enabled: bool,
    bindings: Vec<AgentBinding>,
    phase2: store::Phase2Allowlist,
    registry: Option<Arc<dispatch::Registry>>,
) -> Result<Router, guard::ConfigError> {
    router_with_catalog_reads(pool, enabled, bindings, phase2, registry, false)
}

pub(crate) fn router_with_catalog_reads(
    pool: PgPool,
    enabled: bool,
    bindings: Vec<AgentBinding>,
    phase2: store::Phase2Allowlist,
    registry: Option<Arc<dispatch::Registry>>,
    catalog_reads: bool,
) -> Result<Router, guard::ConfigError> {
    let identities = Arc::new(IdentityMap::new(
        bindings
            .iter()
            .map(|b| Binding {
                identity: b.identity.clone(),
                group: b.agent_id.clone(),
            })
            .collect(),
    )?);
    if enabled && (pool.options().get_max_connections() < 2 || !result_schema::initialize()) {
        return Err(guard::ConfigError);
    }
    // Shared by every configured agent. At most two 90 MiB wire requests
    // may be in receipt, decoding, or storage at the same time.
    let stream_slots = Arc::new(Semaphore::new(2));
    let mut agents = Vec::new();
    for binding in bindings {
        if VerifiedAgent::from_verified_certificate_cn(&format!(
            "oteryn-admin-agent/{}",
            binding.agent_id
        ))
        .is_err()
            || agents.iter().any(|(id, _)| id == &binding.agent_id)
        {
            return Err(guard::ConfigError);
        }
        let context = Context {
            pool: pool.clone(),
            store: store::Store::new(pool.clone(), store::Config { enabled })
                .with_phase2_allowlist(phase2.clone())
                .with_catalog_reads(catalog_reads),
            binding: binding.clone(),
            registry: registry.clone(),
        };
        let small = Router::new()
            .route("/hello", post(hello))
            .route("/channel", post(channel))
            .route("/rollups", post(rollups))
            .route("/heartbeat", post(heartbeat));
        let policy = |max, json| RoutePolicy {
            enabled,
            group: binding.agent_id.clone(),
            max_body_bytes: max,
            max_json_depth: 32,
            json,
        };
        let protect = |r, max, json| guard::protect(r, identities.clone(), policy(max, json));
        let large = stream_body::route(
            Router::new().route("/stream", post(stream)),
            identities.clone(),
            policy(90 * MIB, JsonRule::Object),
            stream_slots.clone(),
        );
        let routes = Router::new()
            .nest(
                "/internal/v1/admin-control",
                protect(small, MIB, JsonRule::Object)
                    .merge(protect(
                        Router::new().route("/results", post(results)),
                        MIB,
                        JsonRule::ValidatedObject(canonical::valid_object),
                    ))
                    .merge(protect(
                        Router::new().route(dispositions::PATH, post(post_disposition)),
                        MIB,
                        JsonRule::ValidatedObject(canonical::valid_object),
                    ))
                    .merge(large),
            )
            .layer(axum::extract::DefaultBodyLimit::disable())
            .with_state(context);
        agents.push((binding.agent_id, routes));
    }
    let dispositions_disabled = registry.is_none() || !enabled;
    let dispatch = Dispatch {
        enabled,
        dispositions_enabled: enabled && registry.is_some(),
        agents: Arc::new(agents),
    };
    let router = Router::new()
        .route(
            "/internal/v1/admin-control/{endpoint}",
            post(|| async { StatusCode::NOT_FOUND }),
        )
        .layer(middleware::from_fn_with_state(dispatch, dispatch_peer));
    Ok(if dispositions_disabled {
        router.route(
            "/internal/v1/admin-control/delivery-dispositions",
            post(|| async { super::recovery::Error::Disabled }),
        )
    } else {
        router
    })
}
#[derive(Clone)]
struct Dispatch {
    enabled: bool,
    dispositions_enabled: bool,
    agents: Arc<Vec<(String, Router)>>,
}
async fn dispatch_peer(State(state): State<Dispatch>, request: Request, _: Next) -> Response {
    let disposition = request.uri().path() == dispositions::FULL_PATH;
    if disposition && !state.dispositions_enabled {
        return dispositions::Error::Disabled.into_response();
    }
    if !state.enabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(peer) = request.extensions().get::<VerifiedAgent>() else {
        return HttpError::forbidden().into_response();
    };
    let Some((_, routes)) = state.agents.iter().find(|(id, _)| id == peer.agent_id()) else {
        return HttpError::forbidden().into_response();
    };
    use tower::ServiceExt;
    let response = match routes.clone().oneshot(request).await {
        Ok(r) => r,
        Err(e) => match e {},
    };
    match response.status() {
        StatusCode::SERVICE_UNAVAILABLE
            if disposition && !response.headers().contains_key("content-type") =>
        {
            dispositions::Error::Unavailable.into_response()
        }
        StatusCode::UNAUTHORIZED => HttpError::forbidden().into_response(),
        StatusCode::BAD_REQUEST if !response.headers().contains_key("content-type") => {
            HttpError::invalid().into_response()
        }
        StatusCode::PAYLOAD_TOO_LARGE if !response.headers().contains_key("content-type") => {
            HttpError::limit().into_response()
        }
        _ => response,
    }
}
async fn post_disposition(
    State(ctx): State<Context>,
    headers: HeaderMap,
    bytes: axum::body::Bytes,
) -> Result<Response, dispositions::Error> {
    dispositions::post(
        &ctx.pool,
        &ctx.binding,
        ctx.registry.as_deref(),
        headers,
        bytes,
    )
    .await
}

fn dispatch_offer(ctx: &Context, headers: &HeaderMap) -> Result<bool, HttpError> {
    if ctx.registry.is_none() {
        return Ok(false);
    }
    let mut offers = headers.get_all(dispatch::HEADER).iter();
    match offers.next() {
        None => Ok(false),
        Some(value) if value == dispatch::CONTRACT && offers.next().is_none() => Ok(true),
        Some(_) => Err(HttpError::invalid()),
    }
}

fn dispatch_response(body: Value, negotiated: bool) -> Response {
    let mut response = Json(body).into_response();
    if negotiated {
        response.headers_mut().insert(
            dispatch::HEADER,
            HeaderValue::from_static(dispatch::CONTRACT),
        );
    }
    response
}

fn check(ctx: &Context, agent: &str, epoch: i64, offered: bool) -> Result<(), HttpError> {
    if agent != ctx.binding.agent_id {
        return Err(HttpError::forbidden());
    }
    let max_epoch = if offered {
        dispatch::MAX_EPOCH
    } else {
        9_007_199_254_740_992
    };
    if !(1..=max_epoch).contains(&epoch) {
        return Err(HttpError::invalid());
    }
    Ok(())
}
fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, HttpError> {
    canonical::encode_wire(&value).map_err(|_| HttpError::invalid())?;
    serde_json::from_value(value).map_err(|_| HttpError::invalid())
}
// The existing guard's bounded decoder rejects duplicate JSON members.
fn body<T: serde::de::DeserializeOwned>(
    raw: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Result<T, HttpError> {
    decode(raw.map_err(|_| HttpError::invalid())?.0)
}
/// Game agent hello framing, ratified 2026-11-19. Operation kinds come from the
/// trusted catalogue, never from the agent.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hello {
    agent_id: String,
    build_revision: String,
    catalog_digest: String,
    operations: Vec<HelloOperation>,
    worlds: Vec<String>,
    nodes: Vec<String>,
    owner_epoch: i64,
    clock: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HelloOperation {
    operation: String,
    version: i32,
}
fn advertised(
    operations: Vec<HelloOperation>,
    phase2: &store::Phase2Allowlist,
    catalog_reads: bool,
) -> Result<Vec<store::AdvertisedOperation>, HttpError> {
    if operations.len() > store::MAX_ADVERTISED_OPERATIONS {
        return Err(HttpError::invalid());
    }
    let mut accepted = Vec::with_capacity(operations.len());
    for op in operations {
        let kind = if catalog::StaffOperation::lookup(&op.operation).is_some() {
            // An unknown version is an error; a known one registers only when allowlisted.
            let kind = catalog::advertised_kind(&op.operation, op.version);
            if kind.is_some() && phase2.operation(&op.operation, op.version).is_none() {
                continue;
            }
            kind
        } else if catalog::phase2_operation(&op.operation).is_some() {
            let Some(entry) = phase2.operation(&op.operation, op.version) else {
                continue;
            };
            Some(entry.kind)
        } else if catalog::phase3_operation(&op.operation).is_some() {
            // Known phase-3 operations register only when allowlisted.
            let Some(entry) = phase2.phase3_operation(&op.operation, op.version) else {
                continue;
            };
            Some(entry.kind)
        } else {
            catalog::advertised_kind(&op.operation, op.version).or_else(|| {
                (catalog_reads
                    && op.version == 1
                    && catalog::AGENT_CATALOG_READS.contains(&op.operation.as_str()))
                .then_some(signer::Kind::Query)
            })
        };
        let kind = match kind {
            Some(signer::Kind::Command) => store::Kind::Command,
            Some(signer::Kind::Query) => store::Kind::Query,
            None => return Err(HttpError::unknown_operation()),
        };
        accepted.push(store::AdvertisedOperation {
            operation: op.operation,
            operation_version: op.version,
            kind,
        });
    }
    Ok(accepted)
}
fn valid_clock(clock: &str) -> Result<(), HttpError> {
    time::OffsetDateTime::parse(clock, &time::format_description::well_known::Rfc3339)
        .map(|_| ())
        .map_err(|_| HttpError::invalid())
}
async fn hello(
    State(ctx): State<Context>,
    headers: HeaderMap,
    raw: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, HttpError> {
    let h: Hello = body(raw)?;
    let offered = dispatch_offer(&ctx, &headers)?;
    check(&ctx, &h.agent_id, h.owner_epoch, offered)?;
    if !h
        .worlds
        .iter()
        .all(|id| ctx.binding.allowed_worlds.contains(id))
        || !h
            .nodes
            .iter()
            .all(|id| ctx.binding.allowed_nodes.contains(id))
    {
        return Err(HttpError::forbidden());
    }
    valid_clock(&h.clock)?;
    let advertised_operations =
        advertised(h.operations, ctx.store.phase2(), ctx.store.catalog_reads())?;
    let digest = URL_SAFE_NO_PAD
        .decode(&h.catalog_digest)
        .map_err(|_| HttpError::invalid())?;
    let mut tx = ctx.pool.begin().await?;
    crate::rbac::mutation_budget(&mut tx).await?;
    // Control ownership precedes HTTP ownership (crates/admin/src/rbac/README.md).
    store::ownership_lock(&mut tx, false).await?;
    ingress_lock(&mut tx, false).await?;
    // A competing owner at the same or newer epoch makes this hello ambiguous.
    let conflict:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM admin_control_agents WHERE agent_id<>$1 AND owner_epoch >= $2 AND (served_worlds && $3 OR served_nodes && $4))")
        .bind(&h.agent_id).bind(h.owner_epoch).bind(&h.worlds).bind(&h.nodes).fetch_one(&mut *tx).await?;
    if conflict && !offered {
        return Err(store::Error::Unavailable.into());
    }
    ctx.store
        .register_agent_in(
            &mut tx,
            &store::AgentHello {
                agent_id: h.agent_id.clone(),
                build: h.build_revision,
                catalog_digest: digest,
                advertised_operations,
                served_worlds: h.worlds,
                served_nodes: h.nodes,
                owner_epoch: h.owner_epoch,
            },
        )
        .await?;
    let negotiated = if let Some(registry) = ctx.registry.as_ref().filter(|_| offered) {
        dispatch::negotiate(&mut tx, registry, &h.agent_id, h.owner_epoch).await?
    } else {
        dispatch::revoke_negotiation(&mut tx, &h.agent_id).await?;
        false
    };
    tx.commit().await?;
    Ok(dispatch_response(
        json!({"status":"registered"}),
        negotiated,
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Poll {
    agent_id: String,
    owner_epoch: i64,
    #[serde(default)]
    wait_seconds: u8,
    #[serde(default = "max_batch")]
    limit: u32,
}
const fn max_batch() -> u32 {
    32
}
async fn channel(
    State(ctx): State<Context>,
    headers: HeaderMap,
    raw: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, HttpError> {
    let p: Poll = body(raw)?;
    let offered = dispatch_offer(&ctx, &headers)?;
    check(&ctx, &p.agent_id, p.owner_epoch, offered)?;
    if p.wait_seconds > 25 || !(1..=max_batch()).contains(&p.limit) {
        return Err(HttpError::invalid());
    }
    let legacy_validity = if offered {
        None
    } else {
        Some(
            ctx.binding
                .current_result_key(time::OffsetDateTime::now_utc().unix_timestamp())
                .ok_or_else(HttpError::untrusted_signer)?
                .1,
        )
    };
    let mut tx = ctx.pool.begin().await?;
    crate::rbac::mutation_budget(&mut tx).await?;
    if offered {
        store::ownership_lock(&mut tx, true).await?;
    }
    ingress_lock(&mut tx, true).await?;
    let negotiated = if let Some(registry) = ctx.registry.as_ref().filter(|_| offered) {
        dispatch::session(&mut tx, registry, &p.agent_id, p.owner_epoch, true).await?
    } else {
        dispatch::check_bare_admission(&mut tx).await?;
        None
    };
    if let (Some(registry), Some(negotiated)) = (&ctx.registry, &negotiated) {
        let reference = super::replay::lookup_ref(&headers, offered, p.wait_seconds, p.limit)
            .map_err(replay_http_error)?;
        let mut after = 0;
        let mut item = None;
        loop {
            let pending = match reference {
                Some(reference) => Some(reference),
                None => super::replay::pending(
                    &mut tx,
                    &negotiated.admission.environment,
                    &p.agent_id,
                    p.owner_epoch,
                    negotiated.admission.admission_generation,
                    after,
                )
                .await
                .map_err(replay_http_error)?,
            };
            let Some(id) = pending else { break };
            // Release request, dispatch and account locks before inspecting another replay.
            let mut candidate = tx.begin().await?;
            crate::rbac::mutation_budget(&mut candidate).await?;
            item = super::replay::lookup(
                &ctx.pool,
                &mut candidate,
                registry,
                negotiated,
                super::replay::Poll {
                    binding: &ctx.binding,
                    epoch: p.owner_epoch,
                    reference: id,
                    exact: reference.is_some(),
                },
            )
            .await
            .map_err(replay_http_error)?;
            if item.is_some() || reference.is_some() {
                candidate.commit().await?;
                break;
            }
            candidate.rollback().await?;
            after = id;
        }
        if item.is_some() || reference.is_some() {
            tx.commit().await?;
            ctx.store.heartbeat(&p.agent_id, p.owner_epoch).await?;
            return Ok(dispatch_items(item.into_iter()));
        }
    } else if ctx.registry.is_some() && headers.contains_key(super::replay::HEADER) {
        return Err(HttpError::invalid());
    }
    let validity = legacy_validity
        .or(negotiated.map(|session| session.validity))
        .ok_or_else(HttpError::untrusted_signer)?;
    if !offered {
        session(&mut tx, &ctx.binding, p.owner_epoch, false).await?;
    }
    tx.commit().await?;
    ctx.store.heartbeat(&p.agent_id, p.owner_epoch).await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(u64::from(p.wait_seconds));
    loop {
        if !offered && !validity.contains(time::OffsetDateTime::now_utc().unix_timestamp()) {
            return Err(HttpError::untrusted_signer());
        }
        let scope = store::ChannelDelivery {
            worlds: &ctx.binding.allowed_worlds,
            nodes: &ctx.binding.allowed_nodes,
            validity,
        };
        let (requests, items) = if let Some(registry) = &ctx.registry {
            ctx.store
                .claim_dispatch_channel(
                    &p.agent_id,
                    p.owner_epoch,
                    p.limit,
                    scope,
                    registry,
                    offered,
                )
                .await?
        } else {
            (
                ctx.store
                    .claim_channel(&p.agent_id, p.owner_epoch, p.limit, scope)
                    .await?,
                Vec::new(),
            )
        };
        if offered {
            if !items.is_empty() || tokio::time::Instant::now() >= deadline {
                return Ok(dispatch_items(items.into_iter()));
            }
        } else if !requests.is_empty() || tokio::time::Instant::now() >= deadline {
            let mut envelopes = Vec::new();
            for r in requests {
                let mut value: Value = serde_json::from_slice(&r.canonical_envelope)
                    .map_err(|_| HttpError(StatusCode::SERVICE_UNAVAILABLE, "ADM_INTERNAL"))?;
                let object = value.as_object_mut().ok_or(HttpError::invalid())?;
                object.insert(
                    "signature".into(),
                    Value::String(URL_SAFE_NO_PAD.encode(r.signature)),
                );
                envelopes.push(value);
            }
            return Ok(dispatch_response(Value::Array(envelopes), false));
        }
        tokio::time::sleep_until(
            deadline.min(tokio::time::Instant::now() + Duration::from_millis(100)),
        )
        .await;
    }
}
fn dispatch_items(items: impl Iterator<Item = Vec<u8>>) -> Response {
    let mut bytes = vec![b'['];
    for (index, item) in items.enumerate() {
        if index != 0 {
            bytes.push(b',');
        }
        bytes.extend(item);
    }
    bytes.push(b']');
    (
        [
            (
                axum::http::header::CONTENT_TYPE.as_str(),
                "application/json",
            ),
            (dispatch::HEADER, dispatch::CONTRACT),
        ],
        bytes,
    )
        .into_response()
}

fn replay_http_error(error: super::recovery::Error) -> HttpError {
    use super::recovery::Error;
    match error {
        Error::Invalid => HttpError::invalid(),
        Error::UnknownOperation => HttpError::unknown_operation(),
        Error::Disabled => HttpError(StatusCode::NOT_FOUND, "ADM_CONTROL_MISSING"),
        Error::Superseded => HttpError(StatusCode::CONFLICT, "ADM_AGENT_SUPERSEDED"),
        Error::Limit => HttpError::limit(),
        Error::Forbidden => HttpError::forbidden(),
        Error::Untrusted => HttpError::untrusted_signer(),
        Error::Conflict => dispatch_conflict(),
        Error::BadSignature => HttpError(StatusCode::FORBIDDEN, "ADM_BAD_SIGNATURE"),
        Error::Missing => HttpError(StatusCode::NOT_FOUND, "ADM_TARGET_NOT_FOUND"),
        Error::Storage(error) => error.into(),
        Error::Fence(error) => error.into(),
    }
}

fn publication(
    ctx: &Context,
    headers: &HeaderMap,
) -> Result<Option<(i64, dispatch::Publication)>, HttpError> {
    if ctx.registry.is_none() {
        return Ok(None);
    }
    let mut values = headers.get_all("oteryn-admin-publication").iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(HttpError::invalid());
    }
    if value.len() > 2048 {
        return Err(HttpError::limit());
    }
    dispatch::Publication::parse(value.as_bytes(), "result")
        .map(Some)
        .ok_or_else(HttpError::invalid)
}

fn dispatch_conflict() -> HttpError {
    HttpError(StatusCode::UNPROCESSABLE_ENTITY, "ADM_IDEMPOTENCY_CONFLICT")
}

async fn authorize_publication(
    connection: &mut sqlx::PgConnection,
    ctx: &Context,
    reference: i64,
    proof: &dispatch::Publication,
    result: &signer::ResultEnvelope,
    payload: &Value,
) -> Result<(store::Request, dispatch::Delivery), HttpError> {
    let hidden = || HttpError(StatusCode::NOT_FOUND, "ADM_TARGET_NOT_FOUND");
    let state = dispatch::admission(connection).await?.ok_or_else(hidden)?;
    let candidate = dispatch::delivery(&mut *connection, &state.environment, reference)
        .await?
        .filter(|row| row.agent_id == ctx.binding.agent_id)
        .ok_or_else(hidden)?;
    dispatch::lock_request(connection, candidate.logical_request_id).await?;
    let request: store::Request =
        sqlx::query_as("SELECT * FROM admin_control_requests WHERE request_id=$1 FOR UPDATE")
            .bind(candidate.logical_request_id)
            .fetch_one(&mut *connection)
            .await?;
    let row = dispatch::lock_delivery(connection, &state.environment, reference)
        .await?
        .filter(|row| {
            row.agent_id == ctx.binding.agent_id && row.logical_request_id == request.request_id
        })
        .ok_or_else(hidden)?;
    if proof.publisher_agent_id != ctx.binding.agent_id
        || !ctx.binding.allows_target(&request.target.0)
    {
        return Err(HttpError::forbidden());
    }
    let owner = dispatch::route_owner(&mut *connection, &row.environment, &row.route)
        .await?
        .ok_or(HttpError(
            StatusCode::SERVICE_UNAVAILABLE,
            "ADM_TARGET_UNAVAILABLE",
        ))?;
    if owner.owner_epoch > row.owner_epoch || owner.agent_id != row.agent_id {
        return Err(HttpError(StatusCode::CONFLICT, "ADM_AGENT_SUPERSEDED"));
    }
    if owner.owner_epoch != row.owner_epoch
        || proof.publishing_epoch != row.owner_epoch
        || row.admission_generation != Some(state.admission_generation)
        || row.mode != "execute"
    {
        return Err(HttpError::forbidden());
    }
    let registry = ctx.registry.as_deref().ok_or_else(HttpError::forbidden)?;
    let session = dispatch::session(
        connection,
        registry,
        &row.agent_id,
        proof.publishing_epoch,
        true,
    )
    .await?
    .ok_or_else(HttpError::forbidden)?;
    if !proof.verify(&session.key, payload)
        || signer::verify_result(
            result,
            &session.key,
            session.validity,
            session.admission.now.unix_timestamp(),
        )
        .is_err()
    {
        return Err(HttpError(StatusCode::FORBIDDEN, "ADM_BAD_SIGNATURE"));
    }
    let signed_request = super::retention::live_mapping_payload(&row, session.admission.now)
        .ok_or_else(dispatch_conflict)?;
    let expected = dispatch::signed_request(&request.canonical_envelope, &request.signature)?;
    if proof.route != row.route
        || proof.request_fingerprint != row.request_fingerprint
        || row.request_fingerprint != dispatch::fingerprint(signed_request)
        || signed_request != dispatch::exact_bytes(&expected)?
        || row.delivery_id != result.request_id
        || row.admin_operation_id != result.admin_operation_id
        || request.request_id != result.request_id
        || request.admin_operation_id != result.admin_operation_id
    {
        return Err(dispatch_conflict());
    }
    if let Some(node) = &request.target.node_id {
        let bound: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM admin_control_node_worlds
              WHERE environment=$1 AND node_id=$2 AND world_id::text=$3)",
        )
        .bind(&row.environment)
        .bind(node)
        .bind(&request.target.world_id)
        .fetch_one(connection)
        .await?;
        if !bound {
            return Err(HttpError::forbidden());
        }
    }
    Ok((request, row))
}

async fn results(
    State(ctx): State<Context>,
    headers: HeaderMap,
    raw: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, HttpError> {
    let e: signer::ResultEnvelope = body(raw)?;
    if e.agent_id != ctx.binding.agent_id {
        return Err(HttpError::forbidden());
    }
    let publication = publication(&ctx, &headers)?;
    let negotiated = publication.is_some()
        || (ctx.registry.is_some()
            && headers
                .get(dispatch::HEADER)
                .is_some_and(|value| value == dispatch::CONTRACT));
    record_result(&ctx, headers, e, publication)
        .await
        .map_err(|error| {
            if negotiated && error.0 == StatusCode::SERVICE_UNAVAILABLE && error.1 == "ADM_INTERNAL"
            {
                HttpError(StatusCode::SERVICE_UNAVAILABLE, "ADM_TARGET_UNAVAILABLE")
            } else {
                error
            }
        })
}

async fn record_result(
    ctx: &Context,
    headers: HeaderMap,
    e: signer::ResultEnvelope,
    publication: Option<(i64, dispatch::Publication)>,
) -> Result<Json<Value>, HttpError> {
    let validity = if publication.is_none() {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let (key, validity) = ctx
            .binding
            .current_result_key(now)
            .ok_or_else(HttpError::untrusted_signer)?;
        signer::verify_result(&e, &key, validity, now)
            .map_err(|_| HttpError(StatusCode::FORBIDDEN, "ADM_BAD_SIGNATURE"))?;
        Some(validity)
    } else {
        None
    };
    let payload = serde_json::to_value(&e).map_err(|_| HttpError::invalid())?;
    let status = store::Status::from(e.status);
    let mut tx = ctx.pool.begin().await?;
    crate::rbac::mutation_budget(&mut tx).await?;
    // Control ownership precedes HTTP ownership (crates/admin/src/rbac/README.md).
    store::ownership_lock(&mut tx, true).await?;
    ingress_lock(&mut tx, true).await?;
    let (request, epoch, delivery) = if let Some((reference, proof)) = &publication {
        let (request, row) =
            authorize_publication(&mut tx, ctx, *reference, proof, &e, &payload).await?;
        (request, row.owner_epoch, Some(row))
    } else {
        lock_request(&mut tx, e.request_id).await?;
        let epoch = store::delivery_epoch(&mut tx, &e.agent_id, e.request_id).await?;
        owns_request(&mut tx, &ctx.binding, epoch, e.request_id, false).await?;
        let request: store::Request =
            sqlx::query_as("SELECT * FROM admin_control_requests WHERE request_id=$1 FOR UPDATE")
                .bind(e.request_id)
                .fetch_one(&mut *tx)
                .await?;
        if !ctx.binding.allows_target(&request.target.0) {
            return Err(store::Error::Unavailable.into());
        }
        (request, epoch, None)
    };
    if let Some(row) = &delivery
        && let Some(outcome) = row.outcome.as_deref()
    {
        let duplicate: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM admin_control_results WHERE request_id=$1 AND agent_id=$2 AND payload=$3)",
        ).bind(e.request_id).bind(&e.agent_id).bind(&payload).fetch_one(&mut *tx).await?;
        if outcome == "ordinary_result" && duplicate {
            store::project_retained_namelock(&mut tx, &request).await?;
            tx.commit().await?;
            return Ok(Json(json!({"status":"recorded"})));
        }
        return Err(dispatch_conflict());
    }
    let mapping = if delivery.is_none() {
        super::bridge::lock_mapping(&mut tx, request.request_id).await?
    } else {
        None
    };
    if delivery.is_none() && (ctx.registry.is_some() || mapping.is_some()) {
        let now = super::retention::db_now(&mut tx).await?;
        if super::retention::bare_mapping_expired(&mut tx, e.request_id, now).await? {
            return Err(if ctx.registry.is_some() {
                dispatch_conflict()
            } else {
                store::Error::Conflict.into()
            });
        }
    }
    if let Some(mapping) = &mapping {
        super::bridge::validate_publisher(&mut tx, mapping, &e.agent_id, epoch).await?;
    }
    let bare_delivery = if delivery.is_none() && mapping.is_none() {
        dispatch::lock_execution_delivery(&mut tx, request.request_id, ctx.registry.is_some())
            .await?
    } else {
        None
    };
    if let Some(row) = &bare_delivery
        && row.admission_generation.is_some()
    {
        if row.outcome.is_some() {
            return Err(store::Error::IllegalTransition.into());
        }
        return Err(HttpError::forbidden());
    }
    let phase2 = store::phase2_signed(&mut tx, request.request_id).await?;
    if !phase2 && !result_schema::qualified_read(&request) {
        return Err(HttpError::unknown_operation());
    }
    let now: time::OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *tx)
        .await?;
    if validity.is_some_and(|validity| !validity.contains(now.unix_timestamp())) {
        return Err(HttpError::untrusted_signer());
    }
    if !phase2 && !result_schema::valid_receipt(&request, &e, &payload, now) {
        return Err(HttpError::invalid());
    }
    if phase2
        && request.dry_run
        && !result_schema::valid_operation_receipt(&request, &e, &payload, now)
    {
        return Err(HttpError::invalid());
    }
    if phase2
        && super::commands::refuse_invalid_result(&mut tx, &request, &e, &payload, now).await?
    {
        tx.commit().await?;
        return Err(HttpError::invalid());
    }
    if let Some(mapping) = &mapping
        && super::bridge::check_result(
            &mut tx,
            mapping,
            &request,
            &e,
            &payload,
            now,
            (
                ctx.registry.as_deref(),
                ctx.registry.is_some()
                    && headers
                        .get(dispatch::HEADER)
                        .is_some_and(|value| value == dispatch::CONTRACT),
            ),
        )
        .await?
    {
        store::project_retained_namelock(&mut tx, &request).await?;
        tx.commit().await?;
        return Ok(Json(json!({"status":"recorded"})));
    }
    let duplicate: bool = if !phase2 || bare_delivery.is_some() {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM admin_control_results
             WHERE request_id=$1 AND agent_id=$2 AND payload=$3)",
        )
        .bind(e.request_id)
        .bind(&e.agent_id)
        .bind(&payload)
        .fetch_one(&mut *tx)
        .await?
    } else {
        false
    };
    if let Some(row) = &bare_delivery
        && mapping.is_none()
    {
        if phase2
            && !store::valid_phase2_receipt(&mut tx, &request, &e, &payload, now, duplicate).await?
        {
            return Err(HttpError::invalid());
        }
        dispositions::guard_bare_result(&mut tx, row, &request, epoch, status, &payload, duplicate)
            .await?;
    }
    if !duplicate {
        ctx.store
            .record_result_in_mode(
                &mut tx,
                &store::NewResult {
                    request_id: e.request_id,
                    agent_id: e.agent_id.clone(),
                    status,
                    game_ledger_id: e.game_ledger_id.clone(),
                    error_code: e.error.as_ref().map(|e| e.code.clone()),
                    payload,
                },
                epoch,
                delivery.is_some(),
            )
            .await
            .map_err(|error| match error {
                store::Error::IllegalTransition if delivery.is_some() => {
                    HttpError(StatusCode::UNPROCESSABLE_ENTITY, "ADM_PRECONDITION_FAILED")
                }
                store::Error::Conflict if delivery.is_some() => dispatch_conflict(),
                error => error.into(),
            })?;
    }
    if phase2 {
        store::project_namelock(
            &mut tx,
            &request,
            status,
            &e.result.0,
            e.game_ledger_id.as_deref(),
        )
        .await?;
    }
    if let Some(row) = bare_delivery.as_ref().or(delivery.as_ref())
        && row.outcome.is_none()
        && !matches!(status, store::Status::Accepted | store::Status::InProgress)
    {
        let changed = sqlx::query(
            "UPDATE admin_control_deliveries SET outcome='ordinary_result'
             WHERE environment=$1 AND dispatch_ref=$2 AND outcome IS NULL",
        )
        .bind(&row.environment)
        .bind(row.dispatch_ref)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if changed != 1 {
            return Err(if delivery.is_some() {
                dispatch_conflict()
            } else {
                store::Error::Conflict.into()
            });
        }
    }
    if let Some(mapping) = mapping {
        super::bridge::settle(&mut tx, &mapping.environment, mapping.dispatch_ref).await?;
    }
    tx.commit().await?;
    Ok(Json(json!({"status":"recorded"})))
}
async fn lock_request(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<(), HttpError> {
    dispatch::lock_request(tx, id).await?;
    Ok(())
}
async fn owns_request(
    tx: &mut Transaction<'_, Postgres>,
    binding: &AgentBinding,
    epoch: i64,
    id: Uuid,
    negotiated: bool,
) -> Result<(), HttpError> {
    let owns: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM admin_control_requests r
            JOIN admin_control_agents a ON a.agent_id=r.agent_id
            WHERE r.request_id=$1 AND a.agent_id=$2 AND a.owner_epoch=$3
              AND a.served_worlds <@ $4 AND a.served_nodes <@ $5
              AND (r.target->>'world_id' IS NULL OR r.target->>'world_id'=ANY(a.served_worlds))
              AND (r.target->>'node_id' IS NULL OR r.target->>'node_id'=ANY(a.served_nodes)
                OR (cardinality(a.served_nodes)=0 AND cardinality($5::text[])=0
                    AND r.target->>'world_id' IS NOT NULL))
              AND ($6 OR NOT EXISTS (
                  SELECT 1 FROM admin_control_agents b
                  WHERE b.agent_id<>a.agent_id AND b.owner_epoch>=a.owner_epoch
                    AND (r.target->>'world_id'=ANY(b.served_worlds)
                      OR r.target->>'node_id'=ANY(b.served_nodes))
              ))
        )",
    )
    .bind(id)
    .bind(&binding.agent_id)
    .bind(epoch)
    .bind(&binding.allowed_worlds)
    .bind(&binding.allowed_nodes)
    .bind(negotiated)
    .fetch_one(&mut **tx)
    .await?;
    if !owns {
        return Err(store::Error::Unavailable.into());
    }
    Ok(())
}

async fn authorize_stream_assignment(
    tx: &mut Transaction<'_, Postgres>,
    registry: &dispatch::Registry,
    delivery: &dispatch::Delivery,
    agent: &str,
    epoch: i64,
) -> Result<(), HttpError> {
    let owner = dispatch::route_owner(&mut **tx, &delivery.environment, &delivery.route)
        .await?
        .ok_or(store::Error::Unavailable)?;
    if delivery.agent_id != agent
        || delivery.owner_epoch != epoch
        || owner.agent_id != agent
        || owner.owner_epoch != epoch
    {
        return Err(store::Error::Unavailable.into());
    }
    let session = dispatch::session(tx, registry, agent, epoch, true)
        .await?
        .ok_or(store::Error::DispatchForbidden)?;
    if delivery.environment != session.admission.environment
        || delivery.admission_generation != Some(session.admission.admission_generation)
    {
        return Err(store::Error::DispatchForbidden.into());
    }
    Ok(())
}

async fn stream(
    State(ctx): State<Context>,
    mut request: Request,
) -> Result<Json<Value>, HttpError> {
    let p = request
        .extensions_mut()
        .remove::<stream_body::Parsed>()
        .ok_or_else(HttpError::invalid)?;
    check(&ctx, &p.agent_id, p.owner_epoch, false)?;
    if p.chunks.items.is_empty() || p.chunks.overflow {
        return Err(HttpError::limit());
    }
    let mut chunks = Vec::new();
    for c in p.chunks.items {
        if c.index >= 64 || c.data.len() > MIB.div_ceil(3) * 4 {
            return Err(HttpError::limit());
        }
        let bytes = URL_SAFE_NO_PAD
            .decode(c.data)
            .map_err(|_| HttpError::invalid())?;
        if bytes.len() > MIB {
            return Err(HttpError::limit());
        }
        chunks.push((c.index, bytes));
    }
    let mut tx = ctx.pool.begin().await?;
    crate::rbac::mutation_budget(&mut tx).await?;
    store::ownership_lock(&mut tx, true).await?;
    ingress_lock(&mut tx, true).await?;
    lock_request(&mut tx, p.request_id).await?;
    let epoch = store::delivery_epoch(&mut tx, &p.agent_id, p.request_id).await?;
    if epoch != p.owner_epoch {
        return Err(store::Error::Unavailable.into());
    }
    if ctx.registry.is_none() {
        owns_request(&mut tx, &ctx.binding, epoch, p.request_id, false).await?;
        // The original-request advisory lock also fences mapping creation.
        // An unmapped exact retry needs no row lock or write.
        let (indices, payloads): (Vec<i32>, Vec<&[u8]>) = chunks
            .iter()
            .map(|(index, bytes)| (i32::from(*index), bytes.as_slice()))
            .unzip();
        let stored: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS (
                 SELECT 1 FROM admin_control_legacy_mappings WHERE original_request_id=$1
             ) AND NOT EXISTS (
                 SELECT 1 FROM unnest($2::int[], $3::bytea[]) AS incoming(chunk_index,payload)
                 WHERE NOT EXISTS (
                     SELECT 1 FROM admin_control_stream_chunks c
                     WHERE c.request_id=$1 AND c.chunk_index=incoming.chunk_index
                       AND c.payload=incoming.payload
                 )
             )",
        )
        .bind(p.request_id)
        .bind(indices)
        .bind(payloads)
        .fetch_one(&mut *tx)
        .await?;
        if stored {
            tx.commit().await?;
            return Ok(Json(json!({"status":"stored"})));
        }
    }
    sqlx::query_scalar::<_, Uuid>(
        "SELECT request_id FROM admin_control_requests WHERE request_id=$1 FOR UPDATE",
    )
    .bind(p.request_id)
    .fetch_one(&mut *tx)
    .await?;
    let mapping = super::bridge::lock_mapping(&mut tx, p.request_id).await?;
    let delivery = if mapping.is_none() {
        dispatch::lock_execution_delivery(&mut tx, p.request_id, ctx.registry.is_some()).await?
    } else {
        None
    };
    if let Some(registry) = ctx.registry.as_deref() {
        let negotiated = delivery
            .as_ref()
            .filter(|row| row.admission_generation.is_some());
        if let Some(assignment) = negotiated {
            authorize_stream_assignment(&mut tx, registry, assignment, &p.agent_id, epoch).await?;
        }
        owns_request(
            &mut tx,
            &ctx.binding,
            epoch,
            p.request_id,
            negotiated.is_some(),
        )
        .await?;
    }
    if let Some(mapping) = &mapping {
        super::bridge::validate_publisher(&mut tx, mapping, &p.agent_id, epoch).await?;
    }
    let fenced_delivery =
        delivery.is_some_and(|row| row.admission_generation.is_none() || row.outcome.is_some());
    let mut fenced_chunk = false;
    for (index, bytes) in chunks {
        let existing: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT payload FROM admin_control_stream_chunks
             WHERE request_id=$1 AND chunk_index=$2 AND ($3::text IS NULL OR agent_id=$3)",
        )
        .bind(p.request_id)
        .bind(i32::from(index))
        .bind(mapping.as_ref().map(|_| p.agent_id.as_str()))
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(old) = existing {
            if old != bytes {
                return Err(store::Error::Conflict.into());
            }
        } else if fenced_delivery || mapping.is_some() {
            fenced_chunk = true;
        } else {
            sqlx::query("INSERT INTO admin_control_stream_chunks(request_id,chunk_index,agent_id,payload) VALUES($1,$2,$3,$4)").bind(p.request_id).bind(i32::from(index)).bind(&p.agent_id).bind(bytes).execute(&mut *tx).await?;
        }
    }
    if fenced_chunk {
        return Err(store::Error::IllegalTransition.into());
    }
    tx.commit().await?;
    Ok(Json(json!({"status":"stored"})))
}
/// Game heartbeat framing, ratified 2026-11-19: liveness with an optional health snapshot.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Heartbeat {
    agent_id: String,
    owner_epoch: i64,
    clock: String,
    #[serde(default)]
    health: Option<canonical::Json>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rollup {
    agent_id: String,
    owner_epoch: i64,
    key: String,
    payload: canonical::Json,
}
async fn heartbeat(
    State(ctx): State<Context>,
    raw: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, HttpError> {
    let p: Heartbeat = body(raw)?;
    check(&ctx, &p.agent_id, p.owner_epoch, false)?;
    valid_clock(&p.clock)?;
    if p.health.as_ref().is_some_and(|h| !h.0.is_object()) {
        return Err(HttpError::invalid());
    }
    let mut tx = ctx.pool.begin().await?;
    crate::rbac::mutation_budget(&mut tx).await?;
    store::ownership_lock(&mut tx, false).await?;
    ingress_lock(&mut tx, true).await?;
    telemetry_session(&mut tx, &ctx, p.owner_epoch).await?;
    sqlx::query("UPDATE admin_control_agents SET last_seen_at=clock_timestamp(),updated_at=clock_timestamp() WHERE agent_id=$1 AND owner_epoch=$2").bind(&p.agent_id).bind(p.owner_epoch).execute(&mut *tx).await?;
    if let Some(health) = p.health {
        sqlx::query("INSERT INTO admin_control_health(agent_id,owner_epoch,payload) VALUES($1,$2,$3) ON CONFLICT(agent_id) DO UPDATE SET owner_epoch=EXCLUDED.owner_epoch,payload=EXCLUDED.payload,updated_at=clock_timestamp() WHERE admin_control_health.owner_epoch<=EXCLUDED.owner_epoch")
            .bind(p.agent_id).bind(p.owner_epoch).bind(health.0).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(Json(json!({"status":"recorded"})))
}
async fn rollups(
    State(ctx): State<Context>,
    raw: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>, HttpError> {
    let p: Rollup = body(raw)?;
    check(&ctx, &p.agent_id, p.owner_epoch, false)?;
    if p.key.trim().is_empty() || p.key.len() > 256 || !p.payload.0.is_object() {
        return Err(HttpError::invalid());
    }
    let mut tx = ctx.pool.begin().await?;
    crate::rbac::mutation_budget(&mut tx).await?;
    store::ownership_lock(&mut tx, false).await?;
    ingress_lock(&mut tx, true).await?;
    telemetry_session(&mut tx, &ctx, p.owner_epoch).await?;
    sqlx::query("UPDATE admin_control_agents SET last_seen_at=clock_timestamp(),updated_at=clock_timestamp() WHERE agent_id=$1 AND owner_epoch=$2").bind(&p.agent_id).bind(p.owner_epoch).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO analytics_cache(agent_id,cache_key,owner_epoch,payload) VALUES($1,$2,$3,$4) ON CONFLICT(agent_id,cache_key) DO UPDATE SET owner_epoch=EXCLUDED.owner_epoch,payload=EXCLUDED.payload,updated_at=clock_timestamp() WHERE analytics_cache.owner_epoch<=EXCLUDED.owner_epoch")
        .bind(&p.agent_id).bind(p.key).bind(p.owner_epoch).bind(p.payload.0).execute(&mut *tx).await?;
    // The agent row is locked until commit, serializing per-agent eviction.
    sqlx::query(
        "DELETE FROM analytics_cache WHERE agent_id=$1 AND cache_key IN (
        SELECT cache_key FROM analytics_cache WHERE agent_id=$1
        ORDER BY updated_at DESC,cache_key OFFSET 256)",
    )
    .bind(&p.agent_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(json!({"status":"stored"})))
}

#[cfg(test)]
#[path = "http_tests.rs"]
pub(super) mod tests;

pub fn namelock_ready() -> Result<bool, Box<dyn std::error::Error>> {
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    Ok(store::Config::from_env().enabled
        && store::Phase2Allowlist::from_env()?
            .operation("staff.namelock", 1)
            .is_some()
        && configured_bindings()?.iter().any(|binding| {
            !binding.allowed_worlds.is_empty() && binding.current_result_key(now).is_some()
        }))
}

/// Startup configuration contains public identities and public verification keys only.
pub fn configured_router(pool: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    let enabled = store::Config::from_env().enabled;
    if !enabled {
        return Ok(router(pool, false, Vec::new())?);
    }
    let bindings = configured_bindings()?;
    let evidence = super::recovery::router(pool.clone(), &bindings)?;
    Ok(router_with_catalog_reads(
        pool,
        true,
        bindings,
        store::Phase2Allowlist::from_env()?,
        dispatch::Registry::from_env()?.map(Arc::new),
        catalog::catalog_reads_enabled(),
    )?
    .merge(evidence))
}

pub(crate) fn configured_bindings() -> Result<Vec<AgentBinding>, Box<dyn std::error::Error>> {
    let config = std::env::var("PORTAL_ADMIN_CONTROL_AGENTS_JSON")?;
    let bindings: Vec<ConfiguredAgent> = serde_json::from_str(&config)?;
    if bindings.is_empty() {
        return Err(guard::ConfigError.into());
    }
    let bindings = bindings
        .into_iter()
        .map(|b| {
            let peer = VerifiedAgent::from_verified_certificate_cn(&b.cn)
                .map_err(|_| guard::ConfigError)?;
            let identity = match b.identity {
                ConfiguredIdentity::San(s) => Identity::san(&s)?,
                ConfiguredIdentity::Spki(s) => Identity::spki_sha256(
                    URL_SAFE_NO_PAD
                        .decode(s)
                        .map_err(|_| guard::ConfigError)?
                        .try_into()
                        .map_err(|_| guard::ConfigError)?,
                ),
            };
            let result_key = b
                .result_key
                .map(|k| {
                    let bytes: [u8; 32] = URL_SAFE_NO_PAD
                        .decode(k.public_key)
                        .map_err(|_| guard::ConfigError)?
                        .try_into()
                        .map_err(|_| guard::ConfigError)?;
                    if k.not_after <= k.not_before {
                        return Err(guard::ConfigError);
                    }
                    Ok((
                        ed25519_dalek::VerifyingKey::from_bytes(&bytes)
                            .map_err(|_| guard::ConfigError)?,
                        signer::Validity {
                            not_before: k.not_before,
                            not_after: k.not_after,
                        },
                    ))
                })
                .transpose()?;
            Ok(AgentBinding {
                agent_id: peer.id,
                allowed_worlds: b.allowed_worlds,
                allowed_nodes: b.allowed_nodes,
                identity,
                result_key,
            })
        })
        .collect::<Result<Vec<_>, guard::ConfigError>>()?;
    Ok(bindings)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfiguredAgent {
    cn: String,
    identity: ConfiguredIdentity,
    allowed_worlds: Vec<String>,
    allowed_nodes: Vec<String>,
    result_key: Option<ConfiguredKey>,
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ConfiguredIdentity {
    San(String),
    Spki(String),
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfiguredKey {
    public_key: String,
    not_before: i64,
    not_after: i64,
}

async fn ingress_lock(tx: &mut Transaction<'_, Postgres>, shared: bool) -> Result<(), HttpError> {
    dispatch::ingress_lock(tx, shared).await?;
    Ok(())
}
// Telemetry has no dispatch header. Select its authority from the stored hello.
async fn telemetry_session(
    tx: &mut Transaction<'_, Postgres>,
    ctx: &Context,
    epoch: i64,
) -> Result<(), HttpError> {
    let mut negotiated = false;
    if let Some(registry) = ctx.registry.as_deref() {
        negotiated = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM admin_control_dispatch_sessions
                            WHERE agent_id=$1 AND enabled)",
        )
        .bind(&ctx.binding.agent_id)
        .fetch_one(&mut **tx)
        .await?;
        if negotiated {
            dispatch::session(tx, registry, &ctx.binding.agent_id, epoch, true).await?;
        }
    }
    session(tx, &ctx.binding, epoch, negotiated).await
}

async fn session(
    tx: &mut Transaction<'_, Postgres>,
    binding: &AgentBinding,
    epoch: i64,
    negotiated: bool,
) -> Result<(), HttpError> {
    let valid: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM admin_control_agents a
            WHERE a.agent_id=$1 AND a.owner_epoch=$2
              AND a.served_worlds <@ $3 AND a.served_nodes <@ $4
              AND ($5 OR NOT EXISTS (
                  SELECT 1 FROM admin_control_agents b
                  WHERE b.agent_id<>a.agent_id AND b.owner_epoch>=a.owner_epoch
                    AND (a.served_worlds && b.served_worlds OR a.served_nodes && b.served_nodes)
              ))
        )",
    )
    .bind(&binding.agent_id)
    .bind(epoch)
    .bind(&binding.allowed_worlds)
    .bind(&binding.allowed_nodes)
    .bind(negotiated)
    .fetch_one(&mut **tx)
    .await?;
    if !valid {
        return Err(store::Error::Unavailable.into());
    }
    Ok(())
}
