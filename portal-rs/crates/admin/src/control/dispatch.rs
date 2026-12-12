//! Negotiated delivery storage and authority. Provisioning and publishing must
//! acquire ownership and ingress before locking the logical request and delivery.
use super::{canonical, store};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::VerifyingKey;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, Postgres};
use std::collections::HashSet;
use time::OffsetDateTime;
use uuid::{Uuid, Variant};

pub(super) const CONTRACT: &str = "oteryn.admin-dispatch.v1";
pub(super) const HEADER: &str = "oteryn-admin-dispatch";
pub(super) const MAX_EPOCH: i64 = 9_007_199_254_740_991;
pub(super) const KEY_REGISTRY_ENV: &str = "PORTAL_ADMIN_CONTROL_KEY_REGISTRY_JSON";
pub(super) const EVIDENCE_PEERS_ENV: &str = "PORTAL_ADMIN_CONTROL_EVIDENCE_PEERS_JSON";
pub(super) const MAX_REQUEST: usize = 256 * 1024;

pub(crate) fn enabled() -> bool {
    // A legacy deployment can leave both settings unset. If either setting
    // is supplied, startup must validate the complete delivery configuration.
    std::env::var("PORTAL_ADMIN_DELIVERY_DISPOSITIONS_ENABLED").as_deref() == Ok("true")
        && (std::env::var_os(KEY_REGISTRY_ENV).is_some()
            || std::env::var_os(EVIDENCE_PEERS_ENV).is_some())
}

pub(super) fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn uuid_v7(id: Uuid) -> bool {
    id.get_version_num() == 7 && id.get_variant() == Variant::RFC4122
}

pub(super) fn canonical_uuid_v7(text: &str) -> bool {
    Uuid::parse_str(text).is_ok_and(|id| uuid_v7(id) && id.to_string() == text)
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Purpose {
    ControlEvidence,
    Result,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    environment: String,
    key_id: String,
    purpose: Purpose,
    #[serde(deserialize_with = "nullable")]
    agent_id: Option<String>,
    epochs: Vec<i64>,
    public_key: String,
    not_before: i64,
    not_after: i64,
    #[serde(deserialize_with = "nullable")]
    retired_at: Option<i64>,
    #[serde(deserialize_with = "nullable")]
    revoked_at: Option<i64>,
}

fn nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    Option::deserialize(d)
}

impl Entry {
    fn historical_at(&self, signed: i64, now: i64) -> bool {
        self.revoked_at.is_none()
            && (self.not_before..self.not_after).contains(&signed)
            && self.not_before <= now
            && self.retired_at.map_or(now < self.not_after, |retired| {
                signed < retired && now < retired.saturating_add(30 * 86400)
            })
    }
}

pub(crate) struct Registry(Vec<(Entry, VerifyingKey)>);

impl Registry {
    pub(super) fn from_env() -> Result<Option<Self>, oteryn_internal_api::guard::ConfigError> {
        enabled()
            .then(|| {
                let raw = std::env::var(KEY_REGISTRY_ENV)
                    .map_err(|_| oteryn_internal_api::guard::ConfigError)?;
                Self::parse(&raw)
            })
            .transpose()
    }

