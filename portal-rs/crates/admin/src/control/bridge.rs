//! Historical bare deliveries share the original request row and settlement slot.
use super::{
    canonical, dispatch,
    recovery::{self, Error},
    replay::{self, NODE_SCHEMA, effect_command_digest as intent_digest},
    result_schema, retention, signer, store,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::Signature;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, Postgres, Transaction};
use std::{future::Future, pin::Pin};
use time::OffsetDateTime;
use uuid::Uuid;

enum Receipt {
    Agent(Value),
    Node(Value),
}

impl Receipt {
    fn parse(kind: &str, receipt: &[u8]) -> Result<Self, Error> {
        if !canonical::valid_object(receipt, 32) {
            return Err(Error::Invalid);
        }
        let value: Value = serde_json::from_slice(receipt).map_err(|_| Error::Invalid)?;
        if canonical::encode_wire(&value).map_err(|_| Error::Invalid)? != receipt {
            return Err(Error::Invalid);
        }
        match kind {
            "agent_result" => Ok(Self::Agent(value)),
            "node_receipt"
                if NODE_SCHEMA.as_ref().is_some_and(|schema| {
                    schema.is_valid(&json!({"outcome":"completed","receipt":value}))
                }) =>
            {
                Ok(Self::Node(value))
            }
            _ => Err(Error::Invalid),
        }
    }

    fn matches(&self, post: &Value, operation: &str) -> bool {
        match self {
            Self::Agent(old) => canonical::encode_wire(old)
                .ok()
                .zip(canonical::encode_wire(post).ok())
                .is_some_and(|(old, post)| old == post),
            Self::Node(node) => {
                let projected = Self::project_node(node, operation);
                projected.as_object().is_some_and(|fields| {
                    fields.iter().all(|(k, v)| {
                        if k == "result" {
                            canonical::encode_wire(v)
                                .ok()
                                .zip(post.get(k).and_then(|p| canonical::encode_wire(p).ok()))
                                .is_some_and(|(expected, posted)| {
                                    dispatch::fingerprint(&expected)
                                        == dispatch::fingerprint(&posted)
                                })
                        } else {
                            post.get(k) == Some(v)
                        }
                    })
                })
            }
        }
    }

