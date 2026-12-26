//! Game disposition ingress and the shared delivery settlement fence.
use super::{
    bridge, canonical, control_http::AgentBinding, dispatch, recovery, replay, retention, store,
};
use axum::{
    Json,
    body::Bytes,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use time::OffsetDateTime;
use uuid::Uuid;

pub(super) const PATH: &str = "/delivery-dispositions";
pub(super) const FULL_PATH: &str = "/internal/v1/admin-control/delivery-dispositions";
pub(super) const PUBLICATION: &str = "oteryn-admin-publication";

#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
    #[error("invalid disposition input")]
    Invalid,
    #[error("publication trust binding unavailable")]
    Untrusted,
    #[error("publication signature or body digest mismatch")]
    Signature,
    #[error("publication is not authorized")]
    Forbidden,
    #[error("dispositions are disabled")]
    Disabled,
    #[error("dispatch is not visible")]
    Hidden,
    #[error("the publisher has been superseded")]
    Superseded,
    #[error("input exceeds the disposition limit")]
    Limit,
    #[error("competing disposition or delivery outcome")]
    Conflict,
    #[error("disposition transition is not permitted")]
    Precondition,
    #[error("authority or storage temporarily unavailable")]
    Unavailable,
    #[error("disposition storage invariant failed")]
    Internal,
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        use StatusCode as S;
        let (status, code) = match self {
            Self::Invalid => (S::BAD_REQUEST, "ADM_INVALID_PARAMS"),
            Self::Untrusted => (S::FORBIDDEN, "ADM_SIGNER_UNTRUSTED"),
            Self::Signature => (S::FORBIDDEN, "ADM_BAD_SIGNATURE"),
            Self::Forbidden => (S::FORBIDDEN, "ADM_FORBIDDEN"),
            Self::Disabled => (S::NOT_FOUND, "ADM_CONTROL_MISSING"),
            Self::Hidden => (S::NOT_FOUND, "ADM_TARGET_NOT_FOUND"),
            Self::Superseded => (S::CONFLICT, "ADM_AGENT_SUPERSEDED"),
            Self::Limit => (S::PAYLOAD_TOO_LARGE, "ADM_LIMIT_EXCEEDED"),
            Self::Conflict => (S::UNPROCESSABLE_ENTITY, "ADM_IDEMPOTENCY_CONFLICT"),
            Self::Precondition => (S::UNPROCESSABLE_ENTITY, "ADM_PRECONDITION_FAILED"),
            Self::Unavailable => (S::SERVICE_UNAVAILABLE, "ADM_TARGET_UNAVAILABLE"),
            Self::Internal => (S::INTERNAL_SERVER_ERROR, "ADM_INTERNAL"),
        };
        (
            status,
            Json(json!({"error":{"code":code,"retryable":matches!(self, Self::Unavailable)}})),
        )
            .into_response()
    }
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        match error {
            sqlx::Error::Database(ref database)
                if database.code().is_some_and(|code| {
                    ["08", "40", "53", "55", "57", "58"]
                        .iter()
                        .any(|prefix| code.starts_with(prefix))
                }) =>
            {
                Self::Unavailable
            }
            sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed => {
                Self::Unavailable
            }
            _ => Self::Internal,
        }
    }
}

impl From<recovery::Error> for Error {
    fn from(error: recovery::Error) -> Self {
        match error {
            recovery::Error::Invalid | recovery::Error::UnknownOperation => Self::Invalid,
            recovery::Error::Disabled => Self::Disabled,
            recovery::Error::Superseded => Self::Superseded,
            recovery::Error::Limit => Self::Limit,
            recovery::Error::Forbidden => Self::Forbidden,
            recovery::Error::Missing => Self::Hidden,
            recovery::Error::Untrusted => Self::Untrusted,
            recovery::Error::BadSignature => Self::Signature,
            recovery::Error::Conflict => Self::Conflict,
            recovery::Error::Storage(error) => error.into(),
            recovery::Error::Fence(_) => Self::Unavailable,
        }
    }
}

fn route_valid(route: &str) -> bool {
    route == "global"
        || route
            .strip_prefix("world/")
            .is_some_and(dispatch::canonical_uuid_v7)
}