    pub(crate) fn parse(raw: &str) -> Result<Self, oteryn_internal_api::guard::ConfigError> {
        use oteryn_internal_api::guard::ConfigError;
        // Discard parser errors. They can contain supplied key material.
        let entries: Vec<Entry> = serde_json::from_str(raw).map_err(|_| ConfigError)?;
        let mut ids = HashSet::new();
        let mut public_keys = HashSet::new();
        let mut epochs = HashSet::new();
        let mut registry = Vec::new();
        if entries.is_empty() {
            return Err(ConfigError);
        }
        for entry in &entries {
            let bytes: [u8; 32] = URL_SAFE_NO_PAD
                .decode(&entry.public_key)
                .map_err(|_| ConfigError)?
                .try_into()
                .map_err(|_| ConfigError)?;
            let key = VerifyingKey::from_bytes(&bytes).map_err(|_| ConfigError)?;
            if key.is_weak()
                || URL_SAFE_NO_PAD.encode(bytes) != entry.public_key
                || !matches!(
                    entry.environment.as_str(),
                    "test" | "pre-production" | "staging"
                )
                || !valid_id(&entry.key_id)
                || entry.not_before >= entry.not_after
                || entry.retired_at.is_some_and(|t| t < entry.not_before)
                || entry.revoked_at.is_some_and(|t| t < entry.not_before)
                || !ids.insert((&entry.environment, &entry.key_id))
                || !public_keys.insert((&entry.environment, bytes))
            {
                return Err(ConfigError);
            }
            match (entry.purpose, entry.agent_id.as_deref()) {
                (Purpose::ControlEvidence, None) if entry.epochs.is_empty() => {}
                (Purpose::Result, Some(agent)) if valid_id(agent) && !entry.epochs.is_empty() => {
                    for &epoch in &entry.epochs {
                        if !(1..=MAX_EPOCH).contains(&epoch)
                            || !epochs.insert((&entry.environment, agent, epoch))
                        {
                            return Err(ConfigError);
                        }
                    }
                }
                _ => return Err(ConfigError),
            }
            registry.push(key);
        }
        Ok(Self(entries.into_iter().zip(registry).collect()))
    }

    pub(super) fn historical_result(
        &self,
        env: &str,
        agent: &str,
        epoch: i64,
        completed: i64,
        now: i64,
    ) -> Option<&VerifyingKey> {
        self.0.iter().find_map(|(entry, key)| {
            (entry.environment == env
                && entry.purpose == Purpose::Result
                && entry.agent_id.as_deref() == Some(agent)
                && entry.epochs.contains(&epoch)
                && entry.historical_at(completed, now))
            .then_some(key)
        })
    }

    pub(super) fn historical_control(
        &self,
        env: &str,
        id: &str,
        signed: i64,
        now: i64,
    ) -> Option<&VerifyingKey> {
        self.0.iter().find_map(|(entry, key)| {
            (entry.environment == env
                && entry.purpose == Purpose::ControlEvidence
                && entry.key_id == id
                && entry.historical_at(signed, now))
            .then_some(key)
        })
    }

    pub(super) fn current_result(
        &self,
        env: &str,
        agent: &str,
        epoch: i64,
        now: i64,
    ) -> Option<(&str, &VerifyingKey, super::signer::Validity)> {
        self.0.iter().find_map(|(entry, key)| {
            (entry.environment == env
                && entry.purpose == Purpose::Result
                && entry.agent_id.as_deref() == Some(agent)
                && entry.epochs.contains(&epoch)
                && (entry.not_before..entry.not_after).contains(&now)
                && entry.retired_at.is_none_or(|at| now < at)
                && entry.revoked_at.is_none())
            .then_some((
                entry.key_id.as_str(),
                key,
                super::signer::Validity {
                    not_before: entry.not_before,
                    not_after: entry
                        .retired_at
                        .map_or(entry.not_after, |at| at.min(entry.not_after)),
                },
            ))
        })
    }
}

#[derive(Debug, sqlx::FromRow)]
pub struct RouteOwner {
    pub environment: String,
    pub route: String,
    pub agent_id: String,
    pub owner_epoch: i64,
}

#[derive(Debug, sqlx::FromRow)]
pub struct Delivery {
    pub environment: String,
    pub dispatch_ref: i64,
    pub delivery_id: Uuid,
    pub logical_request_id: Uuid,
    pub admin_operation_id: Uuid,
    pub signed_request: Option<Vec<u8>>,
    pub recorded_at: time::OffsetDateTime,
    pub request_fingerprint: String,
    pub mode: String,
    pub route: String,
    pub agent_id: String,
    pub owner_epoch: i64,
    pub admission_generation: Option<i64>,
    pub history_ref: Option<String>,
    pub delivered_event_id: Option<Uuid>,
    pub outcome: Option<String>,
}