    fn project_node(node: &Value, operation: &str) -> Value {
        if node["result"]["operation"] != operation {
            return Value::Null;
        }
        let preview = &node["preview"];
        let mut projected = json!({
            "request_id": node["request_id"],
            "admin_operation_id": node["operation_id"],
            "completed_at": node["completed_at"],
            "game_ledger_id": node["ledger_id"],
            "status": "succeeded",
            "error": null,
            "dry_run_preview": preview,
            "result": if preview.is_null() { &node["result"]["result"] } else { &Value::Null },
        });
        if !preview.is_null() {
            projected["effective_revision"] = Value::Null;
        } else if operation == "world.state.set" {
            projected["effective_revision"] = node["operation_id"].clone();
        }
        projected
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Evidence {
    contract: String,
    issuer: String,
    route: String,
    original_request_id: String,
    admin_operation_id: String,
    original_request_fingerprint: String,
    intent_digest: String,
    original_agent_id: String,
    original_owner_epoch: i64,
    receipt_kind: String,
    receipt_sha256: String,
    attested_at: String,
    pub(super) signer_key_id: String,
    pub(super) signature: String,
}

impl Evidence {
    fn validate(&self) -> Result<(Uuid, OffsetDateTime), Error> {
        if self.contract != "oteryn.admin-legacy-receipt-evidence.v1"
            || !recovery::valid_route(&self.route)
            || !dispatch::canonical_uuid_v7(&self.original_request_id)
            || !dispatch::canonical_uuid_v7(&self.admin_operation_id)
            || !dispatch::valid_id(&self.original_agent_id)
            || !dispatch::valid_id(&self.signer_key_id)
            || !(1..=dispatch::MAX_EPOCH).contains(&self.original_owner_epoch)
        {
            return Err(Error::Invalid);
        }
        for hash in [
            &self.receipt_sha256,
            &self.original_request_fingerprint,
            &self.intent_digest,
        ] {
            recovery::decoded::<32>(hash)?;
        }
        recovery::decoded::<64>(&self.signature)?;
        Ok((
            self.original_request_id
                .parse()
                .map_err(|_| Error::Invalid)?,
            recovery::timestamp(&self.attested_at)?,
        ))
    }
}

#[derive(sqlx::FromRow)]
pub(super) struct Mapping {
    pub(super) dispatch_ref: i64,
    pub(super) environment: String,
    evidence: Vec<u8>,
    receipt: Vec<u8>,
    receipt_sha256: String,
    pub(super) agent_id: String,
    pub(super) owner_epoch: i64,
    route: String,
    pub(super) confirmed: bool,
    pub(super) outcome: Option<String>,
    signed_request: Option<Vec<u8>>,
}

impl Mapping {
    pub(super) fn revalidate_evidence(
        &self,
        registry: &dispatch::Registry,
        now: OffsetDateTime,
    ) -> Result<(), Error> {
        if retention::compacted(&self.receipt) {
            return Err(Error::Conflict);
        }
        let evidence: Evidence =
            serde_json::from_slice(&self.evidence).map_err(|_| Error::Conflict)?;
        let (_, attested) = evidence.validate()?;
        let key = registry
            .historical_control(
                &self.environment,
                &evidence.signer_key_id,
                attested.unix_timestamp(),
                now.unix_timestamp(),
            )
            .ok_or(Error::Untrusted)?;
        let bytes = signer::adm_x1_signing_bytes(&evidence).map_err(|_| Error::Invalid)?;
        let signature = Signature::from_bytes(&recovery::decoded(&evidence.signature)?);
        key.verify_strict(&bytes, &signature)
            .map_err(|_| Error::BadSignature)?;
        if evidence.receipt_kind == "agent_result" {
            let completed = serde_json::from_slice::<signer::ResultEnvelope>(&self.receipt)
                .map_err(|_| Error::Invalid)?;
            let time = receipt_time(completed.completed_at.as_deref(), &evidence, now)?;
            let key = registry
                .historical_result(
                    &self.environment,
                    &self.agent_id,
                    self.owner_epoch,
                    time.unix_timestamp(),
                    now.unix_timestamp(),
                )
                .ok_or(Error::Untrusted)?;
            verify_agent_signature(&completed, key)?;
        }
        Ok(())
    }

    pub(super) fn binds_frame(&self, frame: &Value) -> bool {
        canonical::encode_wire(&frame["evidence"]).is_ok_and(|bytes| bytes == self.evidence)
            && frame["receipt_base64url"] == URL_SAFE_NO_PAD.encode(&self.receipt)
    }

    pub(super) fn historical_result(
        &self,
        request: &store::Request,
    ) -> Result<store::NewResult, Error> {
        let evidence: Evidence =
            serde_json::from_slice(&self.evidence).map_err(|_| Error::Conflict)?;
        let (status, payload) = match Receipt::parse(&evidence.receipt_kind, &self.receipt)? {
            Receipt::Agent(payload) => {
                let result: signer::ResultEnvelope =
                    serde_json::from_value(payload.clone()).map_err(|_| Error::Conflict)?;
                (store::Status::from(result.status), payload)
            }
            Receipt::Node(receipt) => {
                let mut payload = Receipt::project_node(&receipt, &request.operation);
                let fields = payload.as_object_mut().ok_or(Error::Conflict)?;
                fields.insert("agent_id".into(), json!(self.agent_id));
                (store::Status::Succeeded, payload)
            }
        };
        if matches!(
            status,
            store::Status::Queued
                | store::Status::Delivered
                | store::Status::Accepted
                | store::Status::InProgress
        ) || !(request.status.permits(status) || request.status == store::Status::Expired)
        {
            return Err(Error::Conflict);
        }
        Ok(store::NewResult {
            request_id: request.request_id,
            agent_id: self.agent_id.clone(),
            status,
            game_ledger_id: payload["game_ledger_id"].as_str().map(str::to_owned),
            error_code: payload["error"]["code"].as_str().map(str::to_owned),
            payload,
        })
    }

    pub(super) fn matches(&self, request: &store::Request, post: &Value) -> Result<bool, Error> {
        let signed = dispatch::signed_request(&request.canonical_envelope, &request.signature)?;
        let stored = self.signed_request.as_deref().ok_or(Error::Conflict)?;
        if stored != dispatch::exact_bytes(&signed)?
            || self.receipt_sha256 != dispatch::fingerprint(&self.receipt)
        {
            return Err(Error::Conflict);
        }
        let evidence: Evidence =
            serde_json::from_slice(&self.evidence).map_err(|_| Error::Conflict)?;
        if evidence.receipt_sha256 != self.receipt_sha256
            || evidence.original_request_id != request.request_id.to_string()
            || evidence.admin_operation_id != request.admin_operation_id.to_string()
            || evidence.original_request_fingerprint != dispatch::fingerprint(stored)
            || evidence.original_agent_id != self.agent_id
            || evidence.original_owner_epoch != self.owner_epoch
            || evidence.route != self.route
        {
            return Err(Error::Conflict);
        }
        Ok(
            Receipt::parse(&evidence.receipt_kind, &self.receipt)?
                .matches(post, &request.operation),
        )
    }
}

pub(super) async fn lock_mapping(
    connection: &mut PgConnection,
    request_id: Uuid,
) -> Result<Option<Mapping>, sqlx::Error> {
    sqlx::query_as(
        "SELECT m.dispatch_ref,m.environment,m.evidence,m.receipt,m.receipt_sha256,
                d.agent_id,d.owner_epoch,d.route,d.outcome,d.signed_request,
                (i.environment IS NOT NULL) AS confirmed
         FROM admin_control_legacy_mappings m
         JOIN admin_control_deliveries d USING (environment,dispatch_ref)
         JOIN admin_control_admission a USING (environment)
         LEFT JOIN admin_control_install_confirmations i
             ON i.environment=a.environment AND i.admission_generation=a.admission_generation
         WHERE m.original_request_id=$1
         FOR UPDATE OF d,m",
    )
    .bind(request_id)
    .fetch_optional(connection)
    .await
}

/// Returns true for a stored ordinary acknowledgement and false for an
/// eligible first settlement. Errors leave the original work untouched.
pub(super) async fn check_result(
    connection: &mut PgConnection,
    mapping: &Mapping,
    request: &store::Request,
    e: &signer::ResultEnvelope,
    payload: &Value,
    now: OffsetDateTime,
    (registry, negotiated): (Option<&dispatch::Registry>, bool),
) -> Result<bool, super::control_http::HttpError> {
    use super::control_http::HttpError;
    use axum::http::StatusCode;
    let mapped_error = |code| {
        HttpError(
            if negotiated {
                StatusCode::UNPROCESSABLE_ENTITY
            } else {
                StatusCode::CONFLICT
            },
            code,
        )
    };
    let progress = matches!(
        e.status,
        signer::Status::Accepted | signer::Status::InProgress
    );
    let ordinary_result = mapping.outcome.as_deref() == Some("ordinary_result");
    if ordinary_result && !progress {
        let duplicate: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM admin_control_results WHERE request_id=$1 AND agent_id=$2 AND payload=$3)",
        )
        .bind(e.request_id).bind(&e.agent_id).bind(payload).fetch_one(&mut *connection).await?;
        // An exact retry already passed validation before settlement.
        if duplicate {
            return Ok(true);
        }
    }
    if !result_schema::valid_operation_receipt(request, e, payload, now) {
        return Err(HttpError::invalid());
    }
    if progress {
        return Err(mapped_error("ADM_PRECONDITION_FAILED"));
    }
    if ordinary_result {
        return Err(mapped_error("ADM_IDEMPOTENCY_CONFLICT"));
    }
    if mapping.confirmed || mapping.outcome.is_some() {
        return Err(mapped_error("ADM_PRECONDITION_FAILED"));
    }
    // Reconciliation verified the persisted evidence before committing the
    // mapping. When configured, also enforce current registry trust.
    if let Some(registry) = registry {
        mapping
            .revalidate_evidence(registry, now)
            .map_err(|error| match error {
                Error::Untrusted => HttpError(StatusCode::FORBIDDEN, "ADM_SIGNER_UNTRUSTED"),
                Error::BadSignature => HttpError(StatusCode::FORBIDDEN, "ADM_BAD_SIGNATURE"),
                _ => mapped_error("ADM_IDEMPOTENCY_CONFLICT"),
            })?;
    }
    if !mapping
        .matches(request, payload)
        .map_err(|error| match error {
            super::recovery::Error::Fence(store::Error::Storage(error))
            | super::recovery::Error::Storage(error) => HttpError::from(error),
            _ => mapped_error("ADM_IDEMPOTENCY_CONFLICT"),
        })?
    {
        return Err(mapped_error("ADM_IDEMPOTENCY_CONFLICT"));
    }
    Ok(false)
}

