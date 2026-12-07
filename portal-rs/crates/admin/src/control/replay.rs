//! Read-only replay issuance and disclosure under the delivery ownership fence.
use super::{canonical, catalog, commands, dispatch, recovery, result_schema, signer, store};
use crate::{
    audit,
    rbac::{self, CheckContext, Permission, SessionProof},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use oteryn_identity::{credentials, mfa::Mfa};
use recovery::{Error, db_now, decoded, fresh, lock_dispatch, shared_fences, timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use std::sync::LazyLock;
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

pub(super) const HEADER: &str = "oteryn-admin-replay-dispatch";
const MAX_RECEIPT: usize = 512 * 1024;

fn bytes(value: &impl Serialize) -> Result<Vec<u8>, Error> {
    canonical::encode_wire(value).map_err(|_| Error::Invalid)
}

// Oteryn/Oteryn-Game b0dc1d21ab2adcbeca413c89e8349f996c3922c1
// crates/admin/contracts/src/effect.rs:5-33 defines these two JCS tuples.
pub(super) fn effect_command_digest(request: &Value) -> Result<String, Error> {
    let mut params = request["params"]
        .as_object()
        .cloned()
        .ok_or(Error::Invalid)?;
    let expected_preview = params.remove("preview_digest");
    let intent = dispatch::fingerprint(&bytes(&(
        "oteryn.adm-effect-intent.v1",
        &request["operation"],
        &request["operation_version"],
        &request["actor"]["admin_id"],
        &request["actor"]["permission"],
        &request["reason"],
        &request["risk_class"],
        &request["target"],
        params,
    ))?);
    Ok(dispatch::fingerprint(&bytes(&(
        "oteryn.adm-effect-command.v1",
        intent,
        &request["dry_run"],
        expected_preview,
    ))?))
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ReceiptKind {
    AgentResult,
    NodeReceipt,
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
    receipt_kind: ReceiptKind,
    receipt_sha256: String,
    attested_at: String,
    signer_key_id: String,
    signature: String,
}

impl Evidence {
    fn validate(&self, env: &str) -> Result<Uuid, Error> {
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
        decoded::<32>(&self.original_request_fingerprint)?;
        decoded::<32>(&self.intent_digest)?;
        decoded::<32>(&self.receipt_sha256)?;
        decoded::<64>(&self.signature)?;
        timestamp(&self.attested_at)?;
        if self.issuer != format!("platform/{env}") {
            return Err(Error::Forbidden);
        }
        self.original_request_id.parse().map_err(|_| Error::Invalid)
    }

    fn verify(
        &self,
        keys: &dispatch::Registry,
        env: &str,
        now: OffsetDateTime,
    ) -> Result<(), Error> {
        let attested = timestamp(&self.attested_at)?;
        let key = keys
            .historical_control(
                env,
                &self.signer_key_id,
                attested.unix_timestamp(),
                now.unix_timestamp(),
            )
            .ok_or(Error::Untrusted)?;
        let signature = ed25519_dalek::Signature::from_bytes(&decoded(&self.signature)?);
        key.verify_strict(
            &signer::adm_x1_signing_bytes(self).map_err(|_| Error::Invalid)?,
            &signature,
        )
        .map_err(|_| Error::BadSignature)
    }
}

async fn original(
    tx: &mut Transaction<'_, Postgres>,
    env: &str,
    id: Uuid,
    evidence: &Evidence,
) -> Result<(store::Request, Value), Error> {
    dispatch::lock_request(tx, id).await?;
    let work: store::Request =
        sqlx::query_as("SELECT * FROM admin_control_requests WHERE request_id=$1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(Error::Missing)?;
    let assigned: Option<dispatch::Delivery> = sqlx::query_as(
        "SELECT * FROM admin_control_deliveries
         WHERE environment=$1 AND delivery_id=$2 AND logical_request_id=$2 AND mode='execute'
         FOR UPDATE",
    )
    .bind(env)
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    let request = dispatch::signed_request(&work.canonical_envelope, &work.signature)?;
    let exact = dispatch::exact_bytes(&request)?;
    let (agent, epoch, route) = if let Some(assignment) = assigned {
        let now = db_now(tx).await?;
        let retained =
            super::retention::live_mapping_payload(&assignment, now).ok_or(Error::Missing)?;
        if retained != exact
            || assignment.admin_operation_id != work.admin_operation_id
            || assignment.request_fingerprint != dispatch::fingerprint(&exact)
        {
            return Err(Error::Conflict);
        }
        (
            assignment.agent_id,
            assignment.owner_epoch,
            assignment.route,
        )
    } else {
        let bare = recovery::issuance::lookup_bare(tx, env, id, true).await?;
        let route = work
            .target
            .world_id
            .as_ref()
            .map_or_else(|| "global".into(), |world| format!("world/{world}"));
        (bare.original_agent, bare.original_epoch, route)
    };
    if !dispatch::eligible_envelope(&work, &request)
        || request["params"] != work.params
        || signer::adm_x1_signing_bytes(&request).map_err(|_| Error::Conflict)?
            != work.canonical_envelope
        || evidence.original_agent_id != agent
        || evidence.original_owner_epoch != epoch
        || evidence.route != route
        || evidence.admin_operation_id != work.admin_operation_id.to_string()
        || evidence.original_request_fingerprint != dispatch::fingerprint(&exact)
        || evidence.intent_digest != effect_command_digest(&request)?
    {
        return Err(Error::Conflict);
    }
    Ok((work, request))
}

pub(super) static NODE_SCHEMA: LazyLock<Option<jsonschema::Validator>> = LazyLock::new(|| {
    let schema: Value =
        serde_json::from_str(include_str!("fixtures/replay/node-admin.reply.schema.json")).ok()?;
    jsonschema::validator_for(&schema).ok()
});

fn validate_receipt(
    keys: &dispatch::Registry,
    env: &str,
    evidence: &Evidence,
    original: &store::Request,
    receipt: &[u8],
    now: OffsetDateTime,
) -> Result<(), Error> {
    if receipt.len() > MAX_RECEIPT {
        return Err(Error::Limit);
    }
    if !canonical::valid_object(receipt, 32) {
        return Err(Error::Invalid);
    }
    let value: Value = serde_json::from_slice(receipt).map_err(|_| Error::Invalid)?;
    if bytes(&value)? != receipt {
        return Err(Error::Invalid);
    }
    if evidence.receipt_sha256 != dispatch::fingerprint(receipt) {
        return Err(Error::BadSignature);
    }
    let completed = OffsetDateTime::parse(
        value["completed_at"].as_str().ok_or(Error::Invalid)?,
        &Rfc3339,
    )
    .map_err(|_| Error::Invalid)?;
    if !result_schema::completed_after_issuance(original, completed)
        || completed > timestamp(&evidence.attested_at)?
        || completed > now
    {
        return Err(Error::Conflict);
    }
    match evidence.receipt_kind {
        ReceiptKind::AgentResult => {
            let result: signer::ResultEnvelope =
                serde_json::from_value(value.clone()).map_err(|_| Error::Invalid)?;
            if matches!(
                result.status,
                signer::Status::Accepted | signer::Status::InProgress
            ) || result.agent_id != evidence.original_agent_id
                || !result_schema::valid_operation_receipt(original, &result, &value, now)
            {
                return Err(Error::Conflict);
            }
            let key = keys
                .historical_result(
                    env,
                    &result.agent_id,
                    evidence.original_owner_epoch,
                    completed.unix_timestamp(),
                    now.unix_timestamp(),
                )
                .ok_or(Error::Untrusted)?;
            let signature = ed25519_dalek::Signature::from_bytes(&decoded(&result.signature)?);
            key.verify_strict(
                &signer::adm_x1_signing_bytes(&value).map_err(|_| Error::Invalid)?,
                &signature,
            )
            .map_err(|_| Error::BadSignature)?;
        }
        ReceiptKind::NodeReceipt => {
            if !NODE_SCHEMA.as_ref().is_some_and(|schema| {
                schema.is_valid(&json!({"outcome":"completed", "receipt":value}))
            }) {
                return Err(Error::Invalid);
            }
            let outcome = &value["result"];
            if value["request_id"] != original.request_id.to_string()
                || value["operation_id"] != original.admin_operation_id.to_string()
                || !value["ledger_id"]
                    .as_str()
                    .is_some_and(dispatch::canonical_uuid_v7)
                || original.dry_run
                    != value
                        .get("preview")
                        .is_some_and(|preview| !preview.is_null())
                || outcome["operation"] != original.operation
                || !result_schema::valid_operation_result(
                    &original.operation,
                    original.operation_version,
                    &original.params,
                    &outcome["result"],
                )
                || !result_schema::matches_detail_target(
                    &original.operation,
                    &original.target.0,
                    &outcome["result"],
                )
            {
                return Err(Error::Conflict);
            }
        }
    }
    Ok(())
}

pub(super) async fn attest(
    pool: &PgPool,
    keys: &recovery::Keys,
    env: &str,
    evidence: &Evidence,
    receipt: &str,
) -> Result<(), Error> {
    let id = evidence.validate(env)?;
    if receipt.len() > (MAX_RECEIPT * 4).div_ceil(3) {
        return Err(Error::Limit);
    }
    let receipt = URL_SAFE_NO_PAD
        .decode(receipt)
        .map_err(|_| Error::Invalid)?;
    let exact = bytes(evidence)?;
    let hash = dispatch::fingerprint(&exact);
    let mut tx = pool.begin().await?;
    shared_fences(&mut tx).await?;
    let (work, _) = original(&mut tx, env, id, evidence).await?;
    operation(&work)?;
    let now = db_now(&mut tx).await?;
    evidence.verify(&keys.1, env, now)?;
    validate_receipt(&keys.1, env, evidence, &work, &receipt, now)?;
    if let Some(saved) = history(&mut tx, env, &hash).await? {
        if !saved.live(now) {
            return Err(Error::Missing);
        }
        return if saved.evidence == exact
            && saved.receipt == receipt
            && saved.original_request_id == id
        {
            Ok(())
        } else {
            Err(Error::Conflict)
        };
    }
    if !fresh(now, timestamp(&evidence.attested_at)?) {
        return Err(Error::Invalid);
    }
    sqlx::query(
        "INSERT INTO admin_control_replay_evidence
         (environment,history_ref,original_request_id,receipt_sha256,evidence,receipt,recorded_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7)",
    )
    .bind(env)
    .bind(hash)
    .bind(id)
    .bind(&evidence.receipt_sha256)
    .bind(exact)
    .bind(receipt)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct History {
    original_request_id: Uuid,
    receipt_sha256: String,
    evidence: Vec<u8>,
    receipt: Vec<u8>,
    recorded_at: OffsetDateTime,
}

async fn history(
    tx: &mut Transaction<'_, Postgres>,
    env: &str,
    hash: &str,
) -> Result<Option<History>, Error> {
    Ok(sqlx::query_as(
        "SELECT * FROM admin_control_replay_evidence WHERE environment=$1 AND history_ref=$2",
    )
    .bind(env)
    .bind(hash)
    .fetch_optional(&mut **tx)
    .await?)
}

impl History {
    fn live(&self, now: OffsetDateTime) -> bool {
        (self.recorded_at..self.recorded_at + Duration::days(30)).contains(&now)
            && !super::retention::compacted(&self.receipt)
    }

    fn evidence(&self, env: &str, hash: &str) -> Result<Evidence, Error> {
        let evidence: Evidence =
            serde_json::from_slice(&self.evidence).map_err(|_| Error::Conflict)?;
        if evidence.validate(env)? != self.original_request_id
            || evidence.receipt_sha256 != self.receipt_sha256
            || dispatch::fingerprint(&self.evidence) != hash
            || dispatch::fingerprint(&self.receipt) != self.receipt_sha256
        {
            return Err(Error::Conflict);
        }
        Ok(evidence)
    }
}

fn operation(work: &store::Request) -> Result<&'static catalog::GameOperation, Error> {
    let op = catalog::GAME_OPERATIONS
        .iter()
        .find(|op| op.name == work.operation && op.kind == signer::Kind::Command)
        .filter(|_| {
            work.operation_version == catalog::PHASE2_VERSION && work.kind == store::Kind::Command
        })
        .ok_or(Error::UnknownOperation)?;
    if !result_schema::valid_phase2_params(op.name, &work.params) {
        return Err(Error::Invalid);
    }
    Ok(op)
}

fn scope(op: &catalog::GameOperation, target: &store::Target) -> Result<Vec<Permission>, Error> {
    let mut scopes = commands::required_permissions(op).map_err(|_| Error::Forbidden)?;
    scopes.push(Permission::GameOpsRead);
    if target.world_id.is_some() {
        scopes.push(Permission::GameWorldRead);
    }
    if target.node_id.is_some() {
        scopes.push(Permission::GameNodeRead);
    }
    if target.character_id.is_some() {
        scopes.push(Permission::GamePlayerRead);
    }
    if target.account_ref.is_some() || op.name.starts_with("sanction.") {
        scopes.push(Permission::GameSanctionRead);
    }
    scopes.sort_unstable_by_key(|permission| permission.as_str());
    scopes.dedup();
    Ok(scopes)
}

fn authority_error(error: rbac::Error) -> Error {
    match error {
        rbac::Error::Storage(error) => Error::Storage(error),
        _ => Error::Forbidden,
    }
}

async fn check_reader(
    pool: &PgPool,
    tx: &mut Transaction<'_, Postgres>,
    reader: CheckContext,
    scope: &[Permission],
) -> Result<(), Error> {
    let auth = commands::command_authorizer(pool);
    for permission in scope {
        auth.check_in(tx, reader, *permission)
            .await
            .map_err(authority_error)?;
    }
    Ok(())
}

fn signing_time(at: OffsetDateTime) -> Result<String, Error> {
    at.replace_nanosecond(0)
        .map_err(|_| Error::Invalid)?
        .format(&Rfc3339)
        .map_err(|_| Error::Invalid)
}

/// Input from the authenticated disclosure session.
#[derive(Debug)]
pub struct Authorization<'a> {
    pub history_ref: &'a str,
    pub reader: CheckContext,
}

pub(crate) struct StaffReplay<'a> {
    pub request_id: Uuid,
    pub password: Option<String>,
    pub totp: Option<String>,
    pub mfa: Option<&'a Mfa>,
}

/// Issue one fresh replay delivery from the authenticated staff console.
pub(crate) async fn authorize_staff(
    pool: &PgPool,
    input: Authorization<'_>,
    signer: (&signer::KeyRing, &str),
    staff: StaffReplay<'_>,
) -> Result<i64, Error> {
    if !dispatch::enabled() {
        return Err(Error::Disabled);
    }
    let raw =
        std::env::var("PORTAL_ADMIN_CONTROL_KEY_REGISTRY_JSON").map_err(|_| Error::Untrusted)?;
    let keys = recovery::Keys::parse(&raw).map_err(|_| Error::Untrusted)?;
    issue(pool, input, signer, &keys, Some(staff)).await
}

async fn issue(
    pool: &PgPool,
    input: Authorization<'_>,
    signer: (&signer::KeyRing, &str),
    keys: &recovery::Keys,
    staff: Option<StaffReplay<'_>>,
) -> Result<i64, Error> {
    decoded::<32>(input.history_ref)?;
    let proof = input.reader.session_proof.ok_or(Error::Forbidden)?;
    let mut tx = pool.begin().await?;
    shared_fences(&mut tx).await?;
    let state = dispatch::admission(&mut tx)
        .await?
        .filter(dispatch::Admission::active)
        .ok_or(Error::Forbidden)?;
    let env = &state.environment;
    let saved = history(&mut tx, env, input.history_ref)
        .await?
        .ok_or(Error::Missing)?;
    let now = db_now(&mut tx).await?;
    if !saved.live(now) {
        return Err(Error::Missing);
    }
    if staff
        .as_ref()
        .is_some_and(|staff| staff.request_id != saved.original_request_id)
    {
        return Err(Error::Missing);
    }
    let evidence = saved.evidence(env, input.history_ref)?;
    let (work, original) = original(&mut tx, env, saved.original_request_id, &evidence).await?;
    let op = operation(&work)?;
    let owner = dispatch::route_owner(&mut *tx, env, &evidence.route)
        .await?
        .ok_or(Error::Forbidden)?;
    let session =
        dispatch::session(&mut tx, &keys.1, &owner.agent_id, owner.owner_epoch, true).await?;
    if session.is_none() {
        return Err(Error::Forbidden);
    }
    let available: bool = sqlx::query_scalar(
        "SELECT EXISTS (
           SELECT 1 FROM admin_control_agents
           WHERE agent_id=$1 AND owner_epoch=$2
             AND last_seen_at > clock_timestamp()-interval '30 seconds'
             AND last_seen_at <= clock_timestamp()
             AND ($3::text IS NULL OR $3=ANY(served_worlds))
             AND ($4::text IS NULL OR $4=ANY(served_nodes)))",
    )
    .bind(&owner.agent_id)
    .bind(owner.owner_epoch)
    .bind(&work.target.world_id)
    .bind(&work.target.node_id)
    .fetch_one(&mut *tx)
    .await?;
    if !available {
        return Err(Error::Forbidden);
    }
    let mut request: signer::RequestEnvelope =
        serde_json::from_value(original).map_err(|_| Error::Conflict)?;
    if request.actor.admin_id != work.actor.to_string()
        || request.actor.permission != op.permission
        || request.risk_class < op.minimum
    {
        return Err(Error::Forbidden);
    }
    let approvals: Vec<store::Approval> =
        serde_json::from_value(work.approvals.clone()).map_err(|_| Error::Conflict)?;
    if (commands::requires_approval(op)
        && !request.dry_run
        && op.name != "sanction.ban.account"
        && approvals.is_empty())
        || approvals.len() != request.approvals.len()
    {
        return Err(Error::Forbidden);
    }
    rbac::lock_accounts_and_mutation(&mut tx, &[input.reader.account]).await?;
    let permissions = scope(op, &work.target.0)?;
    check_reader(pool, &mut tx, input.reader, &permissions).await?;
    for (approval, signed) in approvals.iter().zip(&request.approvals) {
        if approval.approver == work.actor
            || approval.decision != store::Decision::Approved
            || signed.admin_id != approval.approver.to_string()
            || signed.approval_id != approval.approval_id.to_string()
            || timestamp(&signed.approved_at)? != approval.approved_at
        {
            return Err(Error::Conflict);
        }
    }
    dispatch::lock_identities(&mut tx).await?;
    let now = db_now(&mut tx).await?;
    let issued_at = now.replace_nanosecond(0).map_err(|_| Error::Invalid)?;
    let request_expiry = issued_at + Duration::seconds(60);
    let mut new_approval = None;
    let approval_required = !request.dry_run
        && op.name != "sanction.ban.account"
        && (commands::requires_approval(op) || request.risk_class == signer::RiskClass::R4);
    if approval_required
        && !approvals.iter().any(|approval| {
            approval.approved_at <= issued_at
                && request_expiry - approval.approved_at < Duration::minutes(30)
        })
    {
        let staff = staff.as_ref().ok_or(Error::Forbidden)?;
        if work.actor == input.reader.account {
            return Err(Error::Forbidden);
        }
        let (account, hash) = credentials::authenticated(&mut tx, &proof.session_hash)
            .await?
            .ok_or(Error::Forbidden)?;
        if account != input.reader.account
            || !credentials::verify(staff.password.clone().ok_or(Error::Forbidden)?, hash).await?
            || !staff
                .mfa
                .ok_or(Error::Forbidden)?
                .verify_totp_in_connection(
                    &mut tx,
                    account,
                    staff.totp.as_deref().ok_or(Error::Forbidden)?,
                )
                .await?
        {
            return Err(Error::Forbidden);
        }
        credentials::record_sudo_confirmation(&mut tx, account).await?;
        let approval_id = Uuid::now_v7();
        request.approvals = vec![signer::Approval {
            admin_id: account.to_string(),
            approved_at: signing_time(issued_at)?,
            approval_id: approval_id.to_string(),
        }];
        new_approval = Some(approval_id);
    }

    if !saved.live(now) {
        return Err(Error::Missing);
    }
    evidence.verify(&keys.1, env, now)?;
    validate_receipt(&keys.1, env, &evidence, &work, &saved.receipt, now)?;
    let session_expiry: OffsetDateTime = sqlx::query_scalar(
        "SELECT least(idle_expires_at,absolute_expires_at) FROM web_sessions WHERE id_hash=$1 AND account_id=$2",
    ).bind(proof.session_hash.as_slice()).bind(input.reader.account).fetch_one(&mut *tx).await?;
    let expiry = session_expiry
        .min(request_expiry)
        .min(issued_at + Duration::seconds(300))
        .replace_nanosecond(0)
        .map_err(|_| Error::Invalid)?;
    if expiry <= now {
        return Err(Error::Forbidden);
    }
    request.request_id = Uuid::now_v7();
    let reserved: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM admin_control_requests WHERE $1 IN (request_id,admin_operation_id)
         UNION ALL SELECT 1 FROM admin_control_deliveries WHERE delivery_id=$1)",
    ).bind(request.request_id).fetch_one(&mut *tx).await?;
    if reserved {
        return Err(Error::Conflict);
    }
    request.nonce = URL_SAFE_NO_PAD.encode(request.request_id.as_bytes());
    request.issued_at = signing_time(issued_at)?;
    request.expires_at = signing_time(request_expiry)?;
    signer
        .0
        .sign(&mut request, signer.1, issued_at.unix_timestamp())
        .map_err(|_| Error::Untrusted)?;
    let delivery_id = request.request_id;
    let request = serde_json::to_value(request).map_err(|_| Error::Invalid)?;
    if effect_command_digest(&request)? != evidence.intent_digest {
        return Err(Error::Conflict);
    }
    let exact = dispatch::exact_bytes(&request)?;
    let fingerprint = dispatch::fingerprint(&exact);
    let reference: i64 = sqlx::query_scalar(
        "INSERT INTO admin_control_deliveries
         (environment,delivery_id,logical_request_id,admin_operation_id,signed_request,request_fingerprint,
          mode,route,agent_id,owner_epoch,admission_generation,history_ref)
         VALUES ($1,$2,$3,$4,$5,$6,'replay_only',$7,$8,$9,$10,$11) RETURNING dispatch_ref",
    ).bind(env).bind(delivery_id)
        .bind(work.request_id).bind(work.admin_operation_id).bind(exact).bind(&fingerprint)
        .bind(&evidence.route).bind(&owner.agent_id).bind(owner.owner_epoch).bind(state.admission_generation)
        .bind(input.history_ref).fetch_one(&mut *tx).await?;
    let item = bytes(&json!({
        "assignment": {
            "contract": dispatch::CONTRACT, "dispatch_ref": reference.to_string(),
            "request_fingerprint": fingerprint, "route": evidence.route, "agent_id": owner.agent_id,
            "owner_epoch": owner.owner_epoch, "admission_generation": state.admission_generation,
            "mode": "replay_only", "history_ref": input.history_ref,
        },
        "request": request,
        "history": {
            "grant": {
                "dispatch_ref": reference.to_string(), "request_fingerprint": fingerprint,
                "history_ref": input.history_ref, "principal_admin_id": input.reader.account,
                "principal_session_ref": commands::session_ref(&proof.session_hash),
                "issued_at": signing_time(issued_at)?, "expires_at": signing_time(expiry)?,
            },
            "evidence": evidence,
            "receipt_base64url": URL_SAFE_NO_PAD.encode(saved.receipt),
        },
    }))?;
    sqlx::query(
        "INSERT INTO admin_control_replay_grants
         (environment,dispatch_ref,history_ref,principal,session_hash,mfa_hash,issued_at,expires_at,item)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)",
    ).bind(env).bind(reference).bind(input.history_ref).bind(input.reader.account)
        .bind(proof.session_hash.as_slice()).bind(proof.grant_hash.as_slice()).bind(issued_at).bind(expiry)
        .bind(item).execute(&mut *tx).await?;
    if staff.is_some() {
        audit::append(
            &mut tx,
            audit::Entry {
                context: audit::AuditContext {
                    actor: Some(input.reader.account),
                    request_id: work.request_id,
                },
                action: "console.command.replay_authorized",
                target: &work.request_id.to_string(),
                before: Value::Null,
                after: json!({"dispatch_ref": reference, "history_ref": input.history_ref, "approval_id": new_approval}),
            },
        ).await.map_err(store::Error::Audit)?;
    }
    tx.commit().await?;
    Ok(reference)
}