/// Nonlocking discovery. Revalidate in the caller's fenced transaction before use.
pub async fn delivery<'e>(
    executor: impl sqlx::Executor<'e, Database = Postgres>,
    environment: &str,
    dispatch_ref: i64,
) -> Result<Option<Delivery>, sqlx::Error> {
    sqlx::query_as(
        "SELECT * FROM admin_control_deliveries WHERE environment=$1 AND dispatch_ref=$2",
    )
    .bind(environment)
    .bind(dispatch_ref)
    .fetch_optional(executor)
    .await
}

pub async fn route_owner<'e>(
    executor: impl sqlx::Executor<'e, Database = Postgres>,
    environment: &str,
    route: &str,
) -> Result<Option<RouteOwner>, sqlx::Error> {
    sqlx::query_as("SELECT * FROM admin_control_route_owners WHERE environment=$1 AND route=$2")
        .bind(environment)
        .bind(route)
        .fetch_optional(executor)
        .await
}

#[derive(sqlx::FromRow)]
pub(super) struct Admission {
    pub(super) environment: String,
    pub(super) admission_generation: i64,
    draining: bool,
    activation_confirmed: bool,
    pub(super) now: OffsetDateTime,
}

impl Admission {
    pub(super) fn active(&self) -> bool {
        self.activation_confirmed && !self.draining
    }
}

pub(super) async fn admission(
    connection: &mut PgConnection,
) -> Result<Option<Admission>, sqlx::Error> {
    sqlx::query_as("SELECT *, clock_timestamp() AS now FROM admin_control_admission")
        .fetch_optional(connection)
        .await
}

pub(super) async fn revoke_negotiation(
    connection: &mut PgConnection,
    agent: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE admin_control_dispatch_sessions SET enabled=false WHERE agent_id=$1")
        .bind(agent)
        .execute(connection)
        .await?;
    Ok(())
}

/// Worlds on which a current negotiated session can take a Players search.
pub(crate) async fn player_search_worlds<'e>(
    executor: impl sqlx::Executor<'e, Database = Postgres>,
    agent: Option<(&str, i64)>,
) -> Result<Option<Vec<String>>, sqlx::Error> {
    if !enabled() {
        return Ok(None);
    }
    sqlx::query_scalar(
        r#"SELECT ARRAY(
            SELECT substring(o.route from 7)
            FROM admin_control_route_owners o
            JOIN admin_control_agents a ON a.agent_id=o.agent_id AND a.owner_epoch=o.owner_epoch
            JOIN admin_control_dispatch_sessions s ON s.environment=o.environment
              AND s.agent_id=o.agent_id AND s.session_epoch=o.owner_epoch
            WHERE o.environment=d.environment AND NOT d.draining
              AND s.enabled AND s.version=$1 AND s.admission_generation=d.admission_generation
              AND a.last_seen_at BETWEEN clock_timestamp()-interval '30 seconds' AND clock_timestamp()
              AND a.advertised_operations @> '[{"operation":"player.search","operation_version":1,"kind":"query"}]'::jsonb
              AND o.route LIKE 'world/%' AND substring(o.route from 7)=ANY(a.served_worlds)
              AND ($2::text IS NULL OR (o.agent_id=$2 AND o.owner_epoch=$3))
            ORDER BY o.route
        ) FROM admin_control_admission d WHERE d.activation_confirmed OR d.draining"#,
    )
    .bind(CONTRACT)
    .bind(agent.map(|(id, _)| id))
    .bind(agent.map(|(_, epoch)| epoch))
    .fetch_optional(executor)
    .await
}

pub(super) async fn check_bare_admission(
    connection: &mut PgConnection,
) -> Result<(), store::Error> {
    if admission(connection)
        .await?
        .is_some_and(|state| state.draining || state.activation_confirmed)
    {
        return Err(store::Error::DispatchForbidden);
    }
    Ok(())
}