pub(super) async fn settle(
    connection: &mut PgConnection,
    environment: &str,
    reference: i64,
) -> Result<(), store::Error> {
    let changed = sqlx::query(
        "UPDATE admin_control_deliveries SET outcome='ordinary_result'
         WHERE environment=$1 AND dispatch_ref=$2 AND outcome IS NULL",
    )
    .bind(environment)
    .bind(reference)
    .execute(connection)
    .await?
    .rows_affected();
    if changed != 1 {
        return Err(store::Error::Conflict);
    }
    Ok(())
}

pub(super) async fn validate_publisher(
    connection: &mut PgConnection,
    mapping: &Mapping,
    agent: &str,
    epoch: i64,
) -> Result<(), store::Error> {
    if mapping.agent_id != agent
        || mapping.owner_epoch != epoch
        || !dispatch::route_owner(connection, &mapping.environment, &mapping.route)
            .await?
            .is_some_and(|owner| owner.agent_id == agent && owner.owner_epoch == epoch)
    {
        return Err(store::Error::Unavailable);
    }
    Ok(())
}

pub(super) async fn reconcile(
    control: &recovery::Control,
    env: &str,
    event: &str,
    evidence: &Evidence,
    encoded_receipt: &str,
) -> Result<Value, Error> {
    let (id, attested) = evidence.validate()?;
    let event_id = Uuid::parse_str(event).map_err(|_| Error::Invalid)?;
    if event_id.to_string() != event {
        return Err(Error::Invalid);
    }
    let event = event_id;
    if encoded_receipt.len() > 699_051 {
        return Err(Error::Limit);
    }
    let receipt = URL_SAFE_NO_PAD
        .decode(encoded_receipt)
        .map_err(|_| Error::Invalid)?;
    if receipt.len() > 524_288 {
        return Err(Error::Limit);
    }
    if evidence.issuer != format!("platform/{env}") {
        return Err(Error::Forbidden);
    }
    if dispatch::fingerprint(&receipt) != evidence.receipt_sha256 {
        return Err(Error::BadSignature);
    }
    let parsed = Receipt::parse(&evidence.receipt_kind, &receipt)?;
    let mut tx = control.pool.begin().await?;
    crate::rbac::mutation_budget(&mut tx).await?;
    recovery::shared_fences(&mut tx).await?;
    let now = recovery::db_now(&mut tx).await?;
    control.keys.verify(
        evidence,
        env,
        &evidence.signer_key_id,
        &evidence.signature,
        attested,
        now,
    )?;
    let issuance =
        recovery::issuance::lookup_bare_with_route(&mut tx, env, id, true, Some(&evidence.route))
            .await?;
    let signed = dispatch::exact_bytes(&issuance.request)?;
    let fingerprint = dispatch::fingerprint(&signed);
    let request: store::Request =
        sqlx::query_as("SELECT * FROM admin_control_requests WHERE request_id=$1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    if event != issuance.delivered_event
        || issuance.original_agent != evidence.original_agent_id
        || issuance.original_epoch != evidence.original_owner_epoch
        || issuance.route != evidence.route
        || evidence.admin_operation_id != request.admin_operation_id.to_string()
        || evidence.original_request_fingerprint != fingerprint
        || evidence.intent_digest != intent_digest(&issuance.request)?
    {
        return Err(Error::Conflict);
    }
    let previous = lock_mapping(&mut tx, id).await?;
    let evidence_bytes = canonical::encode_wire(evidence).map_err(|_| Error::Invalid)?;
    let reference = if let Some(previous) = previous {
        if previous.environment != env
            || previous.signed_request.as_deref() != Some(signed.as_slice())
            || previous.evidence != evidence_bytes
            || previous.receipt != receipt
        {
            return Err(Error::Conflict);
        }
        previous.revalidate_evidence(control.keys.result_keys(), now)?;
        previous.dispatch_ref
    } else {
        if !recovery::fresh(now, attested) {
            return Err(Error::Invalid);
        }
        verify_receipt(&control.keys, &request, evidence, &parsed, now)?;
        let accepted: Vec<Value> = sqlx::query_scalar(
            "SELECT payload FROM admin_control_results WHERE request_id=$1
             AND status IN ('succeeded','failed','rejected','expired','cancelled') LIMIT 2",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        let outcome = match accepted.as_slice() {
            [] => None,
            [post]
                if post["agent_id"] == evidence.original_agent_id
                    && parsed.matches(post, &request.operation) =>
            {
                Some("ordinary_result")
            }
            _ => return Err(Error::Conflict),
        };
        let reference: i64 = sqlx::query_scalar(
            "INSERT INTO admin_control_deliveries
             (environment,delivery_id,logical_request_id,admin_operation_id,signed_request,
              request_fingerprint,mode,route,agent_id,owner_epoch,delivered_event_id,outcome,recorded_at)
             VALUES ($1,$2,$2,$3,$4,$5,'execute',$6,$7,$8,$9,$10,$11) RETURNING dispatch_ref",
        )
        .bind(env)
        .bind(id)
        .bind(request.admin_operation_id)
        .bind(signed)
        .bind(&fingerprint)
        .bind(&issuance.route)
        .bind(&issuance.original_agent)
        .bind(issuance.original_epoch)
        .bind(event)
        .bind(outcome)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO admin_control_legacy_mappings
             (environment,dispatch_ref,original_request_id,delivered_event_id,signing_event_id,
              evidence,receipt,receipt_sha256,recorded_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)",
        )
        .bind(env)
        .bind(reference)
        .bind(id)
        .bind(event)
        .bind(issuance.signing_event)
        .bind(evidence_bytes)
        .bind(receipt)
        .bind(&evidence.receipt_sha256)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        reference
    };
    tx.commit().await?;
    Ok(json!({
        "dispatch_ref": reference.to_string(), "request_fingerprint":fingerprint,
        "route":issuance.route, "original_agent_id":issuance.original_agent,
        "original_owner_epoch":issuance.original_epoch,
    }))
}