#[derive(sqlx::FromRow)]
struct Grant {
    history_ref: String,
    principal: Uuid,
    session_hash: Vec<u8>,
    mfa_hash: Vec<u8>,
    issued_at: OffsetDateTime,
    expires_at: OffsetDateTime,
    revoked_at: Option<OffsetDateTime>,
    item: Vec<u8>,
}

pub(super) fn lookup_ref(
    headers: &axum::http::HeaderMap,
    negotiated: bool,
    wait: u8,
    limit: u32,
) -> Result<Option<i64>, Error> {
    let mut values = headers.get_all(HEADER).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if !negotiated || values.next().is_some() || wait != 0 || limit != 1 {
        return Err(Error::Invalid);
    }
    recovery::reference(value.to_str().map_err(|_| Error::Invalid)?).map(Some)
}

/// The caller has validated the negotiated session under the shared fences.
/// Exact lookups never claim executable work and can return an accepted item.
pub(super) struct Poll<'a> {
    pub binding: &'a super::control_http::AgentBinding,
    pub epoch: i64,
    pub reference: i64,
    pub exact: bool,
}

pub(super) async fn lookup(
    pool: &PgPool,
    tx: &mut Transaction<'_, Postgres>,
    registry: &dispatch::Registry,
    session: &dispatch::Session,
    poll: Poll<'_>,
) -> Result<Option<Vec<u8>>, Error> {
    let Poll {
        binding,
        epoch,
        reference,
        exact,
    } = poll;
    let env = &session.admission.environment;
    let delivery = match lock_dispatch(tx, env, reference).await {
        Ok(delivery) => delivery,
        Err(Error::Missing) => return Ok(None),
        Err(error) => return Err(error),
    };
    if delivery.mode != "replay_only"
        || (!exact
            && (delivery.outcome.is_some()
                || delivery.admission_generation != Some(session.admission.admission_generation)))
    {
        return Ok(None);
    }
    let owner = dispatch::route_owner(&mut **tx, env, &delivery.route).await?;
    if owner.is_none_or(|owner| owner.agent_id != binding.agent_id || owner.owner_epoch != epoch) {
        return Ok(None);
    }
    let assigned = delivery.agent_id == binding.agent_id && delivery.owner_epoch == epoch;
    if !assigned && (!exact || epoch <= delivery.owner_epoch) {
        return Ok(None);
    }
    let work: store::Request =
        sqlx::query_as("SELECT * FROM admin_control_requests WHERE request_id=$1")
            .bind(delivery.logical_request_id)
            .fetch_one(&mut **tx)
            .await?;
    if !binding.allows_target(&work.target.0) {
        return Ok(None);
    }
    let bundle = live_bundle(pool, tx, registry, &delivery).await?;
    if bundle.is_some() && !assigned {
        let now = db_now(tx).await?;
        if !frame_recovery_lookup(tx, registry, &delivery, binding, epoch, now).await?
            && (delivery.outcome.is_some()
                || !super::bridge::current_ingress_continuation(
                    tx,
                    &delivery,
                    &binding.agent_id,
                    epoch,
                    registry,
                    now,
                )
                .await?)
        {
            return Ok(None);
        }
    }
    Ok(bundle)
}