pub(super) async fn negotiate(
    connection: &mut PgConnection,
    registry: &Registry,
    agent: &str,
    epoch: i64,
) -> Result<bool, store::Error> {
    if !valid_id(agent) {
        return Err(store::Error::InvalidInput);
    }
    let state = admission(connection)
        .await?
        .filter(Admission::active)
        .ok_or(store::Error::DispatchForbidden)?;
    let (key_id, key, _) = registry
        .current_result(&state.environment, agent, epoch, state.now.unix_timestamp())
        .ok_or(store::Error::DispatchForbidden)?;
    let changed = sqlx::query(
        "INSERT INTO admin_control_dispatch_sessions
         (environment,agent_id,session_epoch,version,enabled,result_key_id,result_public_key,admission_generation)
         SELECT $1,$2,$3,$4,true,$5,$6,$7
         WHERE EXISTS (
             SELECT 1 FROM admin_control_route_owners o JOIN admin_control_agents a ON a.agent_id=o.agent_id
             WHERE o.environment=$1 AND o.agent_id=$2 AND o.owner_epoch=$3
             AND (o.route='global' OR substring(o.route from 7)=ANY(a.served_worlds)))
         ON CONFLICT (environment,agent_id) DO UPDATE SET
           enabled=true, session_epoch=excluded.session_epoch,
           result_key_id=excluded.result_key_id, result_public_key=excluded.result_public_key,
           admission_generation=excluded.admission_generation
         WHERE admin_control_dispatch_sessions.session_epoch < excluded.session_epoch OR
           (admin_control_dispatch_sessions.session_epoch = excluded.session_epoch
            AND admin_control_dispatch_sessions.result_key_id = excluded.result_key_id
            AND admin_control_dispatch_sessions.result_public_key = excluded.result_public_key)",
    ).bind(&state.environment).bind(agent).bind(epoch).bind(CONTRACT).bind(key_id)
        .bind(key.as_bytes().as_slice()).bind(state.admission_generation).execute(connection).await?;
    if changed.rows_affected() != 1 {
        return Err(store::Error::DispatchForbidden);
    }
    Ok(true)
}

pub(super) struct Session {
    pub(super) admission: Admission,
    pub(super) key: VerifyingKey,
    pub(super) validity: super::signer::Validity,
}

pub(super) async fn session(
    connection: &mut PgConnection,
    registry: &Registry,
    agent: &str,
    epoch: i64,
    offered: bool,
) -> Result<Option<Session>, store::Error> {
    if !offered {
        check_bare_admission(connection).await?;
        return Ok(None);
    }
    let state = admission(connection)
        .await?
        .filter(Admission::active)
        .ok_or(store::Error::DispatchForbidden)?;
    let (key_id, key, validity) = registry
        .current_result(&state.environment, agent, epoch, state.now.unix_timestamp())
        .ok_or(store::Error::ResultSignerUntrusted)?;
    let valid: bool = sqlx::query_scalar(
        "SELECT EXISTS (
           SELECT 1 FROM admin_control_dispatch_sessions s
           JOIN admin_control_agents a ON a.agent_id=s.agent_id AND a.owner_epoch=s.session_epoch
           JOIN admin_control_route_owners o ON o.environment=s.environment
             AND o.agent_id=s.agent_id AND o.owner_epoch=s.session_epoch
           WHERE s.environment=$1 AND s.agent_id=$2 AND s.session_epoch=$3 AND s.version=$4
             AND s.enabled AND s.result_key_id=$5 AND s.result_public_key=$6 AND s.admission_generation=$7
             AND (o.route='global' OR substring(o.route from 7)=ANY(a.served_worlds)))",
    )
    .bind(&state.environment)
    .bind(agent)
    .bind(epoch)
    .bind(CONTRACT)
    .bind(key_id)
    .bind(key.as_bytes().as_slice())
    .bind(state.admission_generation)
    .fetch_one(connection)
    .await?;
    if !valid {
        return Err(store::Error::DispatchForbidden);
    }
    Ok(Some(Session {
        admission: state,
        key: *key,
        validity,
    }))
}