fn verify_receipt(
    keys: &recovery::Keys,
    request: &store::Request,
    evidence: &Evidence,
    receipt: &Receipt,
    now: OffsetDateTime,
) -> Result<(), Error> {
    match receipt {
        Receipt::Agent(payload) => {
            let result: signer::ResultEnvelope =
                serde_json::from_value(payload.clone()).map_err(|_| Error::Invalid)?;
            let completed = receipt_time(result.completed_at.as_deref(), evidence, now)?;
            if result.agent_id != evidence.original_agent_id
                || !result_schema::valid_operation_receipt(request, &result, payload, now)
            {
                return Err(Error::Invalid);
            }
            let env = evidence
                .issuer
                .strip_prefix("platform/")
                .ok_or(Error::Forbidden)?;
            let key = keys
                .result_keys()
                .historical_result(
                    env,
                    &evidence.original_agent_id,
                    evidence.original_owner_epoch,
                    completed.unix_timestamp(),
                    now.unix_timestamp(),
                )
                .ok_or(Error::Untrusted)?;
            verify_agent_signature(&result, key)?;
        }
        Receipt::Node(node) => {
            let projected = Receipt::project_node(node, &request.operation);
            let completed = receipt_time(node["completed_at"].as_str(), evidence, now)?;
            if request.operation_version != 1
                || projected["request_id"] != request.request_id.to_string()
                || projected["admin_operation_id"] != request.admin_operation_id.to_string()
                || !node["ledger_id"]
                    .as_str()
                    .is_some_and(dispatch::canonical_uuid_v7)
                || !result_schema::completed_after_issuance(request, completed)
                || request.dry_run == projected["dry_run_preview"].is_null()
                || (!request.dry_run
                    && !result_schema::valid_operation_result(
                        &request.operation,
                        request.operation_version,
                        &request.params,
                        &projected["result"],
                    ))
            {
                return Err(Error::Invalid);
            }
        }
    }
    Ok(())
}