pub(super) async fn live_bundle(
    pool: &PgPool,
    tx: &mut Transaction<'_, Postgres>,
    registry: &dispatch::Registry,
    delivery: &dispatch::Delivery,
) -> Result<Option<Vec<u8>>, Error> {
    Ok(live_bundle_with_expiry(pool, tx, registry, delivery, None)
        .await?
        .map(|(item, _)| item))
}

pub(super) async fn live_bundle_with_expiry(
    pool: &PgPool,
    tx: &mut Transaction<'_, Postgres>,
    registry: &dispatch::Registry,
    delivery: &dispatch::Delivery,
    checked_at: Option<OffsetDateTime>,
) -> Result<Option<(Vec<u8>, OffsetDateTime)>, Error> {
    let env = &delivery.environment;
    let reference = delivery.dispatch_ref;
    let work: store::Request =
        sqlx::query_as("SELECT * FROM admin_control_requests WHERE request_id=$1")
            .bind(delivery.logical_request_id)
            .fetch_one(&mut **tx)
            .await?;
    let Some(principal) = sqlx::query_scalar::<_, Uuid>(
        "SELECT principal FROM admin_control_replay_grants WHERE environment=$1 AND dispatch_ref=$2",
    ).bind(env).bind(reference).fetch_optional(&mut **tx).await? else {
        return Ok(None);
    };
    rbac::lock_accounts_and_mutation(tx, &[principal]).await?;
    let grant: Grant = sqlx::query_as(
        "SELECT * FROM admin_control_replay_grants WHERE environment=$1 AND dispatch_ref=$2 FOR UPDATE",
    ).bind(env).bind(reference).fetch_one(&mut **tx).await?;
    if super::retention::compacted(&grant.item) {
        return Ok(None);
    }
    if principal != grant.principal
        || grant.revoked_at.is_some()
        || delivery.history_ref.as_ref() != Some(&grant.history_ref)
    {
        return Ok(None);
    }
    let reader = CheckContext {
        account: principal,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: Some(SessionProof {
            session_hash: grant.session_hash.try_into().map_err(|_| Error::Conflict)?,
            grant_hash: grant.mfa_hash.try_into().map_err(|_| Error::Conflict)?,
        }),
    };
    let permissions = scope(operation(&work)?, &work.target.0)?;
    match check_reader(pool, tx, reader, &permissions).await {
        Err(Error::Forbidden) => return Ok(None),
        result => result?,
    }
    let now = match checked_at {
        Some(now) => now,
        None => db_now(tx).await?,
    };
    if !(grant.issued_at..grant.expires_at).contains(&now) {
        return Ok(None);
    }
    let Some(signed_request) = super::retention::live_mapping_payload(delivery, now) else {
        return Ok(None);
    };
    let saved = history(tx, env, &grant.history_ref)
        .await?
        .ok_or(Error::Conflict)?;
    if saved.original_request_id != work.request_id || !saved.live(now) {
        return Ok(None);
    }
    let evidence = saved.evidence(env, &grant.history_ref)?;
    let verified = evidence
        .verify(registry, env, now)
        .and_then(|()| validate_receipt(registry, env, &evidence, &work, &saved.receipt, now));
    match verified {
        Err(Error::Untrusted) => return Ok(None),
        result => result?,
    }
    let item: Value = serde_json::from_slice(&grant.item).map_err(|_| Error::Conflict)?;
    let proof = reader.session_proof.ok_or(Error::Conflict)?;
    if item["history"]["grant"]
        != json!({
            "dispatch_ref": reference.to_string(),
            "request_fingerprint": delivery.request_fingerprint,
            "history_ref": grant.history_ref,
            "principal_admin_id": principal,
            "principal_session_ref": commands::session_ref(&proof.session_hash),
            "issued_at": signing_time(grant.issued_at)?,
            "expires_at": signing_time(grant.expires_at)?,
        })
        || bytes(&item["request"])? != signed_request
        || bytes(&item["history"]["evidence"])? != saved.evidence
        || item["history"]["receipt_base64url"] != URL_SAFE_NO_PAD.encode(saved.receipt)
        || item["assignment"]["request_fingerprint"] != dispatch::fingerprint(signed_request)
        || item["assignment"]["request_fingerprint"] != delivery.request_fingerprint
        || item["assignment"]["history_ref"] != grant.history_ref
        || item["assignment"]["mode"] != "replay_only"
        || item["assignment"]["dispatch_ref"]
            .as_str()
            .and_then(|value| recovery::reference(value).ok())
            != Some(reference)
        || item["assignment"]["route"] != delivery.route
        || item["assignment"]["agent_id"] != delivery.agent_id
        || item["assignment"]["owner_epoch"] != delivery.owner_epoch
        || item["assignment"]["admission_generation"].as_i64() != delivery.admission_generation
    {
        return Err(Error::Conflict);
    }
    Ok(Some((grant.item, grant.expires_at)))
}