/// Resolve the presentation key from the original execution assignment.
pub(crate) async fn query_result_key(
    connection: &mut PgConnection,
    request_id: Uuid,
    agent: &store::Agent,
    now: i64,
    legacy: Option<(VerifyingKey, super::signer::Validity)>,
) -> Result<Option<(VerifyingKey, super::signer::Validity)>, store::Error> {
    if !enabled() {
        return Ok(legacy);
    }
    let assignment: Option<(String, String, i64)> = sqlx::query_as(
        "SELECT environment, agent_id, owner_epoch FROM admin_control_deliveries
         WHERE logical_request_id=$1 AND delivery_id=$1 AND mode='execute'
           AND admission_generation IS NOT NULL",
    )
    .bind(request_id)
    .fetch_optional(connection)
    .await?;
    let Some((environment, assigned_agent, assigned_epoch)) = assignment else {
        return Ok(legacy);
    };
    if assigned_agent != agent.agent_id || assigned_epoch != agent.owner_epoch {
        return Ok(None);
    }
    // Negotiated receipts require registry authority for their assigned epoch.
    Ok(Registry::from_env()
        .map_err(|_| store::Error::ResultSignerUntrusted)?
        .and_then(|registry| {
            registry
                .current_result(&environment, &assigned_agent, assigned_epoch, now)
                .map(|(_, key, validity)| (*key, validity))
        }))
}

pub(crate) async fn ingress_lock(
    connection: &mut PgConnection,
    shared: bool,
) -> Result<(), sqlx::Error> {
    let query = if shared {
        "SELECT pg_advisory_xact_lock_shared(hashtextextended('admin-control-http',0))"
    } else {
        "SELECT pg_advisory_xact_lock(hashtextextended('admin-control-http',0))"
    };
    sqlx::query(query).execute(connection).await?;
    Ok(())
}

pub(super) async fn lock_request(
    connection: &mut PgConnection,
    id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 17))")
        .bind(id.to_string())
        .execute(connection)
        .await?;
    Ok(())
}

pub(super) async fn try_lock_request(
    connection: &mut PgConnection,
    id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 17))")
        .bind(id.to_string())
        .fetch_one(connection)
        .await
}

/// Both the logical and transport identity writers hold this fence before checking
/// the other table. An advisory fence also covers identities that have no row yet.
pub async fn lock_identities(connection: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('admin-control-delivery-identities',0))",
    )
    .execute(connection)
    .await?;
    Ok(())
}

pub(super) async fn check_logical_identity(
    connection: &mut PgConnection,
    request_id: Uuid,
    operation_id: Uuid,
) -> Result<(), store::Error> {
    lock_identities(connection).await?;
    let conflict: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM admin_control_deliveries
           WHERE delivery_id IN ($1,$2) AND (logical_request_id, admin_operation_id) <> ($1,$2))
         OR EXISTS (SELECT 1 FROM admin_control_requests
           WHERE (request_id=$2 OR admin_operation_id=$1)
             AND (request_id,admin_operation_id) <> ($1,$2))",
    )
    .bind(request_id)
    .bind(operation_id)
    .fetch_one(connection)
    .await?;
    if conflict {
        return Err(store::Error::Conflict);
    }
    Ok(())
}

pub(crate) async fn bind_node_world(
    connection: &mut PgConnection,
    node: Option<&str>,
    world: &mut Option<String>,
) -> Result<(), store::Error> {
    let Some(node) = node.filter(|_| enabled()) else {
        return Ok(());
    };
    let registered: Option<Uuid> =
        sqlx::query_scalar("SELECT world_id FROM admin_control_node_worlds WHERE node_id=$1")
            .bind(node)
            .fetch_optional(connection)
            .await?;
    let registered = registered
        .ok_or(store::Error::DispatchForbidden)?
        .to_string();
    if world.as_ref().is_some_and(|world| world != &registered) {
        return Err(store::Error::InvalidInput);
    }
    *world = Some(registered);
    Ok(())
}

/// Lock only after the caller has locked the original work record.
pub async fn lock_delivery(
    connection: &mut PgConnection,
    environment: &str,
    dispatch_ref: i64,
) -> Result<Option<Delivery>, sqlx::Error> {
    sqlx::query_as("SELECT * FROM admin_control_deliveries WHERE environment=$1 AND dispatch_ref=$2 FOR UPDATE")
        .bind(environment).bind(dispatch_ref).fetch_optional(connection).await
}