fn verify_agent_signature(
    result: &signer::ResultEnvelope,
    key: &ed25519_dalek::VerifyingKey,
) -> Result<(), Error> {
    let signature = Signature::from_bytes(&recovery::decoded(&result.signature)?);
    let bytes = signer::adm_x1_signing_bytes(result).map_err(|_| Error::Invalid)?;
    key.verify_strict(&bytes, &signature)
        .map_err(|_| Error::BadSignature)
}

fn receipt_time(
    completed: Option<&str>,
    evidence: &Evidence,
    now: OffsetDateTime,
) -> Result<OffsetDateTime, Error> {
    let completed = OffsetDateTime::parse(
        completed.ok_or(Error::Invalid)?,
        &time::format_description::well_known::Rfc3339,
    )
    .map_err(|_| Error::Invalid)?;
    if completed > now || completed > recovery::timestamp(&evidence.attested_at)? {
        return Err(Error::Invalid);
    }
    Ok(completed)
}

/// Replay-only disclosure authority, evaluated with the request and dispatch
/// already locked. Implementations must recheck the original session, grant,
/// active principal, role, route and receipt target in this transaction.
pub(super) trait ReplayDisclosure: Send + Sync {
    fn current<'a, 'db>(
        &'a self,
        tx: &'a mut Transaction<'db, Postgres>,
        delivery: &'a dispatch::Delivery,
        now: OffsetDateTime,
    ) -> Pin<Box<dyn Future<Output = Result<bool, Error>> + Send + 'a>>;
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Continuation {
    contract: String,
    dispatch_ref: String,
    request_fingerprint: String,
    history_ref: String,
    route: String,
    original_agent_id: String,
    original_owner_epoch: i64,
    publisher_agent_id: String,
    publishing_epoch: i64,
    admission_generation: i64,
    attested_at: String,
    signer_key_id: String,
    signature: String,
}

impl Continuation {
    fn validate(&self) -> Result<(i64, OffsetDateTime), Error> {
        if self.contract != "oteryn.admin-ingress-continuation.v1"
            || !recovery::valid_route(&self.route)
            || ![
                &self.original_agent_id,
                &self.publisher_agent_id,
                &self.signer_key_id,
            ]
            .iter()
            .all(|id| dispatch::valid_id(id))
            || ![
                self.original_owner_epoch,
                self.publishing_epoch,
                self.admission_generation,
            ]
            .iter()
            .all(|n| (1..=dispatch::MAX_EPOCH).contains(n))
        {
            return Err(Error::Invalid);
        }
        recovery::decoded::<32>(&self.request_fingerprint)?;
        recovery::decoded::<32>(&self.history_ref)?;
        recovery::decoded::<64>(&self.signature)?;
        Ok((
            recovery::reference(&self.dispatch_ref)?,
            recovery::timestamp(&self.attested_at)?,
        ))
    }

