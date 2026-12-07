//! Fenced Game-initiated recovery and replay evidence.
use super::{canonical, dispatch, signer, store};
use axum::{
    Router,
    body::{Bytes, to_bytes},
    extract::{Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signature, VerifyingKey};
use oteryn_internal_api::guard::{Binding, ConfigError, Identity, IdentityMap, VerifiedClient};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use std::sync::Arc;
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

mod authorization;
pub(crate) use authorization::routes;
pub use authorization::{EvidenceTarget, Refusal, check_consumed, consume, lookup};
pub(super) mod issuance;
use super::bridge;
use bridge::ReplayDisclosure;

const PATH: &str = "/internal/v1/admin-control/delivery-evidence";
const MAX_BODY: usize = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid delivery evidence")]
    Invalid,
    #[error("unqualified delivery operation")]
    UnknownOperation,
    #[error("delivery controls disabled")]
    Disabled,
    #[error("delivery publisher superseded")]
    Superseded,
    #[error("delivery evidence exceeds the size limit")]
    Limit,
    #[error("delivery authority denied")]
    Forbidden,
    #[error("delivery not found")]
    Missing,
    #[error("evidence signer is untrusted")]
    Untrusted,
    #[error("evidence signature is invalid")]
    BadSignature,
    #[error("immutable delivery evidence conflicts")]
    Conflict,
    #[error("delivery authority unavailable")]
    Storage(#[from] sqlx::Error),
    #[error("delivery fence unavailable")]
    Fence(#[from] store::Error),
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let (status, code) = match self {
            Self::Invalid => (400, "ADM_INVALID_PARAMS"),
            Self::UnknownOperation => (400, "ADM_UNKNOWN_OPERATION"),
            Self::Disabled => (404, "ADM_CONTROL_MISSING"),
            Self::Superseded => (409, "ADM_AGENT_SUPERSEDED"),
            Self::Limit => (413, "ADM_LIMIT_EXCEEDED"),
            Self::Forbidden => (403, "ADM_FORBIDDEN"),
            Self::Missing => (404, "ADM_TARGET_NOT_FOUND"),
            Self::Untrusted => (403, "ADM_SIGNER_UNTRUSTED"),
            Self::BadSignature => (403, "ADM_BAD_SIGNATURE"),
            Self::Conflict => (422, "ADM_IDEMPOTENCY_CONFLICT"),
            Self::Storage(_) | Self::Fence(_) => (503, "ADM_TARGET_UNAVAILABLE"),
        };
        (
            StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            axum::Json(json!({"error":{"code":code,"retryable":status == 503}})),
        )
            .into_response()
    }
}

pub(super) fn reference(text: &str) -> Result<i64, Error> {
    let id = text.parse::<i64>().map_err(|_| Error::Invalid)?;
    if id <= 0 || text != id.to_string() {
        return Err(Error::Invalid);
    }
    Ok(id)
}

pub(super) fn timestamp(text: &str) -> Result<OffsetDateTime, Error> {
    let time = OffsetDateTime::parse(text, &Rfc3339).map_err(|_| Error::Invalid)?;
    if text.len() == 20
        && time
            .format(&Rfc3339)
            .is_ok_and(|formatted| formatted == text)
    {
        Ok(time)
    } else {
        Err(Error::Invalid)
    }
}

pub(super) fn fresh(now: OffsetDateTime, attested: OffsetDateTime) -> bool {
    (now - Duration::seconds(300)..=now + Duration::seconds(30)).contains(&attested)
}

pub(super) fn decoded<const N: usize>(text: &str) -> Result<[u8; N], Error> {
    let bytes = URL_SAFE_NO_PAD.decode(text).map_err(|_| Error::Invalid)?;
    bytes.try_into().map_err(|_| Error::Invalid)
}

pub(super) fn valid_route(route: &str) -> bool {
    route == "global"
        || route
            .strip_prefix("world/")
            .is_some_and(dispatch::canonical_uuid_v7)
}

#[derive(Deserialize)]
struct Key {
    environment: String,
    key_id: String,
    purpose: String,
    public_key: String,
    not_before: i64,
    not_after: i64,
    retired_at: Option<i64>,
    revoked_at: Option<i64>,
}

pub(crate) struct Keys(Vec<Key>, pub(super) dispatch::Registry);

impl Keys {
    pub(crate) fn parse(raw: &str) -> Result<Self, ConfigError> {
        // Apply G0-A's complete registry validation before reading the evidence purpose.
        let registry = dispatch::Registry::parse(raw)?;
        serde_json::from_str(raw)
            .map(|keys| Self(keys, registry))
            .map_err(|_| ConfigError)
    }

    fn trusted(
        &self,
        environment: &str,
        signer_id: &str,
        attested: OffsetDateTime,
        now: OffsetDateTime,
    ) -> Result<&Key, Error> {
        self.0
            .iter()
            .find(|key| {
                key.environment == environment
                    && key.key_id == signer_id
                    && key.purpose == "control_evidence"
                    && key.revoked_at.is_none()
                    && (key.not_before..key.not_after).contains(&attested.unix_timestamp())
                    && key.not_before <= now.unix_timestamp()
                    && key
                        .retired_at
                        .map_or(now.unix_timestamp() < key.not_after, |retired| {
                            attested.unix_timestamp() < retired
                                && now.unix_timestamp() < retired.saturating_add(30 * 86400)
                        })
            })
            .ok_or(Error::Untrusted)
    }

    pub(super) fn result_keys(&self) -> &dispatch::Registry {
        &self.1
    }

    pub(super) fn verify<T: Serialize>(
        &self,
        statement: &T,
        environment: &str,
        signer_id: &str,
        signature: &str,
        attested: OffsetDateTime,
        now: OffsetDateTime,
    ) -> Result<(), Error> {
        let signature = Signature::from_bytes(&decoded(signature)?);
        let key = self.trusted(environment, signer_id, attested, now)?;
        let key =
            VerifyingKey::from_bytes(&decoded(&key.public_key)?).map_err(|_| Error::Untrusted)?;
        let bytes = signer::adm_x1_signing_bytes(statement).map_err(|_| Error::Invalid)?;
        key.verify_strict(&bytes, &signature)
            .map_err(|_| Error::BadSignature)
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RecoveryStatement {
    contract: String,
    dispatch_ref: String,
    request_fingerprint: String,
    route: String,
    disposition_id: String,
    body_sha256: String,
    attested_at: String,
    signer_key_id: String,
    signature: String,
}

impl RecoveryStatement {
    fn validate(&self) -> Result<(i64, Uuid, OffsetDateTime), Error> {
        if self.contract != "oteryn.admin-disposition-recovery.v1"
            || !valid_route(&self.route)
            || !dispatch::canonical_uuid_v7(&self.disposition_id)
            || !dispatch::valid_id(&self.signer_key_id)
        {
            return Err(Error::Invalid);
        }
        decoded::<32>(&self.request_fingerprint)?;
        decoded::<32>(&self.body_sha256)?;
        decoded::<64>(&self.signature)?;
        Ok((
            reference(&self.dispatch_ref)?,
            self.disposition_id.parse().map_err(|_| Error::Invalid)?,
            timestamp(&self.attested_at)?,
        ))
    }
}

impl From<Refusal> for Error {
    fn from(error: Refusal) -> Self {
        match error {
            Refusal::Storage(error) => Self::Storage(error),
            Refusal::Ownership(error) => Self::Fence(error),
            Refusal::Authority(_) => Self::Fence(store::Error::Unavailable),
            Refusal::Disabled => Self::Disabled,
            Refusal::Invalid => Self::Invalid,
            Refusal::Forbidden | Refusal::Conflict => Self::Forbidden,
        }
    }
}

fn evidence_target(delivery: &dispatch::Delivery) -> EvidenceTarget<'_> {
    EvidenceTarget {
        environment: &delivery.environment,
        dispatch_ref: delivery.dispatch_ref,
        request_fingerprint: &delivery.request_fingerprint,
    }
}

/// Exact authenticated publisher binding supplied by the disposition acceptor.
#[derive(Debug)]
pub struct FramePublisher<'a> {
    pub disposition_id: Uuid,
    pub body_sha256: &'a str,
    pub agent_id: &'a str,
    pub epoch: i64,
}

#[derive(sqlx::FromRow)]
struct Grant {
    disposition_id: Uuid,
    body_sha256: String,
    statement_hash: String,
    signer_key_id: String,
    attested_at: OffsetDateTime,
    agent_id: String,
    publishing_epoch: i64,
    issued_at: OffsetDateTime,
    expires_at: OffsetDateTime,
    authorization_id: Option<Uuid>,
    revoked_at: Option<OffsetDateTime>,
}

async fn grant(
    tx: &mut Transaction<'_, Postgres>,
    delivery: &dispatch::Delivery,
) -> Result<Option<Grant>, Error> {
    Ok(sqlx::query_as(
        "SELECT * FROM admin_control_publisher_grants WHERE environment=$1 AND dispatch_ref=$2",
    )
    .bind(&delivery.environment)
    .bind(delivery.dispatch_ref)
    .fetch_optional(&mut **tx)
    .await?)
}

pub(super) async fn owns_route(
    tx: &mut Transaction<'_, Postgres>,
    delivery: &dispatch::Delivery,
    agent: &str,
    epoch: i64,
) -> Result<bool, Error> {
    Ok(epoch > delivery.owner_epoch
        && dispatch::route_owner(&mut **tx, &delivery.environment, &delivery.route)
            .await?
            .is_some_and(|owner| owner.agent_id == agent && owner.owner_epoch == epoch))
}

/// Call after taking ownership, ingress, original request and dispatch locks.
/// An existing acknowledgement also requires a current publisher grant.
pub(super) async fn current_publisher_grant(
    pool: &PgPool,
    tx: &mut Transaction<'_, Postgres>,
    delivery: &dispatch::Delivery,
    publisher: &FramePublisher<'_>,
    registry: &dispatch::Registry,
) -> Result<bool, Error> {
    if !owns_route(tx, delivery, publisher.agent_id, publisher.epoch).await? {
        return Ok(false);
    }
    let now = db_now(tx).await?;
    if super::retention::live_mapping_payload(delivery, now).is_none() {
        return Ok(false);
    }
    if delivery.mode == "replay_only"
        && super::replay::live_bundle_with_expiry(pool, tx, registry, delivery, Some(now))
            .await?
            .is_none()
    {
        return Ok(false);
    }
    let Some(row) = grant(tx, delivery).await? else {
        return Ok(false);
    };
    if row.disposition_id != publisher.disposition_id
        || row.body_sha256 != publisher.body_sha256
        || row.agent_id != publisher.agent_id
        || row.publishing_epoch != publisher.epoch
        || row.revoked_at.is_some()
        || !(row.issued_at..row.expires_at).contains(&now)
    {
        return Ok(false);
    }
    registry
        .historical_control(
            &delivery.environment,
            &row.signer_key_id,
            row.attested_at.unix_timestamp(),
            now.unix_timestamp(),
        )
        .ok_or(Error::Untrusted)?;
    if let Some(id) = row.authorization_id {
        return match authorization::check_candidate(tx, pool, &evidence_target(delivery), id).await
        {
            Ok(_) => Ok(true),
            Err(Refusal::Forbidden) => Ok(false),
            Err(err) => Err(err.into()),
        };
    }
    Ok(delivery.admission_generation.is_some())
}

pub(super) async fn db_now(tx: &mut Transaction<'_, Postgres>) -> Result<OffsetDateTime, Error> {
    Ok(sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut **tx)
        .await?)
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Exchange {
    BridgeBareDelivery {
        delivered_event_id: String,
        evidence: bridge::Evidence,
        receipt_base64url: String,
    },
    ContinueIngress {
        ingress: bridge::Continuation,
    },
    LookupBareIssuance {
        original_request_id: String,
    },
    AttestReceipt {
        evidence: super::replay::Evidence,
        receipt_base64url: String,
    },
    ConfirmInstall {
        install: InstallStatement,
    },
    RecoverDisposition {
        recovery: RecoveryStatement,
        publisher_agent_id: String,
        publishing_epoch: i64,
    },
}

#[derive(Clone)]
pub(super) struct Control {
    pub(super) pool: PgPool,
    pub(super) identities: Arc<IdentityMap>,
    pub(super) keys: Arc<Keys>,
    pub(super) disclosure: Option<Arc<dyn ReplayDisclosure>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Peer {
    environment: String,
    san: String,
}

pub(super) fn router(
    pool: PgPool,
    agents: &[super::control_http::AgentBinding],
) -> Result<Router, ConfigError> {
    if !dispatch::enabled() {
        return Ok(disabled_router());
    }
    let keys = std::env::var("PORTAL_ADMIN_CONTROL_KEY_REGISTRY_JSON").map_err(|_| ConfigError)?;
    let peers =
        std::env::var("PORTAL_ADMIN_CONTROL_EVIDENCE_PEERS_JSON").map_err(|_| ConfigError)?;
    let peers: Vec<Peer> = serde_json::from_str(&peers).map_err(|_| ConfigError)?;
    let mut bindings = Vec::with_capacity(peers.len());
    for peer in peers {
        if !matches!(
            peer.environment.as_str(),
            "test" | "pre-production" | "staging"
        ) {
            return Err(ConfigError);
        }
        let identity = Identity::dns_san(&peer.san)?;
        if agents.iter().any(|agent| agent.identity == identity) {
            return Err(ConfigError);
        }
        bindings.push(Binding {
            identity,
            group: peer.environment,
        });
    }
    if bindings.is_empty() {
        return Err(ConfigError);
    }
    Ok(evidence_router(Control {
        pool,
        identities: Arc::new(IdentityMap::new(bindings)?),
        keys: Arc::new(Keys::parse(&keys)?),
        disclosure: None,
    }))
}

pub(super) fn disabled_router() -> Router {
    Router::new().route(PATH, post(|| async { Error::Disabled }))
}

pub(super) fn evidence_router(control: Control) -> Router {
    Router::new()
        .route(PATH, post(exchange))
        .with_state(control)
}

async fn exchange(State(control): State<Control>, request: Request) -> Result<Response, Error> {
    if request
        .extensions()
        .get::<super::control_http::VerifiedAgent>()
        .is_some()
    {
        return Err(Error::Forbidden);
    }
    let environment = request
        .extensions()
        .get::<VerifiedClient>()
        .and_then(|peer| {
            ["test", "pre-production", "staging"]
                .into_iter()
                .find(|env| control.identities.peer_in_group(peer, env))
        })
        .ok_or(Error::Forbidden)?;
    let bytes = to_bytes(request.into_body(), MAX_BODY)
        .await
        .map_err(|_| Error::Limit)?;
    Ok(axum::Json(dispatch_exchange(&control, environment, bytes).await?).into_response())
}

async fn dispatch_exchange(control: &Control, env: &str, bytes: Bytes) -> Result<Value, Error> {
    if !canonical::valid_object(&bytes, 32) {
        return Err(Error::Invalid);
    }
    let exchange: Exchange = serde_json::from_slice(&bytes).map_err(|_| Error::Invalid)?;
    match exchange {
        Exchange::BridgeBareDelivery {
            delivered_event_id,
            evidence,
            receipt_base64url,
        } => {
            return bridge::reconcile(
                control,
                env,
                &delivered_event_id,
                &evidence,
                &receipt_base64url,
            )
            .await;
        }
        Exchange::ContinueIngress { ingress } => {
            bridge::continue_ingress(control, env, &ingress).await?
        }
        Exchange::LookupBareIssuance {
            original_request_id,
        } => {
            if !dispatch::canonical_uuid_v7(&original_request_id) {
                return Err(Error::Invalid);
            }
            let id = original_request_id.parse().map_err(|_| Error::Invalid)?;
            let mut tx = control.pool.begin().await?;
            crate::rbac::mutation_budget(&mut tx).await?;
            shared_fences(&mut tx).await?;
            let row = issuance::lookup_bare(&mut tx, env, id, false).await?;
            tx.commit().await?;
            return Ok(json!({
                "request": row.request,
                "delivered_event_id": row.delivered_event,
                "original_agent_id": row.original_agent,
                "original_owner_epoch": row.original_epoch,
            }));
        }
        Exchange::AttestReceipt {
            evidence,
            receipt_base64url,
        } => {
            super::replay::attest(
                &control.pool,
                &control.keys,
                env,
                &evidence,
                &receipt_base64url,
            )
            .await?;
        }
        Exchange::ConfirmInstall { install } => confirm_install(control, env, &install).await?,
        Exchange::RecoverDisposition {
            recovery,
            publisher_agent_id,
            publishing_epoch,
        } => {
            recover(
                control,
                env,
                &recovery,
                &publisher_agent_id,
                publishing_epoch,
            )
            .await?;
        }
    }
    Ok(json!({"status":"recorded"}))
}

async fn recover(
    control: &Control,
    env: &str,
    statement: &RecoveryStatement,
    publisher: &str,
    epoch: i64,
) -> Result<(), Error> {
    let (reference, disposition_id, attested) = statement.validate()?;
    if !dispatch::valid_id(publisher) || !(1..=dispatch::MAX_EPOCH).contains(&epoch) {
        return Err(Error::Invalid);
    }
    let candidate = dispatch::delivery(&control.pool, env, reference)
        .await?
        .ok_or(Error::Missing)?;
    let authorization_candidate = if candidate.admission_generation.is_none() {
        Some(
            authorization::lookup_candidate(
                &control.pool,
                &EvidenceTarget {
                    environment: env,
                    dispatch_ref: reference,
                    request_fingerprint: &statement.request_fingerprint,
                },
            )
            .await,
        )
    } else {
        None
    };
    let mut tx = control.pool.begin().await?;
    crate::rbac::mutation_budget(&mut tx).await?;
    let delivery = lock_dispatch(&mut tx, env, reference).await?;
    let owner = dispatch::route_owner(&mut *tx, env, &delivery.route).await?;
    let current_successor = owner.as_ref().is_some_and(|owner| {
        epoch > delivery.owner_epoch && owner.agent_id == publisher && owner.owner_epoch == epoch
    });
    if !current_successor {
        let superseded =
            owner.is_some_and(|owner| owner.owner_epoch > epoch || owner.agent_id != publisher);
        if !superseded {
            return Err(Error::Missing);
        }
        let assigned = delivery.agent_id == publisher && delivery.owner_epoch == epoch;
        let recovery_principal: bool = sqlx::query_scalar(
            "SELECT EXISTS (
               SELECT 1 FROM admin_control_publisher_grants
               WHERE environment=$1 AND dispatch_ref=$2 AND agent_id=$3 AND publishing_epoch=$4
               UNION ALL
               SELECT 1 FROM admin_control_ingress_continuations
               WHERE environment=$1 AND dispatch_ref=$2 AND publisher=$3 AND owner_epoch=$4
             )",
        )
        .bind(env)
        .bind(reference)
        .bind(publisher)
        .bind(epoch)
        .fetch_one(&mut *tx)
        .await?;
        if !assigned && !recovery_principal {
            return Err(Error::Missing);
        }
    }
    let now = db_now(&mut tx).await?;
    let signed_request =
        super::retention::live_mapping_payload(&delivery, now).ok_or(Error::Conflict)?;
    if delivery.route != statement.route
        || delivery.request_fingerprint != statement.request_fingerprint
        || dispatch::fingerprint(signed_request) != delivery.request_fingerprint
    {
        return Err(Error::Conflict);
    }
    let signed: canonical::Json =
        serde_json::from_slice(signed_request).map_err(|_| Error::Conflict)?;
    if dispatch::exact_bytes(&signed.0)? != signed_request
        || signed.0["request_id"] != delivery.delivery_id.to_string()
        || signed.0["admin_operation_id"] != delivery.admin_operation_id.to_string()
    {
        return Err(Error::Conflict);
    }
    control.keys.verify(
        statement,
        env,
        &statement.signer_key_id,
        &statement.signature,
        attested,
        now,
    )?;
    if !current_successor {
        return Err(Error::Superseded);
    }
    let statement_hash =
        dispatch::fingerprint(&canonical::encode_wire(statement).map_err(|_| Error::Invalid)?);
    if !super::retention::grant_binding_matches(
        &mut tx,
        &delivery,
        disposition_id,
        &statement.body_sha256,
    )
    .await?
    {
        return Err(Error::Conflict);
    }
    let accepted: Option<(Uuid, Vec<u8>, OffsetDateTime)> = sqlx::query_as(
        "SELECT disposition_id,frame,accepted_at FROM admin_control_dispositions
         WHERE environment=$1 AND dispatch_ref=$2",
    )
    .bind(env)
    .bind(reference)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((accepted_id, frame, accepted_at)) = accepted
        && (accepted_id != disposition_id
            || super::retention::compacted(&frame)
            || dispatch::fingerprint(&frame) != statement.body_sha256
            || !super::retention::payload_is_live(accepted_at, now))
    {
        return Err(Error::Conflict);
    }
    let mut expires_at = now + Duration::seconds(300);
    if delivery.mode == "replay_only" {
        let Some((_, disclosure_expiry)) = super::replay::live_bundle_with_expiry(
            &control.pool,
            &mut tx,
            &control.keys.1,
            &delivery,
            Some(now),
        )
        .await?
        else {
            tx.commit().await?;
            return Err(Error::Forbidden);
        };
        expires_at = expires_at.min(disclosure_expiry);
    }
    let previous = grant(&mut tx, &delivery).await?;
    if let Some(row) = &previous {
        if row.disposition_id != disposition_id || row.body_sha256 != statement.body_sha256 {
            return Err(Error::Conflict);
        }
        if row.agent_id == publisher && row.publishing_epoch == epoch {
            if row.statement_hash == statement_hash && row.authorization_id.is_none() {
                return if row.revoked_at.is_none() && now < row.expires_at {
                    Ok(())
                } else {
                    Err(Error::Forbidden)
                };
            }
            if row.revoked_at.is_none() && now < row.expires_at {
                return Err(Error::Forbidden);
            }
        }
    }
    if !fresh(now, attested) {
        return Err(Error::Invalid);
    }
    let authorization_id = if delivery.admission_generation.is_none() {
        bridge::recovery_mapping(&mut tx, &delivery, &control.keys, now).await?;
        let id = authorization_candidate.ok_or(Error::Forbidden)??;
        let expires = authorization::consume_candidate(
            &mut tx,
            &control.pool,
            &evidence_target(&delivery),
            id,
        )
        .await?;
        expires_at = expires_at.min(expires);
        Some(id)
    } else {
        None
    };
    if expires_at <= now {
        return Err(Error::Forbidden);
    }
    sqlx::query(
        "INSERT INTO admin_control_publisher_grants
         (environment,dispatch_ref,disposition_id,body_sha256,statement_hash,agent_id,publishing_epoch,
          issued_at,expires_at,authorization_id,signer_key_id,attested_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)
         ON CONFLICT (environment,dispatch_ref) DO UPDATE SET statement_hash=excluded.statement_hash,
         agent_id=excluded.agent_id,publishing_epoch=excluded.publishing_epoch,
         issued_at=excluded.issued_at,expires_at=excluded.expires_at,authorization_id=excluded.authorization_id,
         signer_key_id=excluded.signer_key_id,attested_at=excluded.attested_at,revoked_at=NULL",
    ).bind(env).bind(reference).bind(disposition_id).bind(&statement.body_sha256)
      .bind(statement_hash).bind(publisher).bind(epoch).bind(now).bind(expires_at)
      .bind(authorization_id).bind(&statement.signer_key_id).bind(attested).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct InstallStatement {
    contract: String,
    environment: String,
    authority_revision: i64,
    admission_generation: i64,
    attested_at: String,
    signer_key_id: String,
    signature: String,
}

async fn confirm_install(
    control: &Control,
    environment: &str,
    install: &InstallStatement,
) -> Result<(), Error> {
    if install.contract != "oteryn.admin-install-confirmation.v1"
        || install.authority_revision != 1
        || !(1..=dispatch::MAX_EPOCH).contains(&install.admission_generation)
        || !dispatch::valid_id(&install.signer_key_id)
    {
        return Err(Error::Invalid);
    }
    if install.environment != environment {
        return Err(Error::Forbidden);
    }
    let attested = timestamp(&install.attested_at)?;
    let mut tx = control.pool.begin().await?;
    crate::rbac::mutation_budget(&mut tx).await?;
    // Admission writes acquire both locks exclusively in the foundation trigger.
    store::ownership_lock(&mut tx, false).await?;
    dispatch::ingress_lock(&mut tx, false).await?;
    let (generation, confirmed): (i64, bool) = sqlx::query_as(
        "SELECT admission_generation, activation_confirmed
         FROM admin_control_admission WHERE environment=$1 FOR UPDATE",
    )
    .bind(environment)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::Missing)?;
    if generation != install.admission_generation {
        return Err(Error::Forbidden);
    }
    let now = db_now(&mut tx).await?;
    control.keys.verify(
        install,
        environment,
        &install.signer_key_id,
        &install.signature,
        attested,
        now,
    )?;
    let hash = dispatch::fingerprint(&canonical::encode_wire(install).map_err(|_| Error::Invalid)?);
    let recorded: Option<String> = sqlx::query_scalar(
        "SELECT statement_hash FROM admin_control_install_confirmations
         WHERE environment=$1 AND admission_generation=$2",
    )
    .bind(environment)
    .bind(generation)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(recorded) = recorded {
        return if confirmed && recorded == hash {
            Ok(())
        } else {
            Err(Error::Conflict)
        };
    }
    if !fresh(now, attested) {
        return Err(Error::Invalid);
    }
    let unresolved_bare: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM admin_control_requests r WHERE r.delivered_at IS NOT NULL
              AND NOT EXISTS (SELECT 1 FROM admin_control_deliveries d
                WHERE d.environment=$1 AND d.logical_request_id=r.request_id
                  AND d.delivery_id=r.request_id AND d.admission_generation IS NOT NULL)
              AND NOT EXISTS (SELECT 1 FROM admin_control_legacy_mappings m
                  WHERE m.environment=$1 AND m.original_request_id=r.request_id)
         )",
    )
    .bind(environment)
    .fetch_one(&mut *tx)
    .await?;
    if unresolved_bare {
        return Err(Error::Conflict);
    }
    sqlx::query(
        "INSERT INTO admin_control_install_confirmations
         (environment, admission_generation, statement_hash, recorded_at) VALUES ($1,$2,$3,$4)",
    )
    .bind(environment)
    .bind(generation)
    .bind(hash)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE admin_control_admission SET activation_confirmed=true WHERE environment=$1",
    )
    .bind(environment)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub(super) async fn shared_fences(tx: &mut Transaction<'_, Postgres>) -> Result<(), Error> {
    crate::rbac::mutation_budget(tx).await?;
    store::ownership_lock(tx, true).await?;
    dispatch::ingress_lock(tx, true).await?;
    Ok(())
}

pub(super) async fn lock_dispatch(
    tx: &mut Transaction<'_, Postgres>,
    environment: &str,
    reference: i64,
) -> Result<dispatch::Delivery, Error> {
    shared_fences(tx).await?;
    let discovered = dispatch::delivery(&mut **tx, environment, reference)
        .await?
        .ok_or(Error::Missing)?;
    dispatch::lock_request(tx, discovered.logical_request_id).await?;
    sqlx::query_scalar::<_, Uuid>(
        "SELECT request_id FROM admin_control_requests WHERE request_id=$1 FOR UPDATE",
    )
    .bind(discovered.logical_request_id)
    .fetch_one(&mut **tx)
    .await?;
    dispatch::lock_delivery(tx, environment, reference)
        .await?
        .filter(|row| row.logical_request_id == discovered.logical_request_id)
        .ok_or(Error::Missing)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(super) use authorization::{
    authorize_recovery_for_test, fresh_replay_reader, post_fresh_replay,
};