/// Resolve the original execution delivery after taking the original work lock.
pub(super) async fn lock_execution_delivery(
    connection: &mut PgConnection,
    request_id: Uuid,
    bridge_enabled: bool,
) -> Result<Option<Delivery>, sqlx::Error> {
    sqlx::query_as(
        "SELECT d.* FROM admin_control_deliveries d
         WHERE d.logical_request_id=$1 AND d.delivery_id=$1
           AND ($2 OR NOT EXISTS (SELECT 1 FROM admin_control_legacy_mappings m
                        WHERE m.environment=d.environment AND m.dispatch_ref=d.dispatch_ref))
         FOR UPDATE OF d",
    )
    .bind(request_id)
    .bind(bridge_enabled)
    .fetch_optional(connection)
    .await
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Publication {
    contract: String,
    purpose: String,
    dispatch_ref: String,
    pub(super) request_fingerprint: String,
    pub(super) route: String,
    body_sha256: String,
    pub(super) publisher_agent_id: String,
    pub(super) publishing_epoch: i64,
    signature: String,
}

impl Publication {
    pub(super) fn parse(header: &[u8], purpose: &str) -> Option<(i64, Self)> {
        let bytes = URL_SAFE_NO_PAD.decode(header).ok()?;
        let proof: Self = serde_json::from_slice(&bytes).ok()?;
        let reference: i64 = proof.dispatch_ref.parse().ok()?;
        if proof.contract != "oteryn.admin-publication.v1"
            || proof.purpose != purpose
            || reference <= 0
            || reference.to_string() != proof.dispatch_ref
            || !(1..=MAX_EPOCH).contains(&proof.publishing_epoch)
            || !valid_id(&proof.publisher_agent_id)
            || !(proof.route == "global"
                || proof
                    .route
                    .strip_prefix("world/")
                    .is_some_and(canonical_uuid_v7))
            || !is_encoding::<32>(&proof.body_sha256)
            || !is_encoding::<32>(&proof.request_fingerprint)
            || !is_encoding::<64>(&proof.signature)
            || canonical::encode_wire(&proof).ok()? != bytes
        {
            return None;
        }
        Some((reference, proof))
    }

    pub(super) fn verify(&self, key: &VerifyingKey, body: &Value) -> bool {
        let Ok(body) = canonical::encode_wire(body) else {
            return false;
        };
        let Ok(signed) = super::signer::adm_x1_signing_bytes(self) else {
            return false;
        };
        let Ok(signature) = URL_SAFE_NO_PAD.decode(&self.signature) else {
            return false;
        };
        fingerprint(&body) == self.body_sha256
            && ed25519_dalek::Signature::from_slice(&signature)
                .is_ok_and(|signature| key.verify_strict(&signed, &signature).is_ok())
    }
}

fn is_encoding<const N: usize>(s: &str) -> bool {
    URL_SAFE_NO_PAD
        .decode(s)
        .is_ok_and(|bytes| bytes.len() == N)
}

pub(super) fn signed_request(unsigned: &[u8], signature: &[u8]) -> Result<Value, store::Error> {
    let mut request: canonical::Json =
        serde_json::from_slice(unsigned).map_err(|_| store::Error::InvalidInput)?;
    let fields = request
        .0
        .as_object_mut()
        .ok_or(store::Error::InvalidInput)?;
    if fields
        .insert("signature".into(), json!(URL_SAFE_NO_PAD.encode(signature)))
        .is_some()
    {
        return Err(store::Error::InvalidInput);
    }
    Ok(request.0)
}

pub(super) fn exact_bytes(request: &Value) -> Result<Vec<u8>, store::Error> {
    let exact = canonical::encode_wire(request).map_err(|_| store::Error::InvalidInput)?;
    if exact.len() > MAX_REQUEST {
        return Err(store::Error::InvalidInput);
    }
    Ok(exact)
}

pub(super) fn fingerprint(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(bytes))
}