    fn binds(&self, delivery: &dispatch::Delivery, now: OffsetDateTime) -> bool {
        let Some(signed_request) = retention::live_mapping_payload(delivery, now) else {
            return false;
        };
        delivery.mode == "replay_only"
            && delivery.outcome.is_none()
            && self.dispatch_ref == delivery.dispatch_ref.to_string()
            && self.route == delivery.route
            && self.original_agent_id == delivery.agent_id
            && self.original_owner_epoch == delivery.owner_epoch
            && self.request_fingerprint == delivery.request_fingerprint
            && self.request_fingerprint == dispatch::fingerprint(signed_request)
            && delivery.admission_generation == Some(self.admission_generation)
            && delivery.history_ref.as_deref() == Some(&self.history_ref)
    }
}

pub(super) async fn continue_ingress(
    control: &recovery::Control,
    env: &str,
    ingress: &Continuation,
) -> Result<(), Error> {
    let (reference, attested) = ingress.validate()?;
    let mut tx = control.pool.begin().await?;
    crate::rbac::mutation_budget(&mut tx).await?;
    let delivery = recovery::lock_dispatch(&mut tx, env, reference).await?;
    if !recovery::owns_route(
        &mut tx,
        &delivery,
        &ingress.publisher_agent_id,
        ingress.publishing_epoch,
    )
    .await?
    {
        return Err(Error::Missing);
    }
    let now = recovery::db_now(&mut tx).await?;
    if !ingress.binds(&delivery, now) {
        return Err(Error::Conflict);
    }
    control.keys.verify(
        ingress,
        env,
        &ingress.signer_key_id,
        &ingress.signature,
        attested,
        now,
    )?;
    let disclosure_live = match &control.disclosure {
        Some(disclosure) => disclosure.current(&mut tx, &delivery, now).await?,
        None => replay::live_bundle(
            &control.pool,
            &mut tx,
            control.keys.result_keys(),
            &delivery,
        )
        .await?
        .is_some(),
    };
    if !disclosure_live {
        // The replay checker may have permanently revoked the grant.
        tx.commit().await?;
        return Err(Error::Forbidden);
    }
    let bytes = canonical::encode_wire(ingress).map_err(|_| Error::Invalid)?;
    let previous = continuation(
        &mut tx,
        &delivery,
        &ingress.publisher_agent_id,
        ingress.publishing_epoch,
    )
    .await?;
    if let Some(previous) = previous {
        return if retention::compacted(&previous) {
            Err(Error::Forbidden)
        } else if previous == bytes {
            Ok(())
        } else {
            Err(Error::Conflict)
        };
    }
    if !recovery::fresh(now, attested) {
        return Err(Error::Invalid);
    }
    sqlx::query(
        "INSERT INTO admin_control_ingress_continuations
         (environment,dispatch_ref,publisher,owner_epoch,statement,recorded_at) VALUES ($1,$2,$3,$4,$5,$6)",
    )
    .bind(env).bind(reference).bind(&ingress.publisher_agent_id)
    .bind(ingress.publishing_epoch).bind(bytes).bind(now)
    .execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

async fn continuation(
    connection: &mut PgConnection,
    delivery: &dispatch::Delivery,
    publisher: &str,
    epoch: i64,
) -> Result<Option<Vec<u8>>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT statement FROM admin_control_ingress_continuations
         WHERE environment=$1 AND dispatch_ref=$2 AND publisher=$3 AND owner_epoch=$4",
    )
    .bind(&delivery.environment)
    .bind(delivery.dispatch_ref)
    .bind(publisher)
    .bind(epoch)
    .fetch_optional(connection)
    .await
}