async fn frame_recovery_lookup(
    tx: &mut Transaction<'_, Postgres>,
    registry: &dispatch::Registry,
    delivery: &dispatch::Delivery,
    binding: &super::control_http::AgentBinding,
    epoch: i64,
    now: OffsetDateTime,
) -> Result<bool, Error> {
    let grant: Option<(String, OffsetDateTime)> = sqlx::query_as(
        "SELECT signer_key_id,attested_at FROM admin_control_publisher_grants
         WHERE environment=$1 AND dispatch_ref=$2 AND agent_id=$3 AND publishing_epoch=$4
           AND authorization_id IS NULL AND revoked_at IS NULL AND issued_at <= $5 AND expires_at > $5 FOR SHARE",
    )
    .bind(&delivery.environment)
    .bind(delivery.dispatch_ref)
    .bind(&binding.agent_id)
    .bind(epoch)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(grant.is_some_and(|(key, attested)| {
        registry
            .historical_control(
                &delivery.environment,
                &key,
                attested.unix_timestamp(),
                now.unix_timestamp(),
            )
            .is_some()
    }))
}

pub(super) async fn pending(
    tx: &mut Transaction<'_, Postgres>,
    env: &str,
    agent: &str,
    epoch: i64,
    generation: i64,
    after: i64,
) -> Result<Option<i64>, Error> {
    Ok(sqlx::query_scalar(
        "SELECT d.dispatch_ref FROM admin_control_deliveries d
         JOIN admin_control_replay_grants g USING (environment,dispatch_ref)
         JOIN admin_control_route_owners o USING (environment,route)
         WHERE d.environment=$1 AND d.agent_id=$2 AND d.owner_epoch=$3 AND d.admission_generation=$4
           AND d.mode='replay_only' AND d.outcome IS NULL AND g.revoked_at IS NULL
           AND g.expires_at>clock_timestamp() AND o.agent_id=$2 AND o.owner_epoch=$3
           AND d.dispatch_ref>$5
         ORDER BY d.dispatch_ref LIMIT 1",
    )
    .bind(env)
    .bind(agent)
    .bind(epoch)
    .bind(generation)
    .bind(after)
    .fetch_optional(&mut **tx)
    .await?)
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn gpo0_replay_vectors() -> Result<(), Box<dyn std::error::Error>> {
        let vectors: Value =
            serde_json::from_str(include_str!("fixtures/replay/wire-704-705.json"))?;
        let now = timestamp("2026-11-05T12:00:10Z")?;
        let keys = key_registry(now, false)?;
        for case in ["704", "705"] {
            let vector = &vectors[case];
            let evidence = &vector["frame"]["payload"]["evidence"];
            let verified: Evidence = serde_json::from_value(evidence.clone())?;
            assert!(verified.validate("staging").is_ok());
            assert!(matches!(verified.validate("test"), Err(Error::Forbidden)));
            verified.verify(&keys.1, "staging", now)?;
            let receipt = vector["frame"]["payload"]["receipt_base64url"]
                .as_str()
                .ok_or(Error::Invalid)?;
            assert_eq!(
                dispatch::fingerprint(&URL_SAFE_NO_PAD.decode(receipt)?),
                verified.receipt_sha256
            );
            assert_eq!(
                effect_command_digest(&vector["historical_request"])?,
                evidence["intent_digest"]
            );
            assert_eq!(
                effect_command_digest(&vector["request"])?,
                evidence["intent_digest"]
            );
            assert_eq!(
                dispatch::fingerprint(&canonical::encode_wire(&vector["request"])?),
                vector["poll_item"]["assignment"]["request_fingerprint"]
            );
        }
        assert!(effect_command_digest(&serde_json::json!({"params":[]})).is_err());
        Ok(())
    }
    #[test]
    fn gpo0_replay_exact_header() -> Result<(), Error> {
        use axum::http::{HeaderMap, HeaderValue};
        let mut headers = HeaderMap::new();
        assert_eq!(lookup_ref(&headers, false, 0, 1)?, None);
        headers.insert(HEADER, HeaderValue::from_static("704"));
        assert_eq!(lookup_ref(&headers, true, 0, 1)?, Some(704));
        assert!(lookup_ref(&headers, true, 1, 1).is_err());
        assert!(lookup_ref(&headers, true, 0, 2).is_err());
        assert!(lookup_ref(&headers, false, 0, 1).is_err());
        headers.append(HEADER, HeaderValue::from_static("704"));
        assert!(lookup_ref(&headers, true, 0, 1).is_err());
        headers.insert(HEADER, HeaderValue::from_static("0704"));
        assert!(lookup_ref(&headers, true, 0, 1).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn gpo0_replay_flag_off_channel_bytes() -> Result<(), Box<dyn std::error::Error>> {
        use axum::{
            body::{Body, to_bytes},
            http::Request,
        };
        use tower::ServiceExt;
        let pool =
            sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
        use super::super::control_http::{self, AgentBinding, VerifiedAgent};
        use oteryn_internal_api::guard::{Identity, VerifiedClient};
        let identity = Identity::dns_san("agent-a.staging.test")?;
        let router = control_http::router(
            pool,
            true,
            vec![AgentBinding {
                agent_id: "agent-a".into(),
                identity: identity.clone(),
                allowed_worlds: Vec::new(),
                allowed_nodes: Vec::new(),
                result_key: None,
            }],
        )?;
        let mut responses = Vec::new();
        for header in [None, Some("704")] {
            let mut request = Request::post("/internal/v1/admin-control/channel")
                .header("content-type", "application/json");
            if let Some(value) = header {
                request = request.header(HEADER, value);
            }
            let mut request = request.body(Body::from(
                r#"{"agent_id":"agent-a","owner_epoch":10,"wait_seconds":0,"limit":1}"#,
            ))?;
            request.extensions_mut().insert(
                VerifiedAgent::from_verified_certificate_cn("oteryn-admin-agent/agent-a")
                    .map_err(|_| Error::Invalid)?,
            );
            request
                .extensions_mut()
                .insert(VerifiedClient::from_verified_tls13_http11(identity.clone()));
            let response = router.clone().oneshot(request).await?;
            responses.push((
                response.status(),
                response.headers().clone(),
                to_bytes(response.into_body(), 1024).await?,
            ));
        }
        assert_eq!(responses[0].0, axum::http::StatusCode::FORBIDDEN);
        assert_eq!(responses[0], responses[1]);
        Ok(())
    }

    fn key_registry(
        now: OffsetDateTime,
        revoked: bool,
    ) -> Result<recovery::Keys, Box<dyn std::error::Error>> {
        use ed25519_dalek::SigningKey;
        let control = SigningKey::from_bytes(&[0x44; 32]);
        let result = SigningKey::from_bytes(&[0x22; 32]);
        let secondary = SigningKey::from_bytes(&[0x45; 32]);
        let successor = SigningKey::from_bytes(&[0x33; 32]);
        Ok(recovery::Keys::parse(&json!([
            {"environment":"staging","key_id":"fixture-control","purpose":"control_evidence",
             "agent_id":null,"epochs":[],"public_key":URL_SAFE_NO_PAD.encode(control.verifying_key().as_bytes()),
             "not_before":now.unix_timestamp() - 600,"not_after":now.unix_timestamp() + 600,"retired_at":null,"revoked_at":null},
            {"environment":"staging","key_id":"secondary-control","purpose":"control_evidence",
             "agent_id":null,"epochs":[],"public_key":URL_SAFE_NO_PAD.encode(secondary.verifying_key().as_bytes()),
             "not_before":now.unix_timestamp() - 86400,"not_after":now.unix_timestamp() + 600,"retired_at":null,"revoked_at":if revoked { Some(now.unix_timestamp()) } else { None }},
            {"environment":"staging","key_id":"fixture-result","purpose":"result",
             "agent_id":"agent-a","epochs":[10],"public_key":URL_SAFE_NO_PAD.encode(result.verifying_key().as_bytes()),
             "not_before":now.unix_timestamp() - 600,"not_after":now.unix_timestamp() + 600,"retired_at":null,"revoked_at":null},
            {"environment":"staging","key_id":"fixture-successor","purpose":"result",
             "agent_id":"agent-b","epochs":[11],"public_key":URL_SAFE_NO_PAD.encode(successor.verifying_key().as_bytes()),
             "not_before":now.unix_timestamp() - 600,"not_after":now.unix_timestamp() + 600,"retired_at":null,"revoked_at":null},
        ]).to_string())?)
    }

    #[tokio::test]
    async fn gpo0_replay_postgres() -> Result<(), Box<dyn std::error::Error>> {
        postgres_replay_fixture("704").await
    }

    #[tokio::test]
    async fn gpo0_account_ban_replay_postgres() -> Result<(), Box<dyn std::error::Error>> {
        postgres_replay_fixture("705").await
    }

    async fn postgres_replay_fixture(vector: &str) -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let root = PgPool::connect(&url).await?;
        let schema = format!("replay_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&root)
            .await?;
        let search_path = schema.clone();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .after_connect(move |conn, _| {
                let search_path = search_path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(search_path)
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        let result = exercise(&pool, vector).await;
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&root)
            .await?;
        result
    }

    fn sign(value: &mut Value, seed: u8) -> Result<(), signer::Error> {
        use ed25519_dalek::{Signer, SigningKey};
        let signature =
            SigningKey::from_bytes(&[seed; 32]).sign(&signer::adm_x1_signing_bytes(value)?);
        value["signature"] = json!(URL_SAFE_NO_PAD.encode(signature.to_bytes()));
        Ok(())
    }

    async fn exercise(pool: &PgPool, vector: &str) -> Result<(), Box<dyn std::error::Error>> {
        use crate::control::commands::tests::staff;
        use ed25519_dalek::SigningKey;
        oteryn_db::migrate(pool).await?;
        let vectors: Value =
            serde_json::from_str(include_str!("fixtures/replay/wire-704-705.json"))?;
        let mut request = vectors[vector]["historical_request"].clone();
        let mut evidence = vectors[vector]["frame"]["payload"]["evidence"].clone();
        let fixture_receipt = vectors[vector]["frame"]["payload"]["receipt_base64url"]
            .as_str()
            .ok_or(Error::Invalid)?;
        let mut receipt: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(fixture_receipt)?)?;
        let actor = staff(pool, 41, true).await?;
        let unscoped = staff(pool, 42, true).await?;
        let approver = staff(pool, 43, true).await?;
        let reader = staff(pool, 45, true).await?;
        sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
            .bind(unscoped.account)
            .execute(pool)
            .await?;
        sqlx::query(
            "INSERT INTO role_permissions(role_id,permission)
            SELECT id, unnest(ARRAY['game.world.config','game.world.read','game.ops.read',
                                     'game.sanction.ban','game.sanction.read'])
            FROM roles WHERE key='game_operator' ON CONFLICT DO NOTHING",
        )
        .execute(pool)
        .await?;
        let now = db_now(&mut pool.begin().await?)
            .await?
            .replace_nanosecond(0)?;
        let issued = now
            - if vector == "704" {
                Duration::hours(2)
            } else {
                Duration::seconds(12)
            };
        let expiry = issued + Duration::seconds(60);
        let work: Uuid = request["request_id"]
            .as_str()
            .ok_or(Error::Invalid)?
            .parse()?;
        let world = request["target"]["world_id"].as_str().map(str::to_owned);
        let route = world
            .as_ref()
            .map_or_else(|| "global".into(), |world| format!("world/{world}"));
        let operation = request["operation"]
            .as_str()
            .ok_or(Error::Invalid)?
            .to_owned();
        let approval_id = Uuid::now_v7();
        request["actor"]["admin_id"] = json!(actor.account);
        request["issued_at"] = json!(signing_time(issued)?);
        request["expires_at"] = json!(signing_time(expiry)?);
        let approvals = if world.is_some() {
            request["approvals"][0] = json!({"admin_id":approver.account,"approved_at":signing_time(issued)?,"approval_id":approval_id});
            vec![store::Approval {
                approval_id,
                approver: approver.account,
                approved_at: issued,
                preview_digest: URL_SAFE_NO_PAD.decode(
                    request["params"]["preview_digest"]
                        .as_str()
                        .ok_or(Error::Invalid)?,
                )?,
                decision: store::Decision::Approved,
            }]
        } else {
            Vec::new()
        };
        sign(&mut request, 0x11)?;
        sqlx::query("INSERT INTO admin_control_agents
            (agent_id,build,catalog_digest,advertised_operations,served_worlds,served_nodes,owner_epoch)
            VALUES ('agent-a','fixture',decode(repeat('00',32),'hex'),$2,$1,'{}',10)")
            .bind(world.clone().into_iter().collect::<Vec<_>>())
            .bind(json!([{"operation":operation,"operation_version":1,"kind":"command"}])).execute(pool).await?;
        sqlx::query("INSERT INTO admin_control_requests
            (request_id,admin_operation_id,operation,operation_version,kind,target,params,params_digest,dry_run,
             risk_class,actor,reason,approvals,issued_at,expires_at,nonce,signer_key_id,canonical_envelope,signature,
             status,agent_id,delivered_at)
             VALUES ($1,$13,$14,1,'command',$2,$3,$4,false,'R3',$5,$6,$7,$8,$9,$10,
                      'fixture-platform',$11,$12,'delivered','agent-a',$8)")
            .bind(work).bind(&request["target"]).bind(&request["params"])
            .bind(signer::params_digest(&canonical::Json(request["params"].clone()))?.as_slice())
            .bind(actor.account).bind(&request["reason"]).bind(json!(approvals)).bind(issued).bind(expiry)
            .bind(URL_SAFE_NO_PAD.decode(request["nonce"].as_str().ok_or(Error::Invalid)?)?)
            .bind(signer::adm_x1_signing_bytes(&request)?)
            .bind(URL_SAFE_NO_PAD.decode(request["signature"].as_str().ok_or(Error::Invalid)?)?)
            .bind(request["admin_operation_id"].as_str().ok_or(Error::Invalid)?.parse::<Uuid>()?)
            .bind(operation)
            .execute(pool).await?;
        sqlx::query(r#"INSERT INTO audit_log (action,target,before,after,request_id,actor) VALUES
            ('admin.control.transition',$1,'{"status":"queued"}','{"status":"delivered","owner_epoch":10}',$2,NULL),
            ('admin.control.phase2.signed',$1,'null','null',$2,$3)"#)
            .bind(work.to_string()).bind(work).bind(actor.account).execute(pool).await?;
        sqlx::query("INSERT INTO admin_control_admission VALUES ('staging',1,false,true)")
            .execute(pool)
            .await?;
        sqlx::query("INSERT INTO admin_control_route_owners VALUES ('staging',$1,'agent-a',10)")
            .bind(&route)
            .execute(pool)
            .await?;
        sqlx::query(
            "INSERT INTO admin_control_dispatch_sessions VALUES
            ('staging','agent-a',10,$1,true,'fixture-result',$2,1)",
        )
        .bind(dispatch::CONTRACT)
        .bind(
            SigningKey::from_bytes(&[0x22; 32])
                .verifying_key()
                .as_bytes()
                .as_slice(),
        )
        .execute(pool)
        .await?;
        receipt["completed_at"] = json!(signing_time(issued)?);
        if world.is_none() {
            sign(&mut receipt, 0x22)?;
        }
        let receipt = bytes(&receipt)?;
        let wire_receipt = URL_SAFE_NO_PAD.encode(&receipt);
        evidence["attested_at"] = json!(signing_time(now)?);
        evidence["receipt_sha256"] = json!(dispatch::fingerprint(&receipt));
        evidence["original_request_fingerprint"] = json!(dispatch::fingerprint(&bytes(&request)?));
        evidence["intent_digest"] = json!(effect_command_digest(&request)?);
        sign(&mut evidence, 0x44)?;
        let keys = key_registry(now, false)?;
        for field in [
            "receipt_sha256",
            "intent_digest",
            "original_request_fingerprint",
        ] {
            let mut changed = evidence.clone();
            changed[field] = json!(dispatch::fingerprint(b"other"));
            sign(&mut changed, 0x44)?;
            let changed = serde_json::from_value(changed)?;
            assert!(matches!(
                attest(pool, &keys, "staging", &changed, &wire_receipt).await,
                Err(error) if matches!((field, &error),
                    ("receipt_sha256", Error::BadSignature) |
                    ("intent_digest" | "original_request_fingerprint", Error::Conflict))
            ));
        }
        let parsed: Evidence = serde_json::from_value(evidence.clone())?;
        assert!(matches!(
            attest(pool, &keys, "staging", &parsed, "*").await,
            Err(Error::Invalid)
        ));
        attest(pool, &keys, "staging", &parsed, &wire_receipt).await?;
        attest(pool, &keys, "staging", &parsed, &wire_receipt).await?;
        let hash = dispatch::fingerprint(&bytes(&evidence)?);
        let mut ring = signer::KeyRing::new(true);
        ring.add(signer::AdminKey::new(
            "platform-admin-signer-1".into(),
            SigningKey::from_bytes(&[0x11; 32]),
            signer::Validity {
                not_before: now.unix_timestamp() - 600,
                not_after: now.unix_timestamp() + 600,
            },
        )?)?;
        let make = |reader, history_ref| Authorization {
            reader,
            history_ref,
        };
        let signing = (&ring, "platform-admin-signer-1");
        assert!(matches!(
            issue(pool, make(unscoped, &hash), signing, &keys, None).await,
            Err(Error::Forbidden)
        ));
        assert!(matches!(
            issue(pool, make(actor, "bad"), signing, &keys, None).await,
            Err(Error::Invalid)
        ));
        let unknown = dispatch::fingerprint(b"unknown");
        assert!(matches!(
            issue(pool, make(actor, &unknown), signing, &keys, None).await,
            Err(Error::Missing)
        ));
        // Contract lines 101 and 111–113 bind disclosure to the current reader.
        sqlx::query("DELETE FROM web_sessions WHERE account_id=$1 OR account_id=$2")
            .bind(actor.account)
            .bind(approver.account)
            .execute(pool)
            .await?;
        sqlx::query(
            "UPDATE admin_control_agents SET advertised_operations='[]' WHERE agent_id='agent-a'",
        )
        .execute(pool)
        .await?;
        let id = issue(pool, make(reader, &hash), signing, &keys, None).await?;
        let delivery = dispatch::delivery(pool, "staging", id)
            .await?
            .ok_or(Error::Missing)?;
        let new: Value =
            serde_json::from_slice(delivery.signed_request.as_deref().ok_or(Error::Missing)?)?;
        assert_eq!(new["admin_operation_id"], request["admin_operation_id"]);
        assert_eq!(new["actor"], request["actor"]);
        assert_eq!(new["approvals"], request["approvals"]);
        assert_ne!(new["request_id"], request["request_id"]);
        assert_ne!(new["nonce"], request["nonce"]);
        assert_eq!(
            effect_command_digest(&new)?,
            effect_command_digest(&request)?
        );
        assert_eq!(delivery.mode, "replay_only");
        assert_eq!(delivery.history_ref.as_deref(), Some(hash.as_str()));
        let binding = super::super::control_http::AgentBinding {
            agent_id: "agent-a".into(),
            identity: oteryn_internal_api::guard::Identity::dns_san("agent-a.staging.test")?,
            allowed_worlds: world.clone().into_iter().collect(),
            allowed_nodes: Vec::new(),
            result_key: None,
        };
        let mut poll = pool.begin().await?;
        shared_fences(&mut poll).await?;
        let session = dispatch::session(&mut poll, &keys.1, "agent-a", 10, true)
            .await?
            .ok_or(Error::Forbidden)?;
        let exact = lookup(
            pool,
            &mut poll,
            &keys.1,
            &session,
            Poll {
                binding: &binding,
                epoch: 10,
                reference: id,
                exact: true,
            },
        )
        .await?
        .ok_or(Error::Missing)?;
        assert!(
            lookup(
                pool,
                &mut poll,
                &keys.1,
                &session,
                Poll {
                    binding: &binding,
                    epoch: 10,
                    reference: id + 1000,
                    exact: true
                }
            )
            .await?
            .is_none()
        );
        poll.commit().await?;
        let item: Value = serde_json::from_slice(&exact)?;
        assert_eq!(item["history"]["evidence"], evidence);
        assert_eq!(item["history"]["receipt_base64url"], wire_receipt);
        assert_eq!(item["history"]["grant"]["history_ref"], hash);
        if world.is_none() {
            // Contract line 101 permits disclosure of a historical account-ban outcome.
            assert_eq!(item["request"]["operation"], "sanction.ban.account");
            assert_eq!(item["assignment"]["route"], "global");
            return Ok(());
        }
        sqlx::query(
            "UPDATE admin_control_deliveries SET outcome='historical_replay' WHERE dispatch_ref=$1",
        )
        .bind(id)
        .execute(pool)
        .await?;
        let mut poll = pool.begin().await?;
        assert_eq!(
            lookup(
                pool,
                &mut poll,
                &keys.1,
                &session,
                Poll {
                    binding: &binding,
                    epoch: 10,
                    reference: id,
                    exact: true
                }
            )
            .await?,
            Some(exact)
        );
        assert!(
            lookup(
                pool,
                &mut poll,
                &keys.1,
                &session,
                Poll {
                    binding: &binding,
                    epoch: 10,
                    reference: id,
                    exact: false
                }
            )
            .await?
            .is_none()
        );
        poll.commit().await?;
        assert!(matches!(
            issue(pool, make(actor, &hash), signing, &keys, None).await,
            Err(Error::Forbidden)
        ));
        // Contract line 116 allows ordinary polling to disclose eligible replay bundles.
        let mut earlier = evidence.clone();
        earlier["signer_key_id"] = json!("secondary-control");
        sign(&mut earlier, 0x45)?;
        attest(
            pool,
            &keys,
            "staging",
            &serde_json::from_value(earlier.clone())?,
            &wire_receipt,
        )
        .await?;
        let earlier_hash = dispatch::fingerprint(&bytes(&earlier)?);
        let earlier_ref = issue(pool, make(reader, &earlier_hash), signing, &keys, None).await?;
        let continuation_ref = issue(pool, make(reader, &hash), signing, &keys, None).await?;
        assert!(earlier_ref < continuation_ref);
        {
            use axum::{
                body::{Body, to_bytes},
                http::Request,
            };
            use oteryn_internal_api::guard::VerifiedClient;
            use tower::ServiceExt;
            let app = super::super::control_http::router_with_dispatch(
                pool.clone(),
                true,
                vec![binding.clone()],
                store::Phase2Allowlist::default(),
                Some(std::sync::Arc::new(key_registry(now, true)?.1)),
            )?;
            let mut poll = Request::post("/internal/v1/admin-control/channel")
                .header("content-type", "application/json")
                .header(dispatch::HEADER, dispatch::CONTRACT)
                .body(Body::from(
                    json!({"agent_id":"agent-a","owner_epoch":10,"wait_seconds":0,"limit":1})
                        .to_string(),
                ))?;
            poll.extensions_mut()
                .insert(VerifiedClient::from_verified_tls13_http11(
                    binding.identity.clone(),
                ));
            poll.extensions_mut().insert(
                super::super::control_http::VerifiedAgent::from_verified_certificate_cn(
                    "oteryn-admin-agent/agent-a",
                )
                .map_err(|_| Error::Forbidden)?,
            );
            let response = app.oneshot(poll).await?;
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            let batch: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await?)?;
            assert_eq!(
                batch[0]["assignment"]["dispatch_ref"],
                continuation_ref.to_string()
            );
        }
        let continuation_assignment = dispatch::delivery(pool, "staging", continuation_ref)
            .await?
            .ok_or(Error::Missing)?;
        sqlx::query(
            "UPDATE admin_control_route_owners SET agent_id='agent-b',owner_epoch=11
             WHERE environment='staging' AND route=$1",
        )
        .bind(&route)
        .execute(pool)
        .await?;
        let mut successor = binding.clone();
        successor.agent_id = "agent-b".into();
        let successor_poll = || Poll {
            binding: &successor,
            epoch: 11,
            reference: continuation_ref,
            exact: true,
        };
        let mut poll = pool.begin().await?;
        assert!(
            lookup(pool, &mut poll, &keys.1, &session, successor_poll())
                .await?
                .is_none()
        );
        poll.commit().await?;
        let mut continuation = json!({
            "contract":"oteryn.admin-ingress-continuation.v1",
            "dispatch_ref":continuation_ref.to_string(),
            "request_fingerprint":continuation_assignment.request_fingerprint,
            "history_ref":hash, "route":route,
            "original_agent_id":"agent-a","original_owner_epoch":10,
            "publisher_agent_id":"agent-b","publishing_epoch":11,"admission_generation":1,
            "attested_at":signing_time(now)?,"signer_key_id":"fixture-control","signature":"",
        });
        sign(&mut continuation, 0x44)?;
        let identity = oteryn_internal_api::guard::Identity::dns_san("game-control.staging.test")?;
        let control = recovery::Control {
            pool: pool.clone(),
            identities: std::sync::Arc::new(oteryn_internal_api::guard::IdentityMap::new(vec![
                oteryn_internal_api::guard::Binding {
                    identity: identity.clone(),
                    group: "staging".into(),
                },
            ])?),
            keys: std::sync::Arc::new(key_registry(now, false)?),
            disclosure: None,
        };
        let statement = serde_json::from_value(continuation.clone())?;
        super::super::bridge::continue_ingress(&control, "staging", &statement).await?;
        let mut poll = pool.begin().await?;
        let staged: Value = serde_json::from_slice(
            &lookup(pool, &mut poll, &keys.1, &session, successor_poll())
                .await?
                .ok_or(Error::Missing)?,
        )?;
        assert_eq!(staged["assignment"]["agent_id"], "agent-a");
        assert_eq!(staged["assignment"]["owner_epoch"], 10);
        assert_eq!(staged["history"]["evidence"], evidence);
        assert!(
            lookup(
                pool,
                &mut poll,
                &keys.1,
                &session,
                Poll {
                    exact: false,
                    ..successor_poll()
                },
            )
            .await?
            .is_none()
        );
        poll.commit().await?;
        let frame_grants: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM admin_control_publisher_grants WHERE dispatch_ref=$1",
        )
        .bind(continuation_ref)
        .fetch_one(pool)
        .await?;
        assert_eq!(frame_grants, 0);
        // Contract lines 123 and 166 require a separate frame-bound grant after staging.
        let mut frame = vectors[vector]["frame"].clone();
        frame["dispatch_ref"] = json!(continuation_ref.to_string());
        frame["request_id"] = json!(continuation_assignment.delivery_id);
        frame["request_fingerprint"] = json!(continuation_assignment.request_fingerprint);
        frame["recorded_at"] = json!(signing_time(now)?);
        frame["payload"] = json!({"evidence":evidence,"receipt_base64url":wire_receipt});
        let mut recovery = json!({
            "contract":"oteryn.admin-disposition-recovery.v1",
            "dispatch_ref":continuation_ref.to_string(),
            "request_fingerprint":continuation_assignment.request_fingerprint,
            "route":route,"disposition_id":frame["disposition_id"],
            "body_sha256":dispatch::fingerprint(&bytes(&frame)?),
            "attested_at":signing_time(now)?,"signer_key_id":"fixture-control","signature":"",
        });
        sign(&mut recovery, 0x44)?;
        let submit = |router: axum::Router, body: Value| {
            let identity = identity.clone();
            async move {
                use axum::{
                    body::{Body, to_bytes},
                    http::Request,
                };
                use tower::ServiceExt;
                let mut request = Request::post("/internal/v1/admin-control/delivery-evidence")
                    .header("content-type", "application/json")
                    .body(Body::from(bytes(&body)?))?;
                request.extensions_mut().insert(
                    oteryn_internal_api::guard::VerifiedClient::from_verified_tls13_http11(
                        identity,
                    ),
                );
                let response = router.oneshot(request).await?;
                let status = response.status();
                let body: Value =
                    serde_json::from_slice(&to_bytes(response.into_body(), 1024).await?)?;
                Ok::<_, Box<dyn std::error::Error>>((status.as_u16(), body))
            }
        };
        let router = recovery::evidence_router(control);
        assert_eq!(
            submit(
                router.clone(),
                json!({"kind":"continue_ingress","ingress":continuation})
            )
            .await?,
            (200, json!({"status":"recorded"}))
        );
        let mut successor_http_binding = successor.clone();
        successor_http_binding.identity =
            oteryn_internal_api::guard::Identity::san("urn:test:agent-b")?;
        let successor_key = SigningKey::from_bytes(&[0x33; 32]);
        sqlx::query("INSERT INTO admin_control_agents
            (agent_id,build,catalog_digest,advertised_operations,served_worlds,served_nodes,owner_epoch)
            VALUES ('agent-b','fixture',decode(repeat('00',32),'hex'),'[]',$1,'{}',11)")
            .bind(world.clone().into_iter().collect::<Vec<_>>()).execute(pool).await?;
        sqlx::query(
            "INSERT INTO admin_control_dispatch_sessions
             VALUES ('staging','agent-b',11,'oteryn.admin-dispatch.v1',true,'fixture-successor',$1,1)",
        ).bind(successor_key.verifying_key().as_bytes().as_slice()).execute(pool).await?;
        let successor_app = super::super::control_http::router_with_dispatch(
            pool.clone(),
            true,
            vec![successor_http_binding.clone()],
            store::Phase2Allowlist::default(),
            Some(std::sync::Arc::new(key_registry(now, false)?.1)),
        )?;
        let send_successor =
            |endpoint: &'static str, body: Vec<u8>, name: &'static str, value: String| {
                let identity = successor_http_binding.identity.clone();
                let app = successor_app.clone();
                async move {
                    use axum::{
                        body::{Body, to_bytes},
                        http::Request,
                    };
                    use tower::ServiceExt;
                    let mut request =
                        Request::post(format!("/internal/v1/admin-control/{endpoint}"))
                            .header("content-type", "application/json")
                            .header(dispatch::HEADER, dispatch::CONTRACT)
                            .header(name, value)
                            .body(Body::from(body))?;
                    request.extensions_mut().insert(
                        oteryn_internal_api::guard::VerifiedClient::from_verified_tls13_http11(
                            identity,
                        ),
                    );
                    request.extensions_mut().insert(
                        super::super::control_http::VerifiedAgent::from_verified_certificate_cn(
                            "oteryn-admin-agent/agent-b",
                        )
                        .map_err(|_| Error::Forbidden)?,
                    );
                    let response = app.oneshot(request).await?;
                    let status = response.status().as_u16();
                    Ok::<_, Box<dyn std::error::Error>>((
                        status,
                        to_bytes(response.into_body(), 1024 * 1024).await?,
                    ))
                }
            };
        let poll_over_http = || {
            send_successor(
                "channel",
                bytes(&json!({"agent_id":"agent-b","owner_epoch":11,"wait_seconds":0,"limit":1}))
                    .expect("canonical channel request"),
                HEADER,
                continuation_ref.to_string(),
            )
        };
        let (status, body) = poll_over_http().await?;
        assert_eq!(status, 200);
        assert_eq!(serde_json::from_slice::<Value>(&body)?, json!([staged]));
        let exchange = json!({"kind":"recover_disposition","recovery":recovery,
                              "publisher_agent_id":"agent-b","publishing_epoch":11});
        assert_eq!(
            submit(router.clone(), exchange.clone()).await?,
            (200, json!({"status":"recorded"}))
        );
        let mut proof = json!({
            "contract":"oteryn.admin-publication.v1","purpose":"disposition",
            "dispatch_ref":continuation_ref.to_string(),"route":route,
            "request_fingerprint":continuation_assignment.request_fingerprint,
            "body_sha256":exchange["recovery"]["body_sha256"], "publisher_agent_id":"agent-b",
            "publishing_epoch":11,"signature":"",
        });
        sign(&mut proof, 0x33)?;
        let encoded_proof = URL_SAFE_NO_PAD.encode(bytes(&proof)?);
        let frame_bytes = bytes(&frame)?;
        let publish = || {
            send_successor(
                "delivery-dispositions",
                frame_bytes.clone(),
                "oteryn-admin-publication",
                encoded_proof.clone(),
            )
        };
        let (status, ack) = publish().await?;
        assert_eq!(status, 200);
        assert_eq!(publish().await?, (status, ack));
        let (status, resumed) = poll_over_http().await?;
        assert_eq!(status, 200);
        assert_eq!(serde_json::from_slice::<Value>(&resumed)?, json!([staged]));
        let expiry_matches: bool = sqlx::query_scalar(
            "SELECT p.expires_at=g.expires_at FROM admin_control_publisher_grants p
             JOIN admin_control_replay_grants g USING (environment,dispatch_ref) WHERE p.dispatch_ref=$1",
        ).bind(continuation_ref).fetch_one(pool).await?;
        assert!(expiry_matches);
        sqlx::query("DELETE FROM admin_control_ingress_continuations WHERE dispatch_ref=$1")
            .bind(continuation_ref)
            .execute(pool)
            .await?;
        let mut poll = pool.begin().await?;
        assert!(
            lookup(pool, &mut poll, &keys.1, &session, successor_poll())
                .await?
                .is_some()
        );
        poll.commit().await?;
        assert_eq!(
            submit(router.clone(), exchange.clone()).await?,
            (200, json!({"status":"recorded"}))
        );
        sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
            .bind(reader.account)
            .execute(pool)
            .await?;
        assert_eq!(
            submit(router.clone(), exchange.clone()).await?,
            (
                403,
                json!({"error":{"code":"ADM_FORBIDDEN","retryable":false}})
            )
        );
        assert_eq!(poll_over_http().await?.1.as_ref(), b"[]");
        assert_eq!(publish().await?.0, 403);
        let mut poll = pool.begin().await?;
        assert!(
            lookup(pool, &mut poll, &keys.1, &session, successor_poll())
                .await?
                .is_none()
        );
        poll.commit().await?;
        sqlx::query("UPDATE admin_control_route_owners SET owner_epoch=12 WHERE route=$1")
            .bind(&route)
            .execute(pool)
            .await?;
        // Contract lines 213 and 225 require positive evidence of visible supersession.
        assert_eq!(
            submit(router.clone(), exchange).await?,
            (
                409,
                json!({"error":{"code":"ADM_AGENT_SUPERSEDED","retryable":false}})
            )
        );
        // Contract line 221 covers an attested receipt body whose hash does not verify.
        let mut bad_hash = evidence.clone();
        bad_hash["receipt_sha256"] = json!(dispatch::fingerprint(b"wrong receipt"));
        sign(&mut bad_hash, 0x44)?;
        assert_eq!(
            submit(
                router.clone(),
                json!({"kind":"attest_receipt","evidence":bad_hash,
                                               "receipt_base64url":wire_receipt})
            )
            .await?,
            (
                403,
                json!({"error":{"code":"ADM_BAD_SIGNATURE","retryable":false}})
            )
        );
        let mut unqualified = request.clone();
        unqualified["operation"] = json!("world.unqualified");
        sign(&mut unqualified, 0x11)?;
        sqlx::query("UPDATE admin_control_requests SET operation='world.unqualified',canonical_envelope=$2,signature=$3 WHERE request_id=$1")
            .bind(work).bind(signer::adm_x1_signing_bytes(&unqualified)?)
            .bind(URL_SAFE_NO_PAD.decode(unqualified["signature"].as_str().ok_or(Error::Invalid)?)?)
            .execute(pool).await?;
        let unqualified_bytes = bytes(&unqualified)?;
        sqlx::query(
            "INSERT INTO admin_control_deliveries (environment,delivery_id,logical_request_id,admin_operation_id,
             signed_request,request_fingerprint,mode,route,agent_id,owner_epoch,admission_generation,delivered_event_id)
             SELECT 'staging',$1,$1,$1,$2,$3,'execute',$4,'agent-a',10,1,id FROM audit_log
             WHERE request_id=$1 AND action='admin.control.transition'",
        ).bind(work).bind(&unqualified_bytes).bind(dispatch::fingerprint(&unqualified_bytes))
            .bind(&route).execute(pool).await?;
        let mut unqualified_evidence = evidence.clone();
        unqualified_evidence["original_request_fingerprint"] =
            json!(dispatch::fingerprint(&bytes(&unqualified)?));
        unqualified_evidence["intent_digest"] = json!(effect_command_digest(&unqualified)?);
        sign(&mut unqualified_evidence, 0x44)?;
        // Contract line 219 covers operations outside the qualified catalogue.
        assert_eq!(
            submit(
                router,
                json!({"kind":"attest_receipt","evidence":unqualified_evidence,
                                        "receipt_base64url":wire_receipt})
            )
            .await?,
            (
                400,
                json!({"error":{"code":"ADM_UNKNOWN_OPERATION","retryable":false}})
            )
        );
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_control_requests")
            .fetch_one(pool)
            .await?;
        assert_eq!(count, 1);
        Ok(())
    }
}