pub(super) fn eligible_envelope(request: &store::Request, value: &Value) -> bool {
    let Ok(envelope) = serde_json::from_value::<super::signer::RequestEnvelope>(value.clone())
    else {
        return false;
    };
    uuid_v7(request.request_id)
        && uuid_v7(request.admin_operation_id)
        && envelope.contract == "oteryn.admin-control.v1"
        && envelope.request_id == request.request_id
        && envelope.admin_operation_id == request.admin_operation_id
        && envelope.operation == request.operation
        && i32::try_from(envelope.operation_version) == Ok(request.operation_version)
        && value["kind"] == request.kind.as_str()
        && super::signer::params_digest(&envelope.params)
            .is_ok_and(|digest| digest.as_slice() == request.params_digest)
        && envelope.dry_run == request.dry_run
        && serde_json::to_value(&request.target.0).is_ok_and(|target| value["target"] == target)
}

pub(super) struct PendingDispatch {
    reference: i64,
    route: String,
    exact: Vec<u8>,
    fingerprint: String,
    pub(super) item: Vec<u8>,
}

impl PendingDispatch {
    pub(super) async fn prepare(
        connection: &mut PgConnection,
        state: &Admission,
        request: &store::Request,
        agent: &str,
        epoch: i64,
    ) -> Result<Self, store::Error> {
        let value = signed_request(&request.canonical_envelope, &request.signature)?;
        if !eligible_envelope(request, &value) {
            return Err(store::Error::InvalidInput);
        }
        let exact = exact_bytes(&value)?;
        let fingerprint = fingerprint(&exact);
        let route = request
            .target
            .world_id
            .as_ref()
            .map_or_else(|| "global".into(), |id| format!("world/{id}"));
        let reference: i64 = sqlx::query_scalar(
            "SELECT nextval(pg_get_serial_sequence('admin_control_deliveries','dispatch_ref'))",
        )
        .fetch_one(connection)
        .await?;
        let item = json!({
            "assignment": {
                "contract": CONTRACT, "dispatch_ref": reference.to_string(),
                "request_fingerprint": fingerprint, "route": route, "agent_id": agent,
                "owner_epoch": epoch, "admission_generation": state.admission_generation,
                "mode": "execute", "history_ref": null
            },
            "request": value, "history": null
        });
        Ok(Self {
            reference,
            route,
            exact,
            fingerprint,
            item: canonical::encode_wire(&item).map_err(|_| store::Error::InvalidInput)?,
        })
    }

    pub(super) async fn insert(
        self,
        connection: &mut PgConnection,
        state: &Admission,
        request: &store::Request,
        agent: &str,
        epoch: i64,
        delivered_event_id: Uuid,
    ) -> Result<Vec<u8>, store::Error> {
        let rows = sqlx::query(
            "INSERT INTO admin_control_deliveries
              (environment,dispatch_ref,delivery_id,logical_request_id,admin_operation_id,
               signed_request,request_fingerprint,mode,route,agent_id,owner_epoch,admission_generation,delivered_event_id)
             SELECT $1,$2,$3,$3,$4,$5,$6,'execute',$7,$8,$9,$10,$11
             WHERE NOT EXISTS (
                SELECT 1 FROM admin_control_requests WHERE request_id<>$3 AND admin_operation_id=$3)",
        ).bind(&state.environment).bind(self.reference).bind(request.request_id)
            .bind(request.admin_operation_id).bind(self.exact).bind(self.fingerprint)
            .bind(self.route).bind(agent).bind(epoch).bind(state.admission_generation).bind(delivered_event_id)
            .execute(connection).await?.rows_affected();
        if rows != 1 {
            return Err(store::Error::Conflict);
        }
        Ok(self.item)
    }
}

pub(super) async fn negotiated_delivery_exists(
    connection: &mut PgConnection,
    request_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM admin_control_deliveries
        WHERE logical_request_id=$1 AND delivery_id=$1 AND admission_generation IS NOT NULL)",
    )
    .bind(request_id)
    .fetch_one(connection)
    .await
}
