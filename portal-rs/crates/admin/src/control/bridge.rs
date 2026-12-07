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
    authority: (&dispatch::Registry, bool),
) -> Result<bool, super::control_http::HttpError> {
    use super::control_http::HttpError;
    use axum::http::StatusCode;
    let mapped_error = |code| {
        HttpError(
            if authority.1 {
                StatusCode::UNPROCESSABLE_ENTITY
            } else {
                StatusCode::CONFLICT
            },
            code,
        )
    };
    if matches!(
        e.status,
        signer::Status::Accepted | signer::Status::InProgress
    ) {
        return Err(mapped_error("ADM_PRECONDITION_FAILED"));
    }
    if mapping.outcome.as_deref() == Some("ordinary_result") {
        let duplicate: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM admin_control_results WHERE request_id=$1 AND agent_id=$2 AND payload=$3)",
        )
        .bind(e.request_id).bind(&e.agent_id).bind(payload).fetch_one(&mut *connection).await?;
        return if duplicate {
            Ok(true)
        } else {
            Err(mapped_error("ADM_IDEMPOTENCY_CONFLICT"))
        };
    }
    if !result_schema::valid_operation_receipt(request, e, payload, now) {
        return Err(HttpError::invalid());
    }
    if mapping.confirmed || mapping.outcome.is_some() {
        return Err(mapped_error("ADM_PRECONDITION_FAILED"));
    }
    mapping
        .revalidate_evidence(authority.0, now)
        .map_err(|error| match error {
            Error::Untrusted => HttpError(StatusCode::FORBIDDEN, "ADM_SIGNER_UNTRUSTED"),
            Error::BadSignature => HttpError(StatusCode::FORBIDDEN, "ADM_BAD_SIGNATURE"),
            _ => mapped_error("ADM_IDEMPOTENCY_CONFLICT"),
        })?;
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
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn bridge_vector_706() -> Result<(), Box<dyn std::error::Error>> {
        let fixture: Value = serde_json::from_str(include_str!("fixtures/bridge-vector-706.json"))?;
        let frame: Value =
            serde_json::from_str(include_str!("recovery/fixtures/world-replay-frame.json"))?;
        let receipt = URL_SAFE_NO_PAD.decode(
            frame["payload"]["receipt_base64url"]
                .as_str()
                .ok_or(Error::Invalid)?,
        )?;
        let expected = Receipt::parse("node_receipt", &receipt)?;
        let vector = &fixture["vector"];
        assert_eq!(vector["dispatch_ref"], "706");
        for key in vector["post_order"].as_array().ok_or(Error::Invalid)? {
            let case = &vector["posts"][key.as_str().ok_or(Error::Invalid)?];
            let body = &case["body"];
            assert_eq!(
                dispatch::fingerprint(&canonical::encode_wire(body)?),
                case["body_sha256"]
            );
            assert_eq!(
                expected.matches(body, "world.state.set"),
                case["receipt_agreement"] == "matches"
            );
        }
        assert!(Receipt::parse("node_receipt", b"{}").is_err());
        Ok(())
    }

    #[derive(Default)]
    struct Disclosure(std::sync::atomic::AtomicBool);

    impl ReplayDisclosure for Disclosure {
        fn current<'a, 'db>(
            &'a self,
            _: &'a mut Transaction<'db, Postgres>,
            _: &'a dispatch::Delivery,
            _: OffsetDateTime,
        ) -> Pin<Box<dyn Future<Output = Result<bool, Error>> + Send + 'a>> {
            Box::pin(async { Ok(self.0.load(std::sync::atomic::Ordering::Relaxed)) })
        }
    }

    #[tokio::test]
    async fn bridge_postgres_vector_706() -> Result<(), Box<dyn std::error::Error>> {
        use crate::control::control_http::{
            AgentBinding, router_with_dispatch,
            tests::{Database, post_dispatch},
        };
        use axum::{
            body::{Body, to_bytes},
            http::{Request, StatusCode},
        };
        use ed25519_dalek::{Signer, SigningKey};
        use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
        use std::sync::Arc;
        use time::format_description::well_known::Rfc3339;
        use tower::ServiceExt;

        let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
        let db = Database::open()
            .await
            .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
        let result = async {
            let fixture: Value = serde_json::from_str(include_str!("fixtures/bridge-vector-706.json"))?;
            let vector = &fixture["vector"];
            let frame: Value =
                serde_json::from_str(include_str!("recovery/fixtures/world-replay-frame.json"))?;
            let encoded = frame["payload"]["receipt_base64url"].as_str().ok_or(Error::Invalid)?;
            let posts = &vector["posts"];
            let id = Uuid::parse_str(posts["matching_success"]["body"]["request_id"].as_str().ok_or(Error::Invalid)?)?;
            use sha2::{Digest, Sha256};
            let actor = Uuid::parse_str("019a5620-0000-7000-8000-000000000024")?;
            let revision = "019a5620-0000-7000-8000-000000000020";
            let route = frame["route"].as_str().ok_or(Error::Invalid)?;
            let world = route.strip_prefix("world/").ok_or(Error::Invalid)?;
            let original: Value = serde_json::from_str(include_str!(
                "fixtures/admin-control-v1/vectors/phase-2/world.state.set-valid.json"
            ))?;
            let mut signed = original["request"].clone();
            signed["actor"]["admin_id"] = json!(actor);
            signed["actor"]["ip_hash"] = json!(format!("{:x}", Sha256::digest(b"192.0.2.1/32")));
            signed["actor"]["session_ref"] = json!(format!("{:x}", Sha256::digest([0x24; 32])));
            signed["target"]["world_id"] = json!(world);
            signed["request_id"] = json!(id);
            signed["admin_operation_id"] = json!(id);
            signed["signer_key_id"] = json!("fixture-platform");
            signed["nonce"] = json!(URL_SAFE_NO_PAD.encode(id.as_bytes()));
            signed["approvals"] = json!([{
                "approval_id":"019a5620-0000-7000-8000-000000000026",
                "admin_id":"019a5620-0000-7000-8000-000000000027",
                "approved_at":"2026-11-05T11:59:55Z",
            }]);
            signed["params"]["expected_revision"] = json!(revision);
            signed["params"]["preview_digest"] = json!(dispatch::fingerprint(&canonical::encode_wire(
                &json!([world,revision,"maintenance",[]]),
            )?));
            let unsigned = signer::adm_x1_signing_bytes(&signed)?;
            let signature = SigningKey::from_bytes(&[0x11; 32]).sign(&unsigned).to_bytes();
            signed["signature"] = json!(URL_SAFE_NO_PAD.encode(signature));
            let fingerprint = dispatch::fingerprint(&dispatch::exact_bytes(&signed)?);
            assert_eq!(fingerprint, vector["original_request_fingerprint"]);
            assert_eq!(intent_digest(&signed)?, frame["payload"]["evidence"]["intent_digest"]);
            sqlx::query("INSERT INTO admin_control_admission VALUES ('staging',1,true,false)")
                .execute(&db.pool).await?;
            sqlx::query("INSERT INTO admin_control_route_owners VALUES ('staging',$1,'agent-a',10)")
                .bind(route).execute(&db.pool).await?;
            sqlx::query("INSERT INTO admin_control_agents
                (agent_id,build,catalog_digest,advertised_operations,served_worlds,served_nodes,owner_epoch)
                VALUES ('agent-a','fixture',decode(repeat('00',32),'hex'),'[]',ARRAY[$1::text],'{}',10)")
                .bind(world).execute(&db.pool).await?;
            sqlx::query("INSERT INTO admin_control_requests
                (request_id,admin_operation_id,operation,operation_version,kind,target,params,params_digest,dry_run,
                 risk_class,actor,reason,approvals,issued_at,expires_at,nonce,signer_key_id,canonical_envelope,signature,
                 status,agent_id,delivered_at)
                VALUES ($1,$1,'world.state.set',1,'command',$2,$3,decode(repeat('00',32),'hex'),false,
                   'R3',$4,$5,$11,$6,$7,$8,'fixture-platform',$9,$10,'delivered','agent-a',$6)")
                .bind(id).bind(&signed["target"]).bind(&signed["params"]).bind(actor).bind(&signed["reason"])
                .bind(recovery::timestamp(signed["issued_at"].as_str().ok_or(Error::Invalid)?)?)
                .bind(recovery::timestamp(signed["expires_at"].as_str().ok_or(Error::Invalid)?)?)
                .bind(URL_SAFE_NO_PAD.decode(signed["nonce"].as_str().ok_or(Error::Invalid)?)?)
                .bind(unsigned).bind(signature.as_slice()).bind(&signed["approvals"]).execute(&db.pool).await?;
            let deliver_sql = "INSERT INTO audit_log (action,target,before,after,request_id)
                VALUES ('admin.control.transition',$1,'{\"status\":\"queued\"}',
                '{\"status\":\"delivered\",\"owner_epoch\":10}',$2) RETURNING id";
            let event: Uuid = sqlx::query_scalar(deliver_sql)
                .bind(id.to_string()).bind(id).fetch_one(&db.pool).await?;

            let now = OffsetDateTime::now_utc().replace_nanosecond(0)?;
            let control_key = SigningKey::from_bytes(&[0x44; 32]);
            let result_key = SigningKey::from_bytes(&[0x22; 32]);
            let successor_key = SigningKey::from_bytes(&[0x33; 32]);
            let registry = json!([{
                "environment":"staging","key_id":"fixture-control","purpose":"control_evidence",
                "agent_id":null,"epochs":[],"public_key":URL_SAFE_NO_PAD.encode(control_key.verifying_key()),
                "not_before":0,"not_after":i64::MAX,"retired_at":null,"revoked_at":null
            },{
                "environment":"staging","key_id":"fixture-agent","purpose":"result",
                "agent_id":"agent-a","epochs":[10],"public_key":URL_SAFE_NO_PAD.encode(result_key.verifying_key()),
                "not_before":0,"not_after":i64::MAX,"retired_at":null,"revoked_at":null
            },{
                "environment":"staging","key_id":"fixture-successor","purpose":"result",
                "agent_id":"agent-b","epochs":[11],"public_key":URL_SAFE_NO_PAD.encode(successor_key.verifying_key()),
                "not_before":0,"not_after":i64::MAX,"retired_at":null,"revoked_at":null
            }]).to_string();
            let control_peer = Identity::dns_san("game-control.staging.test")?;
            let disclosure = Arc::new(Disclosure::default());
            let evidence_app = recovery::evidence_router(recovery::Control {
                pool: db.pool.clone(),
                identities: Arc::new(IdentityMap::new(vec![Binding {
                    identity:control_peer.clone(), group:"staging".into(),
                }])?),
                keys: Arc::new(recovery::Keys::parse(&registry)?),
                disclosure:Some(disclosure.clone()),
            });
            let evidence_post = |body:Value, verified:bool| {
                let app = evidence_app.clone();
                let peer = control_peer.clone();
                async move {
                    let mut request = Request::post("/internal/v1/admin-control/delivery-evidence")
                        .body(Body::from(body.to_string()))?;
                    if verified {
                        request.extensions_mut().insert(VerifiedClient::from_verified_tls13_http11(peer));
                    }
                    Ok::<_, Box<dyn std::error::Error>>(app.oneshot(request).await?)
                }
            };
            let mut evidence = frame["payload"]["evidence"].clone();
            evidence["attested_at"] = json!(now.format(&Rfc3339)?);
            evidence["original_request_fingerprint"] = json!(fingerprint);
            evidence["intent_digest"] = json!(intent_digest(&signed)?);
            evidence["signature"] = json!(URL_SAFE_NO_PAD.encode(control_key
                .sign(&signer::adm_x1_signing_bytes(&evidence)?).to_bytes()));
            let upload = json!({
                "kind":"bridge_bare_delivery","delivered_event_id":event,"evidence":evidence,"receipt_base64url":encoded,
            });
            assert_eq!(evidence_post(upload.clone(), false).await?.status(), StatusCode::FORBIDDEN);
            let mut malformed = upload.clone();
            malformed["receipt_base64url"] = json!("$");
            assert_eq!(evidence_post(malformed, true).await?.status(), StatusCode::BAD_REQUEST);
            assert_eq!(evidence_post(upload.clone(), true).await?.status(), StatusCode::NOT_FOUND);

            let signing: Uuid = sqlx::query_scalar(
                "INSERT INTO audit_log (action,target,actor,request_id,before,after)
                 VALUES ('admin.control.phase2.signed',$1,$2,$3,'null','null') RETURNING id",
            ).bind(id.to_string()).bind(actor).bind(id).fetch_one(&db.pool).await?;
            sqlx::query("ALTER TABLE admin_control_deliveries ALTER COLUMN dispatch_ref RESTART WITH 706")
                .execute(&db.pool).await?;
            let binding = AgentBinding {
                allowed_worlds:vec![world.into()], allowed_nodes:vec![], agent_id:"agent-a".into(),
                identity:Identity::san("urn:test:agent-a")?,
                result_key:Some((result_key.verifying_key(), signer::Validity {not_before:0,not_after:i64::MAX})),
            };
            let app = router_with_dispatch(db.pool.clone(), true, vec![binding.clone()],
                store::Phase2Allowlist::default(), Some(Arc::new(dispatch::Registry::parse(&registry)?)))?;
            let legacy = router_with_dispatch(db.pool.clone(), true, vec![binding.clone()],
                store::Phase2Allowlist::default(), None)?;
            let stream = json!({"agent_id":"agent-a","owner_epoch":10,"request_id":id,
                "chunks":[{"index":0,"data":encoded}]});
            let first = post_dispatch(legacy.clone(), "stream", stream.clone(), true, None).await;
            assert_eq!(first.status(), StatusCode::OK);
            let legacy_ack = to_bytes(first.into_body(), 1024).await?;
            for _ in 0..2 {
                let res = evidence_post(upload.clone(), true).await?;
                assert_eq!(res.status(), StatusCode::OK);
                let mapped:Value = serde_json::from_slice(&to_bytes(res.into_body(), 1024).await?)?;
                assert_eq!(mapped["dispatch_ref"], vector["dispatch_ref"]);
            }
            let mut revoked_registry: Value = serde_json::from_str(&registry)?;
            revoked_registry[0]["revoked_at"] = json!(now.unix_timestamp());
            let revoked = router_with_dispatch(
                db.pool.clone(), true, vec![binding.clone()], store::Phase2Allowlist::default(),
                Some(Arc::new(dispatch::Registry::parse(&revoked_registry.to_string())?)),
            )?;
            let revoked_result = post_dispatch(
                revoked, "results", posts["matching_success"]["body"].clone(), true, None,
            ).await;
            assert_eq!(revoked_result.status(), StatusCode::FORBIDDEN);
            assert_eq!(to_bytes(revoked_result.into_body(), 1024).await?.as_ref(),
                br#"{"error":{"code":"ADM_SIGNER_UNTRUSTED","retryable":false}}"#);

            let linked: Option<Uuid> = sqlx::query_scalar(
                "SELECT signing_event_id FROM admin_control_legacy_mappings WHERE dispatch_ref=706",
            ).fetch_one(&db.pool).await?;
            assert_eq!(linked, Some(signing));

            let legacy_retry = post_dispatch(legacy.clone(), "stream", stream.clone(), true, None).await;
            assert_eq!(legacy_retry.status(), StatusCode::OK);
            assert_eq!(to_bytes(legacy_retry.into_body(), 1024).await?, legacy_ack);
            let duplicate = post_dispatch(app.clone(), "stream", stream.clone(), true, None).await;
            assert_eq!(duplicate.status(), StatusCode::OK);
            assert_eq!(to_bytes(duplicate.into_body(), 1024).await?, legacy_ack);
            for (field, value, code) in [
                ("index",json!(1),"ADM_PRECONDITION_FAILED"),
                ("data",json!("YWJk"),"ADM_IDEMPOTENCY_CONFLICT"),
            ] {
                let mut changed = stream.clone();
                changed["chunks"][0][field] = value;
                let rejected = post_dispatch(app.clone(), "stream", changed, true, None).await;
                assert_eq!(rejected.status(), StatusCode::CONFLICT);
                assert_eq!(to_bytes(rejected.into_body(), 1024).await?.as_ref(),
                    format!(r#"{{"error":{{"code":"{code}","retryable":false}}}}"#).as_bytes());
            }
            let complete_stream = {
                let mut tx = db.pool.begin().await?;
                let delivery = recovery::lock_dispatch(&mut tx, "staging", 706).await?;
                let now = recovery::db_now(&mut tx).await?;
                let outcome = recovery_mapping(&mut tx, &delivery, &recovery::Keys::parse(&registry)?, now).await;
                tx.commit().await?;
                outcome
            };
            let mut legacy_novel = stream.clone();
            legacy_novel["chunks"][0]["index"] = json!(2);
            let reply = post_dispatch(legacy, "stream", legacy_novel, true, None).await;
            assert_eq!(reply.status(), StatusCode::OK);
            assert_eq!(to_bytes(reply.into_body(), 1024).await?, legacy_ack);
            let mut unknown = stream;
            unknown["chunks"][0]["data"] = json!("$");
            assert_eq!(post_dispatch(app.clone(), "stream", unknown, true, None).await.status(), StatusCode::BAD_REQUEST);

            sqlx::query(
                "INSERT INTO admin_control_command_intents
                 (id,requester,operation,target,params,reason,requester_evidence,dispatched)
                 VALUES ($1,$2,'world.state.set',$3,$4,$5,'null',$1)",
            ).bind(id).bind(actor).bind(&signed["target"]).bind(&signed["params"])
                .bind(&signed["reason"]).execute(&db.pool).await?;
            let mut invalid_result = posts["matching_success"]["body"].clone();
            invalid_result["result"]["state"] = json!("open");
            invalid_result["signature"] = json!(URL_SAFE_NO_PAD.encode(result_key
                .sign(&signer::adm_x1_signing_bytes(&invalid_result)?).to_bytes()));
            let refused = post_dispatch(app.clone(), "results", invalid_result, true, None).await;
            assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
            let refused_state: (String, i64, i64) = sqlx::query_as(
                "SELECT status,
                  (SELECT count(*) FROM admin_control_results WHERE request_id=$1),
                  (SELECT count(*) FROM audit_log WHERE request_id=$1 AND action='console.command.result_refused')
                 FROM admin_control_requests WHERE request_id=$1",
            ).bind(id).fetch_one(&db.pool).await?;
            assert_eq!(refused_state, ("delivered".into(), 0, 1));

            let mut malformed_result = posts["matching_success"]["body"].clone();
            malformed_result["unknown"] = json!(true);
            assert_eq!(post_dispatch(app.clone(), "results", malformed_result, true, None).await.status(), StatusCode::BAD_REQUEST);
            let mut progress = posts["matching_success"]["body"].clone();
            for field in ["completed_at", "effective_revision", "result"] {
                progress[field] = Value::Null;
            }
            progress["status"] = json!("accepted");
            progress["signature"] = json!(URL_SAFE_NO_PAD.encode(result_key
                .sign(&signer::adm_x1_signing_bytes(&progress)?).to_bytes()));
            assert_eq!(post_dispatch(app.clone(), "results", progress, true, None).await.status(), StatusCode::CONFLICT);

            for (key, header) in [
                ("signed_rejection", Some((dispatch::HEADER, dispatch::CONTRACT))),
                ("wrong_result_digest", None),
                ("matching_success", None),
                ("matching_success", None),
            ] {
                let case = &posts[key];
                let response = post_dispatch(app.clone(), "results", case["body"].clone(), true, header).await;
                let expected = if header.is_some() { &case["response"] } else { &case["v1_response"] };
                assert_eq!(u64::from(response.status().as_u16()), expected["status"]);
                assert_eq!(serde_json::from_slice::<Value>(&to_bytes(response.into_body(), 1024).await?)?, expected["body"]);
                let terminal_count: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM admin_control_results WHERE request_id=$1",
                ).bind(id).fetch_one(&db.pool).await?;
                assert_eq!(terminal_count, i64::from(key == "matching_success"));
            }
            let mut install = json!({
                "contract":"oteryn.admin-install-confirmation.v1", "environment":"staging",
                "authority_revision":1, "admission_generation":1, "attested_at":now.format(&Rfc3339)?,
                "signer_key_id":"fixture-control", "signature":"",
            });
            install["signature"] = json!(URL_SAFE_NO_PAD.encode(control_key
                .sign(&signer::adm_x1_signing_bytes(&install)?).to_bytes()));
            assert_eq!(evidence_post(json!({"kind":"confirm_install","install":install}), true)
                .await?.status(), StatusCode::OK);
            let retry = post_dispatch(app, "results", posts["matching_success"]["body"].clone(), true, None).await;
            assert_eq!(retry.status(), StatusCode::OK);
            assert_eq!(to_bytes(retry.into_body(), 1024).await?.as_ref(), br#"{"status":"recorded"}"#);

            let replay_id = Uuid::now_v7();
            signed["request_id"] = json!(replay_id);
            signed["signature"] = json!(URL_SAFE_NO_PAD.encode(SigningKey::from_bytes(&[0x11; 32])
                .sign(&signer::adm_x1_signing_bytes(&signed)?).to_bytes()));
            let bytes = dispatch::exact_bytes(&signed)?;
            let replay_hash = dispatch::fingerprint(&bytes);
            let history = dispatch::fingerprint(&canonical::encode_wire(&upload["evidence"])?);
            let replay: i64 = sqlx::query_scalar(
                "INSERT INTO admin_control_deliveries
                 (environment,delivery_id,logical_request_id,admin_operation_id,signed_request,
                  request_fingerprint,mode,route,agent_id,owner_epoch,admission_generation,history_ref)
                 VALUES ('staging',$1,$2,$2,$3,$4,'replay_only',$5,'agent-a',10,1,$6)
                 RETURNING dispatch_ref",
            ).bind(replay_id).bind(id).bind(bytes).bind(&replay_hash).bind(route)
                .bind(&history).fetch_one(&db.pool).await?;
            sqlx::query("UPDATE admin_control_route_owners SET agent_id='agent-b',owner_epoch=11 WHERE route=$1")
                .bind(route).execute(&db.pool).await?;
            let mut statement = json!({
                "contract":"oteryn.admin-ingress-continuation.v1","dispatch_ref":replay.to_string(),
                "request_fingerprint":replay_hash,"history_ref":history,"route":route,
                "original_agent_id":"agent-a","original_owner_epoch":10,
                "publisher_agent_id":"agent-b","publishing_epoch":11,"admission_generation":1,
                "attested_at":now.format(&Rfc3339)?,"signer_key_id":"fixture-control","signature":"",
            });
            let sign = |value:&mut Value| -> Result<(), signer::Error> {
                value["signature"] = json!(URL_SAFE_NO_PAD.encode(control_key
                    .sign(&signer::adm_x1_signing_bytes(value)?).to_bytes()));
                Ok(())
            };
            sign(&mut statement)?;
            let send_continuation = |ingress| evidence_post(json!({"kind":"continue_ingress","ingress":ingress}), true);
            assert_eq!(send_continuation(statement.clone()).await?.status(), StatusCode::FORBIDDEN);
            disclosure.0.store(true, std::sync::atomic::Ordering::Relaxed);
            let mut bad_epoch = statement.clone();
            bad_epoch["publishing_epoch"] = json!(0);
            assert_eq!(send_continuation(bad_epoch).await?.status(), StatusCode::BAD_REQUEST);
            let mut wrong_history = statement.clone();
            wrong_history["history_ref"] = json!(dispatch::fingerprint(b"wrong-history"));
            sign(&mut wrong_history)?;
            assert_eq!(send_continuation(wrong_history).await?.status(), StatusCode::UNPROCESSABLE_ENTITY);
            for _ in 0..2 {
                assert_eq!(send_continuation(statement.clone()).await?.status(), StatusCode::OK);
            }
            disclosure.0.store(false, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(send_continuation(statement).await?.status(), StatusCode::FORBIDDEN);
            let mut recover_request = json!({
                "contract":"oteryn.admin-disposition-recovery.v1",
                "dispatch_ref":"706",
                "request_fingerprint":fingerprint,
                "route":route,
                "disposition_id":Uuid::now_v7(),
                "body_sha256":dispatch::fingerprint(b"staged frame"),
                "attested_at":now.format(&Rfc3339)?,
                "signer_key_id":"fixture-control",
                "signature":"",
            });
            sign(&mut recover_request)?;
            let incomplete_stream = evidence_post(json!({
                "kind":"recover_disposition","recovery":recover_request,
                "publisher_agent_id":"agent-b","publishing_epoch":11,
            }), true).await?;

            let node_fixture: Value = serde_json::from_str(include_str!(
                "fixtures/admin-control-v1/vectors/phase-2/node.drain-valid.json"
            ))?;
            let node_id = Uuid::now_v7();
            let mut node_request = node_fixture["request"].clone();
            node_request["actor"]["admin_id"] = json!(actor);
            node_request["actor"]["ip_hash"] = signed["actor"]["ip_hash"].clone();
            node_request["actor"]["session_ref"] = signed["actor"]["session_ref"].clone();
            node_request["request_id"] = json!(node_id);
            node_request["admin_operation_id"] = json!(node_id);
            node_request["nonce"] = json!(URL_SAFE_NO_PAD.encode(node_id.as_bytes()));
            node_request["signer_key_id"] = json!("fixture-platform");
            let unsigned = signer::adm_x1_signing_bytes(&node_request)?;
            let signature = SigningKey::from_bytes(&[0x11; 32]).sign(&unsigned).to_bytes();
            node_request["signature"] = json!(URL_SAFE_NO_PAD.encode(signature));
            let params_digest: [u8; 32] = Sha256::digest(b"{}").into();
            sqlx::query(
                "INSERT INTO admin_control_requests
                 (request_id,admin_operation_id,operation,operation_version,kind,target,params,params_digest,
                  dry_run,risk_class,actor,reason,approvals,issued_at,expires_at,nonce,signer_key_id,
                  canonical_envelope,signature,status,agent_id,delivered_at)
                 VALUES ($1,$1,'node.drain',1,'command',$2,$3,$4,false,'R2',$5,$6,'[]',
                         $7,$8,$9,'fixture-platform',$10,$11,'delivered','agent-a',$7)",
            ).bind(node_id).bind(&node_request["target"]).bind(&node_request["params"])
                .bind(params_digest.as_slice())
                .bind(actor).bind(&node_request["reason"])
                .bind(recovery::timestamp(node_request["issued_at"].as_str().ok_or(Error::Invalid)?)?)
                .bind(recovery::timestamp(node_request["expires_at"].as_str().ok_or(Error::Invalid)?)?)
                .bind(node_id.as_bytes().as_slice()).bind(unsigned).bind(signature.as_slice())
                .execute(&db.pool).await?;
            let node_event: Uuid = sqlx::query_scalar(deliver_sql)
                .bind(node_id.to_string()).bind(node_id).fetch_one(&db.pool).await?;
            sqlx::query(
                "INSERT INTO audit_log (action,target,actor,request_id,before,after)
                 VALUES ('admin.control.phase2.signed',$1,$2,$3,'null','null')",
            ).bind(node_id.to_string()).bind(actor).bind(node_id).execute(&db.pool).await?;
            let mut receipt = posts["matching_success"]["body"].clone();
            receipt["request_id"] = json!(node_id);
            receipt["admin_operation_id"] = json!(node_id);
            receipt["effective_revision"] = Value::Null;
            receipt["completed_at"] = json!("2026-11-05T12:00:10Z");
            receipt["result"] = node_fixture["result"].clone();
            receipt["signature"] = json!(URL_SAFE_NO_PAD.encode(result_key
                .sign(&signer::adm_x1_signing_bytes(&receipt)?).to_bytes()));
            let receipt = canonical::encode_wire(&receipt)?;
            let mut node_evidence = upload["evidence"].clone();
            node_evidence["original_request_id"] = json!(node_id);
            node_evidence["admin_operation_id"] = json!(node_id);
            node_evidence["original_request_fingerprint"] = json!(dispatch::fingerprint(&dispatch::exact_bytes(&node_request)?));
            node_evidence["intent_digest"] = json!(intent_digest(&node_request)?);
            node_evidence["receipt_kind"] = json!("agent_result");
            node_evidence["receipt_sha256"] = json!(dispatch::fingerprint(&receipt));
            let node_upload = |evidence| json!({
                "kind":"bridge_bare_delivery","delivered_event_id":node_event,
                "evidence":evidence,"receipt_base64url":URL_SAFE_NO_PAD.encode(&receipt),
            });
            let invalid = evidence_post(node_upload(node_evidence.clone()), true).await?;
            sign(&mut node_evidence)?;
            let response = evidence_post(node_upload(node_evidence.clone()), true).await?;
            assert_eq!(
                (complete_stream.is_ok(), incomplete_stream.status(), response.status(), invalid.status()),
                (true, StatusCode::UNPROCESSABLE_ENTITY, StatusCode::OK, StatusCode::FORBIDDEN),
            );
            let mapped: Value = serde_json::from_slice(&to_bytes(response.into_body(), 1024).await?)?;
            assert_eq!(mapped["route"], route);
            assert_eq!(mapped["original_agent_id"], "agent-a");
            assert_eq!(mapped["original_owner_epoch"], 10);

            let _: Uuid = sqlx::query_scalar(deliver_sql)
                .bind(id.to_string()).bind(id).fetch_one(&db.pool).await?;
            assert_eq!(evidence_post(upload, true).await?.status(), StatusCode::NOT_FOUND);
            let grants: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_control_publisher_grants")
                .fetch_one(&db.pool).await?;
            assert_eq!(grants, 0);
            let reference = recovery::reference(mapped["dispatch_ref"].as_str().ok_or(Error::Invalid)?)?;
            sqlx::query(
                "INSERT INTO admin_control_command_intents
                 (id,requester,operation,target,params,reason,requester_evidence,dispatched)
                 SELECT request_id,actor,operation,target,params,reason,'null',request_id
                 FROM admin_control_requests WHERE request_id=$1",
            ).bind(node_id).execute(&db.pool).await?;
            let node = node_request["target"]["node_id"].as_str().ok_or(Error::Invalid)?;
            sqlx::query("UPDATE admin_control_admission SET admission_generation=2,draining=false WHERE environment='staging'")
                .execute(&db.pool).await?;
            sqlx::query("INSERT INTO admin_control_node_worlds VALUES ('staging',$1,$2::text::uuid)")
                .bind(node).bind(world).execute(&db.pool).await?;
            sqlx::query(
                "INSERT INTO admin_control_agents
                (agent_id,build,catalog_digest,advertised_operations,served_worlds,served_nodes,owner_epoch)
                VALUES ('agent-b','fixture',decode(repeat('00',32),'hex'),'[]',ARRAY[$1::text],ARRAY[$2::text],11)",
            ).bind(world).bind(node).execute(&db.pool).await?;
            sqlx::query(
                "INSERT INTO admin_control_dispatch_sessions
                 VALUES ('staging','agent-b',11,'oteryn.admin-dispatch.v1',true,'fixture-successor',$1,2)",
            ).bind(successor_key.verifying_key().as_bytes().as_slice()).execute(&db.pool).await?;
            let identity = Identity::san("urn:test:agent-b")?;
            let settlement_app = router_with_dispatch(
                db.pool.clone(), true, vec![AgentBinding {
                    allowed_worlds:vec![world.into()], allowed_nodes:vec![node.into()], agent_id:"agent-b".into(),
                    identity:identity.clone(), result_key: None,
                }],
                store::Phase2Allowlist::default(),
                Some(Arc::new(dispatch::Registry::parse(&registry)?)),
            )?;
            let payload = node_upload(node_evidence);
            let historical = json!({
                "contract":"oteryn.admin-delivery-disposition.v1",
                "dispatch_ref":reference.to_string(), "disposition_id":Uuid::now_v7(),
                "request_fingerprint":mapped["request_fingerprint"], "route":route,
                "request_id":node_id, "admin_operation_id":node_id,
                "recorded_at":now.format(&Rfc3339)?, "kind":"historical_replay",
                "payload":{"evidence":payload["evidence"], "receipt_base64url": payload["receipt_base64url"]},
            });
            let frame_bytes = canonical::encode_wire(&historical)?;
            let body_hash = dispatch::fingerprint(&frame_bytes);
            let mut recovery = json!({
                "contract":"oteryn.admin-disposition-recovery.v1",
                "dispatch_ref":reference.to_string(),"request_fingerprint":mapped["request_fingerprint"],
                "route":route,"disposition_id":historical["disposition_id"], "body_sha256":body_hash,
                "attested_at":now.format(&Rfc3339)?,"signer_key_id":"fixture-control","signature":"",
            });
            sign(&mut recovery)?;
            let recover_frame = || evidence_post(json!({
                "kind":"recover_disposition", "recovery":recovery,
                "publisher_agent_id":"agent-b","publishing_epoch":11,
            }), true);
            assert_eq!(recover_frame().await?.status(), StatusCode::FORBIDDEN);
            let session = recovery::authorize_recovery_for_test(&db.pool, node_id, reference, "node.drain").await?;
            assert_eq!(recover_frame().await?.status(), StatusCode::OK);
            assert_eq!(recover_frame().await?.status(), StatusCode::FORBIDDEN);

            let mut proof = json!({
                "contract":"oteryn.admin-publication.v1","purpose":"disposition",
                "dispatch_ref":reference.to_string(),"request_fingerprint":mapped["request_fingerprint"],
                "route":route,"body_sha256":body_hash,"publisher_agent_id":"agent-b","publishing_epoch":11,
                "signature":"",
            });
            proof["signature"] = json!(URL_SAFE_NO_PAD.encode(successor_key
                .sign(&signer::adm_x1_signing_bytes(&proof)?).to_bytes()));
            let proof = URL_SAFE_NO_PAD.encode(canonical::encode_wire(&proof)?);
            let publish = || {
                let app = settlement_app.clone();
                let identity = identity.clone();
                let bytes = frame_bytes.clone();
                let proof = proof.clone();
                async move {
                    let mut request = Request::post("/internal/v1/admin-control/delivery-dispositions")
                        .header("content-type","application/json")
                        .header("oteryn-admin-publication",proof).body(Body::from(bytes))?;
                    request.extensions_mut().insert(VerifiedClient::from_verified_tls13_http11(identity));
                    request.extensions_mut().insert(crate::control::control_http::VerifiedAgent::from_verified_certificate_cn(
                        "oteryn-admin-agent/agent-b").map_err(|_| Error::Forbidden)?);
                    Ok::<_, Box<dyn std::error::Error>>(app.oneshot(request).await?)
                }
            };
            let expected_ack = canonical::encode_wire(&json!({
                "status":"recorded","disposition_id":historical["disposition_id"],
                "dispatch_ref":reference.to_string(),"body_sha256":body_hash,
            }))?;
            for _ in 0..2 {
                let response = publish().await?;
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(to_bytes(response.into_body(), 1024).await?.as_ref(), expected_ack);
            }
            let settled: (String, String, i64, Vec<u8>) = sqlx::query_as(
                "SELECT r.status,d.outcome,
                    (SELECT count(*) FROM admin_control_results WHERE request_id=r.request_id),s.acknowledgement
                 FROM admin_control_requests r
                 JOIN admin_control_deliveries d ON d.logical_request_id=r.request_id
                 JOIN admin_control_dispositions s USING (environment, dispatch_ref)
                 WHERE r.request_id=$1 AND d.dispatch_ref=$2",
            ).bind(node_id).bind(reference).fetch_one(&db.pool).await?;
            assert_eq!(settled, ("succeeded".into(), "historical_replay".into(), 1, expected_ack));
            sqlx::query("DELETE FROM web_sessions WHERE session_id=$1").bind(session).execute(&db.pool).await?;
            assert_eq!(publish().await?.status(), StatusCode::FORBIDDEN);
            assert!(sqlx::query_scalar::<_, bool>(
                "SELECT revoked_at IS NOT NULL FROM admin_control_publisher_grants WHERE dispatch_ref=$1",
            ).bind(reference).fetch_one(&db.pool).await?);
            Ok::<_, Box<dyn std::error::Error>>(())
        }.await;
        db.close().await;
        result
    }
}