/// Exact replay lookup has already fenced the current owner and revalidated
/// the original disclosure grant before checking staging authority here.
pub(super) async fn current_ingress_continuation(
    tx: &mut Transaction<'_, Postgres>,
    delivery: &dispatch::Delivery,
    publisher: &str,
    epoch: i64,
    registry: &dispatch::Registry,
    now: OffsetDateTime,
) -> Result<bool, Error> {
    let Some(bytes) = continuation(tx, delivery, publisher, epoch).await? else {
        return Ok(false);
    };
    if retention::compacted(&bytes) {
        return Ok(false);
    }
    let statement: Continuation = serde_json::from_slice(&bytes).map_err(|_| Error::Conflict)?;
    if !statement.binds(delivery, now)
        || statement.publisher_agent_id != publisher
        || statement.publishing_epoch != epoch
    {
        return Ok(false);
    }
    let (_, attested) = statement.validate()?;
    let Some(key) = registry.historical_control(
        &delivery.environment,
        &statement.signer_key_id,
        attested.unix_timestamp(),
        now.unix_timestamp(),
    ) else {
        return Ok(false);
    };
    let signature = Signature::from_bytes(&recovery::decoded(&statement.signature)?);
    let bytes = signer::adm_x1_signing_bytes(&statement).map_err(|_| Error::Invalid)?;
    key.verify_strict(&bytes, &signature)
        .map_err(|_| Error::BadSignature)?;
    Ok(true)
}