fn time_valid(text: &str) -> bool {
    use time::format_description::well_known::Rfc3339;
    text.len() == 20
        && OffsetDateTime::parse(text, &Rfc3339).is_ok_and(|parsed| {
            parsed
                .format(&Rfc3339)
                .is_ok_and(|formatted| formatted == text)
        })
}

fn encoding_valid(text: &str, encoded: usize, decoded: usize) -> bool {
    text.len() == encoded
        && URL_SAFE_NO_PAD
            .decode(text)
            .is_ok_and(|bytes| bytes.len() == decoded)
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Kind {
    BindingConflict,
    HistoricalReplay,
}

impl Kind {
    fn outcome(self) -> &'static str {
        match self {
            Self::BindingConflict => "binding_conflict",
            Self::HistoricalReplay => "historical_replay",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame {
    contract: String,
    disposition_id: String,
    dispatch_ref: String,
    request_fingerprint: String,
    request_id: String,
    admin_operation_id: String,
    route: String,
    kind: Kind,
    recorded_at: String,
    payload: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoricalReplay {
    evidence: Evidence,
    receipt_base64url: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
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
    signer_key_id: String,
    signature: String,
}

impl HistoricalReplay {
    fn validate(&self) -> Result<(), Error> {
        let evidence = &self.evidence;
        if self.receipt_base64url.len() > 699_051 {
            return Err(Error::Limit);
        }
        if evidence.contract != "oteryn.admin-legacy-receipt-evidence.v1"
            || !matches!(
                evidence.issuer.as_str(),
                "platform/test" | "platform/pre-production" | "platform/staging"
            )
            || !route_valid(&evidence.route)
            || !dispatch::canonical_uuid_v7(&evidence.original_request_id)
            || !dispatch::canonical_uuid_v7(&evidence.admin_operation_id)
            || !encoding_valid(&evidence.original_request_fingerprint, 43, 32)
            || !encoding_valid(&evidence.intent_digest, 43, 32)
            || !dispatch::valid_id(&evidence.original_agent_id)
            || !(1..=dispatch::MAX_EPOCH).contains(&evidence.original_owner_epoch)
            || !matches!(
                evidence.receipt_kind.as_str(),
                "agent_result" | "node_receipt"
            )
            || !encoding_valid(&evidence.receipt_sha256, 43, 32)
            || !time_valid(&evidence.attested_at)
            || !dispatch::valid_id(&evidence.signer_key_id)
            || !encoding_valid(&evidence.signature, 86, 64)
        {
            return Err(Error::Invalid);
        }
        let receipt = URL_SAFE_NO_PAD
            .decode(&self.receipt_base64url)
            .map_err(|_| Error::Invalid)?;
        if receipt.len() > 512 * 1024 {
            return Err(Error::Limit);
        }
        decode(&receipt)?;
        Ok(())
    }
}

fn decode(bytes: &[u8]) -> Result<Value, Error> {
    let canonical::Json(value) = serde_json::from_slice(bytes).map_err(|_| Error::Invalid)?;
    if !value.is_object() || canonical::encode_wire(&value).map_err(|_| Error::Invalid)? != bytes {
        return Err(Error::Invalid);
    }
    Ok(value)
}

impl Frame {
    fn parse(value: &Value) -> Result<Self, Error> {
        let frame: Self = serde_json::from_value(value.clone()).map_err(|_| Error::Invalid)?;
        if frame.contract != "oteryn.admin-delivery-disposition.v1"
            || !dispatch::canonical_uuid_v7(&frame.disposition_id)
            || !dispatch::canonical_uuid_v7(&frame.request_id)
            || !dispatch::canonical_uuid_v7(&frame.admin_operation_id)
            || !frame
                .dispatch_ref
                .parse::<i64>()
                .is_ok_and(|r| r > 0 && r.to_string() == frame.dispatch_ref)
            || !encoding_valid(&frame.request_fingerprint, 43, 32)
            || !route_valid(&frame.route)
            || !time_valid(&frame.recorded_at)
        {
            return Err(Error::Invalid);
        }
        match frame.kind {
            Kind::BindingConflict => {
                if frame.payload != json!({"code":"ADM_IDEMPOTENCY_CONFLICT"}) {
                    return Err(Error::Invalid);
                }
            }
            Kind::HistoricalReplay => {
                serde_json::from_value::<HistoricalReplay>(frame.payload.clone())
                    .map_err(|_| Error::Invalid)?
                    .validate()?
            }
        }
        Ok(frame)
    }

    fn ack(&self, bytes: &[u8]) -> Value {
        json!({
            "body_sha256": dispatch::fingerprint(bytes),
            "dispatch_ref": self.dispatch_ref,
            "disposition_id": self.disposition_id,
            "status": "recorded",
        })
    }
}

#[derive(sqlx::FromRow)]
struct AcceptedDisposition {
    disposition_id: Uuid,
    frame: Vec<u8>,
    acknowledgement: Option<Vec<u8>>,
    accepted_at: OffsetDateTime,
}

pub(super) struct Submission<'a> {
    body: Value,
    bytes: &'a [u8],
    frame: Frame,
    reference: i64,
    proof: dispatch::Publication,
    proof_bytes: Vec<u8>,
}

impl<'a> Submission<'a> {
    pub(super) fn parse(headers: &HeaderMap, bytes: &'a [u8]) -> Result<Self, Error> {
        let mut headers = headers.get_all(PUBLICATION).iter();
        let header = headers.next().ok_or(Error::Invalid)?;
        if header.len() > 2048 {
            return Err(Error::Limit);
        }
        if headers.next().is_some() {
            return Err(Error::Invalid);
        }
        let (reference, proof) =
            dispatch::Publication::parse(header.as_bytes(), "disposition").ok_or(Error::Invalid)?;
        let body = decode(bytes)?;
        let frame = Frame::parse(&body)?;
        let proof_bytes = URL_SAFE_NO_PAD
            .decode(header.as_bytes())
            .map_err(|_| Error::Invalid)?;
        Ok(Self {
            body,
            bytes,
            frame,
            reference,
            proof,
            proof_bytes,
        })
    }

    fn check_binding(
        &self,
        row: &dispatch::Delivery,
        request: &store::Request,
    ) -> Result<(), Error> {
        let signed_request = row.signed_request.as_deref().ok_or(Error::Conflict)?;
        let fingerprint = dispatch::fingerprint(signed_request);
        if row.request_fingerprint != fingerprint
            || row.admin_operation_id != request.admin_operation_id
        {
            return Err(Error::Internal);
        }
        if row.mode == "execute" {
            let expected =
                dispatch::signed_request(&request.canonical_envelope, &request.signature)
                    .and_then(|request| dispatch::exact_bytes(&request))
                    .map_err(|_| Error::Internal)?;
            if signed_request != expected || row.delivery_id != request.request_id {
                return Err(Error::Internal);
            }
        }
        if self.frame.dispatch_ref != row.dispatch_ref.to_string()
            || self.frame.request_fingerprint != fingerprint
            || self.proof.request_fingerprint != fingerprint
            || self.frame.request_id != row.delivery_id.to_string()
            || self.frame.admin_operation_id != row.admin_operation_id.to_string()
            || self.frame.route != row.route
            || self.proof.route != row.route
        {
            return Err(Error::Conflict);
        }
        Ok(())
    }

    /// Store an authenticated, dispatch-bound submission under the locked delivery.
    /// Callers must validate publication and any applicable evidence/grants first.
    pub(super) async fn record(
        &self,
        tx: &mut PgConnection,
        row: &dispatch::Delivery,
        matching_bare_terminal: bool,
        now: OffsetDateTime,
    ) -> Result<Vec<u8>, Error> {
        let id = Uuid::parse_str(&self.frame.disposition_id).map_err(|_| Error::Internal)?;
        let ack =
            canonical::encode_wire(&self.frame.ack(self.bytes)).map_err(|_| Error::Internal)?;
        let existing: Option<AcceptedDisposition> = sqlx::query_as(
            "SELECT disposition_id, frame, acknowledgement, accepted_at FROM admin_control_dispositions
             WHERE environment=$1 AND dispatch_ref=$2 FOR UPDATE",
        )
        .bind(&row.environment)
        .bind(row.dispatch_ref)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(existing) = existing {
            if existing.disposition_id != id
                || existing.frame != self.bytes
                || !retention::payload_is_live(existing.accepted_at, now)
            {
                return Err(Error::Conflict);
            }
            return if matching_bare_terminal
                || row.outcome.as_deref() == Some(self.frame.kind.outcome())
            {
                Ok(existing.acknowledgement.unwrap_or(ack))
            } else {
                Err(Error::Internal)
            };
        }
        if row.outcome.is_some() && !matching_bare_terminal {
            return Err(Error::Conflict);
        }
        let inserted = sqlx::query(
            "INSERT INTO admin_control_dispositions (environment, dispatch_ref, disposition_id, frame, publication_proof, acknowledgement, accepted_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING"
        ).bind(&row.environment).bind(row.dispatch_ref).bind(id).bind(self.bytes).bind(&self.proof_bytes).bind(&ack).bind(now)
            .execute(&mut *tx).await?.rows_affected();
        if inserted != 1 {
            return Err(Error::Conflict);
        }
        if !matching_bare_terminal {
            claim_outcome(tx, row, self.frame.kind.outcome()).await?;
        }
        Ok(ack)
    }
}

pub(super) async fn post(
    pool: &PgPool,
    binding: &AgentBinding,
    registry: Option<&dispatch::Registry>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, Error> {
    let registry = registry.ok_or(Error::Disabled)?;
    let submission = Submission::parse(&headers, &bytes)?;
    let mut tx = pool.begin().await?;
    crate::rbac::mutation_budget(&mut tx).await?;
    store::ownership_lock(&mut tx, true)
        .await
        .map_err(|error| match error {
            store::Error::Storage(error) => Error::from(error),
            _ => Error::Internal,
        })?;
    dispatch::ingress_lock(&mut tx, true).await?;
    let state = dispatch::admission(&mut tx)
        .await?
        .ok_or(Error::Unavailable)?;
    let candidate = dispatch::delivery(&mut *tx, &state.environment, submission.reference)
        .await?
        .ok_or(Error::Hidden)?;

    dispatch::lock_request(&mut tx, candidate.logical_request_id).await?;
    let request: store::Request =
        sqlx::query_as("SELECT * FROM admin_control_requests WHERE request_id=$1 FOR UPDATE")
            .bind(candidate.logical_request_id)
            .fetch_one(&mut *tx)
            .await?;
    let row = dispatch::lock_delivery(&mut tx, &state.environment, submission.reference)
        .await?
        .filter(|row| row.logical_request_id == request.request_id)
        .ok_or(Error::Hidden)?;
    let owner = dispatch::route_owner(&mut *tx, &row.environment, &row.route)
        .await?
        .ok_or(Error::Unavailable)?;
    let assigned = row.agent_id == binding.agent_id;
    let current = owner.agent_id == binding.agent_id;
    if !assigned && !current {
        return Err(Error::Hidden);
    }
    if !current || owner.owner_epoch > submission.proof.publishing_epoch {
        return Err(Error::Superseded);
    }
    if submission.proof.publisher_agent_id != binding.agent_id
        || !binding.allows_target(&request.target.0)
        || owner.owner_epoch != submission.proof.publishing_epoch
        || owner.owner_epoch < row.owner_epoch
    {
        return Err(Error::Forbidden);
    }
    let original = assigned && owner.owner_epoch == row.owner_epoch;
    if original && row.admission_generation != Some(state.admission_generation) {
        return Err(Error::Forbidden);
    }
    let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *tx)
        .await?;
    if retention::live_mapping_payload(&row, now).is_none() {
        return Err(Error::Conflict);
    }
    let (key_id, key, _) = registry
        .current_result(
            &row.environment,
            &binding.agent_id,
            owner.owner_epoch,
            now.unix_timestamp(),
        )
        .ok_or(Error::Untrusted)?;
    let valid_session: bool = sqlx::query_scalar(
        "SELECT EXISTS (
           SELECT 1 FROM admin_control_dispatch_sessions s
           JOIN admin_control_agents a ON a.agent_id=s.agent_id AND a.owner_epoch=s.session_epoch
           JOIN admin_control_admission d ON d.environment=s.environment
           WHERE s.environment=$1 AND s.agent_id=$2 AND s.session_epoch=$3 AND s.version=$4
             AND s.enabled AND s.result_key_id=$5 AND s.result_public_key=$6
             AND s.admission_generation=d.admission_generation AND d.activation_confirmed AND NOT d.draining
             AND a.served_worlds <@ $7 AND a.served_nodes <@ $8
             AND ($9::text IS NULL OR $9=ANY(a.served_worlds))
             AND ($10::text IS NULL OR $10=ANY(a.served_nodes)
                  OR (cardinality(a.served_nodes)=0 AND $9::text IS NOT NULL))
             AND (($9 IS NULL AND $10 IS NULL AND $11='global')
                   OR ($11='world/' || coalesce($9,substring($11 from 7))
                       AND substring($11 from 7)=ANY(a.served_worlds)))
             AND ($10::text IS NULL OR EXISTS (
               SELECT 1 FROM admin_control_node_worlds n
               WHERE n.environment=s.environment AND n.node_id=$10 AND $11='world/' || n.world_id)))"
    ).bind(&row.environment).bind(&binding.agent_id).bind(owner.owner_epoch).bind(dispatch::CONTRACT)
        .bind(key_id).bind(key.as_bytes().as_slice()).bind(&binding.allowed_worlds).bind(&binding.allowed_nodes)
        .bind(&request.target.world_id).bind(&request.target.node_id).bind(&row.route).fetch_one(&mut *tx).await?;
    if !valid_session
        || (row.mode == "execute" && request.agent_id.as_deref() != Some(&row.agent_id))
    {
        return Err(Error::Forbidden);
    }
    if !submission.proof.verify(key, &submission.body) {
        return Err(Error::Signature);
    }
    submission.check_binding(&row, &request)?;
    if !original {
        let publisher = recovery::FramePublisher {
            disposition_id: submission
                .frame
                .disposition_id
                .parse()
                .map_err(|_| Error::Invalid)?,
            body_sha256: &dispatch::fingerprint(submission.bytes),
            agent_id: &binding.agent_id,
            epoch: owner.owner_epoch,
        };
        if !recovery::current_publisher_grant(pool, &mut tx, &row, &publisher, registry).await? {
            return Err(Error::Forbidden);
        }
    }
    let terminal: Option<Value> = sqlx::query_scalar(
        "SELECT payload FROM admin_control_results WHERE request_id=$1
         AND status NOT IN ('accepted', 'in_progress') ORDER BY received_at DESC LIMIT 1",
    )
    .bind(request.request_id)
    .fetch_optional(&mut *tx)
    .await?;
    let mut recovered_result = None;
    let matching_bare_terminal = match (submission.frame.kind, row.mode.as_str()) {
        (Kind::BindingConflict, "execute") if row.admission_generation.is_some() => {
            if terminal.is_some() {
                return Err(Error::Conflict);
            }
            false
        }
        (Kind::HistoricalReplay, "execute") if row.admission_generation.is_none() => {
            let mapping = bridge::lock_mapping(&mut tx, request.request_id)
                .await?
                .ok_or(Error::Forbidden)?;
            mapping.revalidate_evidence(registry, now)?;
            if mapping.dispatch_ref != row.dispatch_ref
                || !mapping.binds_frame(&submission.frame.payload)
            {
                return Err(Error::Conflict);
            }
            if let Some(existing) = &terminal {
                if !matches!(
                    row.outcome.as_deref(),
                    Some("ordinary_result" | "historical_replay")
                ) || !mapping.matches(&request, existing)?
                {
                    return Err(Error::Conflict);
                }
            } else if row.outcome.is_none() {
                recovered_result = Some(mapping.historical_result(&request)?);
            }
            row.outcome.as_deref() == Some("ordinary_result") && terminal.is_some()
        }
        (Kind::HistoricalReplay, "replay_only") => {
            let bundle = replay::live_bundle(pool, &mut tx, registry, &row)
                .await?
                .ok_or(Error::Forbidden)?;
            let bundle: Value = serde_json::from_slice(&bundle).map_err(|_| Error::Internal)?;
            if bundle["history"]["evidence"] != submission.frame.payload["evidence"]
                || bundle["history"]["receipt_base64url"]
                    != submission.frame.payload["receipt_base64url"]
            {
                return Err(Error::Conflict);
            }
            false
        }
        _ => return Err(Error::Forbidden),
    };
    if request.status == store::Status::Queued {
        return Err(Error::Precondition);
    }
    let bytes = submission
        .record(&mut tx, &row, matching_bare_terminal, now)
        .await?;
    if let Some(result) = recovered_result {
        store::project_namelock(
            &mut tx,
            &request,
            result.status,
            &result.payload["result"],
            result.game_ledger_id.as_deref(),
        )
        .await
        .map_err(recovery::Error::from)?;
        store::Store::write_result(&mut tx, &request, &result, row.owner_epoch)
            .await
            .map_err(|error| match error {
                // Sending the same receipt again cannot settle it.
                store::Error::InvalidInput => Error::Invalid,
                error => recovery::Error::from(error).into(),
            })?;
    } else if submission.frame.kind == Kind::HistoricalReplay {
        store::project_retained_namelock(&mut tx, &request)
            .await
            .map_err(recovery::Error::from)?;
    }
    tx.commit().await?;
    Ok(([(header::CONTENT_TYPE, "application/json")], bytes).into_response())
}

async fn claim_outcome(
    tx: &mut PgConnection,
    row: &dispatch::Delivery,
    outcome: &str,
) -> Result<(), Error> {
    let changed = sqlx::query(
        "UPDATE admin_control_deliveries SET outcome=$3
         WHERE environment=$1 AND dispatch_ref=$2 AND outcome IS NULL",
    )
    .bind(&row.environment)
    .bind(row.dispatch_ref)
    .bind(outcome)
    .execute(tx)
    .await?
    .rows_affected();
    if changed != 1 {
        return Err(Error::Conflict);
    }
    Ok(())
}

/// The caller holds the original work and delivery locks and has validated the
/// signed frame. Evidence comes from the trusted bridge, never the result POST.
pub(super) async fn guard_bare_result(
    tx: &mut PgConnection,
    row: &dispatch::Delivery,
    request: &store::Request,
    epoch: i64,
    status: store::Status,
    payload: &Value,
    duplicate: bool,
) -> Result<(), store::Error> {
    if row.admin_operation_id != request.admin_operation_id
        || request.agent_id.as_deref() != Some(row.agent_id.as_str())
        || row.owner_epoch != epoch
        || matches!(status, store::Status::Accepted | store::Status::InProgress)
        || row
            .outcome
            .as_deref()
            .is_some_and(|outcome| outcome != "ordinary_result")
    {
        return Err(store::Error::IllegalTransition);
    }
    if !duplicate {
        let confirmed: bool = sqlx::query_scalar(
            "SELECT activation_confirmed FROM admin_control_admission WHERE environment=$1",
        )
        .bind(&row.environment)
        .fetch_one(&mut *tx)
        .await?;
        if confirmed {
            return Err(store::Error::IllegalTransition);
        }
    }
    let evidence: Option<(Vec<u8>, String, Option<Value>)> = sqlx::query_as(
        "SELECT receipt, receipt_sha256, node_result FROM admin_control_bare_receipts
         WHERE environment=$1 AND dispatch_ref=$2
           AND recorded_at > clock_timestamp()-interval '720 hours'
           AND substring(receipt FOR 1) <> decode('00','hex') FOR SHARE",
    )
    .bind(&row.environment)
    .bind(row.dispatch_ref)
    .fetch_optional(&mut *tx)
    .await?;
    let (receipt, hash, node_result) = evidence.ok_or(store::Error::Conflict)?;
    let expected_request =
        dispatch::signed_request(&request.canonical_envelope, &request.signature)
            .and_then(|request| dispatch::exact_bytes(&request))
            .map_err(|_| store::Error::Conflict)?;
    if row.signed_request.as_deref() != Some(expected_request.as_slice())
        || dispatch::fingerprint(&expected_request) != row.request_fingerprint
        || dispatch::fingerprint(&receipt) != hash
    {
        return Err(store::Error::Conflict);
    }
    let matches = if let Some(node_result) = node_result {
        // The bridge binds these fields using the original request and receipt.
        const BOUND: [&str; 9] = [
            "request_id",
            "admin_operation_id",
            "status",
            "error",
            "game_ledger_id",
            "completed_at",
            "effective_revision",
            "dry_run_preview",
            "result",
        ];
        BOUND.iter().all(|field| {
            node_result
                .get(field)
                .is_some_and(|expected| payload.get(field) == Some(expected))
        })
    } else {
        canonical::encode_wire(payload).is_ok_and(|bytes| bytes == receipt)
    };
    if !matches {
        return Err(store::Error::Conflict);
    }
    if duplicate {
        return Ok(());
    }
    let terminal: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM admin_control_results WHERE request_id=$1
         AND status NOT IN ('accepted', 'in_progress'))",
    )
    .bind(request.request_id)
    .fetch_one(tx)
    .await?;
    if row.outcome.is_some() || terminal {
        return Err(store::Error::Conflict);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;

    #[test]
    fn disposition_endpoint_pinned_frames_and_ack() -> Result<(), Box<dyn std::error::Error>> {
        let fixtures: Value =
            serde_json::from_str(include_str!("fixtures/delivery-dispositions-v1/wire.json"))?;
        for (reference, hash) in [
            ("701", "jzw1z8XtGDTUV7ge5OnbL4W7rQxUkIaf89vPkpIKQAM"),
            ("704", "jzBj70k_ka9_FC1saqkgqwgjFhvJ_LGMuN-IQOY2UXw"),
            ("705", "5ibgVLHBPVkl-Y8hOiHXbAj3N5pFPowmcbAKUCHu92M"),
        ] {
            let vector = &fixtures[reference];
            let body = &vector["frame"];
            let bytes = canonical::encode_wire(body)?;
            assert_eq!(dispatch::fingerprint(&bytes), hash);
            assert_eq!(
                dispatch::fingerprint(&canonical::encode_wire(&vector["request"])?),
                body["request_fingerprint"],
            );
            for proof in vector["publication"].as_array().ok_or(Error::Invalid)? {
                let mut headers = HeaderMap::new();
                headers.insert(
                    PUBLICATION,
                    proof["header_base64url"]
                        .as_str()
                        .ok_or(Error::Invalid)?
                        .parse()?,
                );
                let submission = Submission::parse(&headers, &bytes)?;
                let seed = if submission.proof.publisher_agent_id == "agent-a" {
                    0x22
                } else {
                    0x33
                };
                let key = SigningKey::from_bytes(&[seed; 32]).verifying_key();
                assert!(submission.proof.verify(&key, &submission.body));
                assert_eq!(
                    submission.proof_bytes,
                    canonical::encode_wire(&proof["proof"])?
                );
                if reference == "701" {
                    assert_eq!(
                        canonical::encode_wire(&submission.frame.ack(&bytes))?,
                        br#"{"body_sha256":"jzw1z8XtGDTUV7ge5OnbL4W7rQxUkIaf89vPkpIKQAM","dispatch_ref":"701","disposition_id":"019a5620-0000-7000-8000-000000000061","status":"recorded"}"#,
                    );
                }
            }
        }
        for reference in ["702", "703"] {
            assert!(matches!(
                Frame::parse(&fixtures[reference]["frame"]),
                Err(Error::Invalid)
            ));
        }
        let changed = &fixtures["701"]["changed_bytes"];
        let mut headers = HeaderMap::new();
        headers.insert(
            PUBLICATION,
            changed["header_base64url"]
                .as_str()
                .ok_or(Error::Invalid)?
                .parse()?,
        );
        let bytes = canonical::encode_wire(&changed["frame"])?;
        let submission = Submission::parse(&headers, &bytes)?;
        assert_eq!(
            dispatch::fingerprint(&bytes),
            "b8Y0AOHOBXuley0djpNNd-rTI2vbUa6Tu830BkIJFJU"
        );
        assert!(submission.proof.verify(
            &SigningKey::from_bytes(&[0x22; 32]).verifying_key(),
            &submission.body
        ));
        Ok(())
    }
}