#[derive(sqlx::FromRow)]
struct RecoveryEvidence {
    evidence: Vec<u8>,
    receipt: Vec<u8>,
    receipt_sha256: String,
    signing_event_id: Option<Uuid>,
}

pub(super) async fn recovery_mapping(
    tx: &mut Transaction<'_, Postgres>,
    delivery: &dispatch::Delivery,
    keys: &recovery::Keys,
    now: OffsetDateTime,
) -> Result<(), Error> {
    let signed_request = retention::live_mapping_payload(delivery, now).ok_or(Error::Conflict)?;
    let RecoveryEvidence {
        evidence,
        receipt,
        receipt_sha256,
        signing_event_id,
    } = sqlx::query_as(
        "SELECT evidence,receipt,receipt_sha256,signing_event_id FROM admin_control_legacy_mappings
         WHERE environment=$1 AND dispatch_ref=$2 AND original_request_id=$3
           AND delivered_event_id=$4 AND recorded_at > $5::timestamptz - interval '720 hours'",
    )
    .bind(&delivery.environment)
    .bind(delivery.dispatch_ref)
    .bind(delivery.logical_request_id)
    .bind(delivery.delivered_event_id)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Error::Forbidden)?;
    if retention::compacted(&receipt) {
        return Err(Error::Forbidden);
    }
    let evidence: Evidence = serde_json::from_slice(&evidence).map_err(|_| Error::Conflict)?;
    let (id, attested) = evidence.validate()?;
    keys.verify(
        &evidence,
        &delivery.environment,
        &evidence.signer_key_id,
        &evidence.signature,
        attested,
        now,
    )?;
    if id != delivery.logical_request_id
        || evidence.admin_operation_id != delivery.admin_operation_id.to_string()
        || evidence.issuer != format!("platform/{}", delivery.environment)
        || evidence.route != delivery.route
        || evidence.original_agent_id != delivery.agent_id
        || evidence.original_owner_epoch != delivery.owner_epoch
        || evidence.original_request_fingerprint != delivery.request_fingerprint
        || receipt_sha256 != evidence.receipt_sha256
        || receipt_sha256 != dispatch::fingerprint(&receipt)
    {
        return Err(Error::Conflict);
    }
    let issuance = recovery::issuance::lookup_bare_with_route(
        tx,
        &delivery.environment,
        delivery.logical_request_id,
        true,
        Some(&evidence.route),
    )
    .await?;
    if Some(issuance.delivered_event) != delivery.delivered_event_id
        || issuance.signing_event != signing_event_id
        || issuance.route != delivery.route
        || issuance.original_agent != delivery.agent_id
        || issuance.original_epoch != delivery.owner_epoch
        || dispatch::exact_bytes(&issuance.request)? != signed_request
        || intent_digest(&issuance.request)? != evidence.intent_digest
    {
        return Err(Error::Conflict);
    }
    // Bare stream rows have no terminal marker. Only the complete ordered bytes
    // of the attested receipt can corroborate the end of a retained stream.
    let corroborated: bool = sqlx::query_scalar(
        "WITH chunks AS (
             SELECT chunk_index, agent_id, payload,
                    sum(octet_length(payload)) OVER (ORDER BY chunk_index) AS end_offset
             FROM admin_control_stream_chunks WHERE request_id=$1
         )
         SELECT count(*)=0 OR (
             count(*)=max(chunk_index)+1 AND max(end_offset)=octet_length($3::bytea)
             AND bool_and(agent_id=$2 AND octet_length(payload)>0 AND
                 payload=substring($3 FROM (end_offset-octet_length(payload)+1)::integer
                                      FOR octet_length(payload)))
         ) FROM chunks",
    )
    .bind(id)
    .bind(&delivery.agent_id)
    .bind(&receipt)
    .fetch_one(&mut **tx)
    .await?;
    if !corroborated {
        return Err(Error::Conflict);
    }
    let request = sqlx::query_as("SELECT * FROM admin_control_requests WHERE request_id=$1")
        .bind(id)
        .fetch_one(&mut **tx)
        .await?;
    let parsed = Receipt::parse(&evidence.receipt_kind, &receipt)?;
    verify_receipt(keys, &request, &evidence, &parsed, now)
}

#[cfg(test)]
mod tests;
