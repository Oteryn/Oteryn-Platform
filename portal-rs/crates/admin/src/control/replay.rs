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
        let bare =
            recovery::issuance::lookup_bare_with_route(tx, env, id, true, Some(&evidence.route))
                .await?;
        (bare.original_agent, bare.original_epoch, bare.route)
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
    crate::rbac::mutation_budget(&mut tx).await?;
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
    let op = catalog::dispatched_operation(&work.operation)
        .filter(|op| {
            op.kind == signer::Kind::Command
                // Phase 2 and the corrections share this version.
                && work.operation_version == catalog::PHASE2_VERSION
                && work.kind == store::Kind::Command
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

const ACTOR_CONFIRMED: &str = "console.command.replay_actor_confirmed";

/// Password hashing may queue, so callers run this before their transaction.
async fn prove_staff(
    pool: &PgPool,
    session: &SessionProof,
    staff: &mut StaffReplay<'_>,
) -> Result<credentials::PasswordProof, Error> {
    match staff.password.take() {
        Some(password) => {
            Ok(credentials::prove_password(pool, &session.session_hash, password).await?)
        }
        None => Ok(credentials::PasswordProof::default()),
    }
}

async fn confirm_staff(
    tx: &mut Transaction<'_, Postgres>,
    reader: CheckContext,
    password: &credentials::PasswordProof,
    staff: StaffReplay<'_>,
) -> Result<(), Error> {
    let proof = reader.session_proof.ok_or(Error::Forbidden)?;
    let (account, hash) = credentials::authenticated(tx, &proof.session_hash)
        .await?
        .ok_or(Error::Forbidden)?;
    if account != reader.account
        || !password.proves(&hash)
        || !staff
            .mfa
            .ok_or(Error::Forbidden)?
            .verify_totp_in_connection(tx, account, staff.totp.as_deref().ok_or(Error::Forbidden)?)
            .await?
    {
        return Err(Error::Forbidden);
    }
    credentials::record_sudo_confirmation(tx, account).await?;
    Ok(())
}

/// The actor identified by the immutable command intent confirms the exact history.
pub(crate) async fn confirm_actor(
    pool: &PgPool,
    input: Authorization<'_>,
    mut staff: StaffReplay<'_>,
) -> Result<(), Error> {
    if !dispatch::enabled() {
        return Err(Error::Disabled);
    }
    decoded::<32>(input.history_ref)?;
    let proof = input.reader.session_proof.ok_or(Error::Forbidden)?;
    let password = prove_staff(pool, &proof, &mut staff).await?;
    let mut tx = pool.begin().await?;
    crate::rbac::mutation_budget(&mut tx).await?;
    shared_fences(&mut tx).await?;
    let state = dispatch::admission(&mut tx).await?.ok_or(Error::Missing)?;
    let saved = history(&mut tx, &state.environment, input.history_ref)
        .await?
        .filter(|saved| saved.original_request_id == staff.request_id)
        .ok_or(Error::Missing)?;
    if !saved.live(db_now(&mut tx).await?) {
        return Err(Error::Missing);
    }
    let evidence = saved.evidence(&state.environment, input.history_ref)?;
    let (work, _) = original(&mut tx, &state.environment, staff.request_id, &evidence).await?;
    if work.actor != input.reader.account {
        return Err(Error::Forbidden);
    }
    rbac::lock_accounts_and_mutation(&mut tx, &[work.actor]).await?;
    check_reader(
        pool,
        &mut tx,
        input.reader,
        &scope(operation(&work)?, &work.target.0)?,
    )
    .await?;
    confirm_staff(&mut tx, input.reader, &password, staff).await?;
    audit::append(
        &mut tx,
        audit::Entry {
            context: audit::AuditContext {
                actor: Some(work.actor),
                request_id: work.request_id,
            },
            action: ACTOR_CONFIRMED,
            target: &commands::session_ref(&proof.session_hash),
            before: Value::Null,
            after: json!({"history_ref":input.history_ref}),
        },
    )
    .await
    .map_err(store::Error::Audit)?;
    tx.commit().await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct ActorConfirmation {
    id: Uuid,
    id_hash: Vec<u8>,
    mfa_hash: Vec<u8>,
    ip: String,
    created_at: OffsetDateTime,
}

async fn confirmed_actor(
    pool: &PgPool,
    tx: &mut Transaction<'_, Postgres>,
    work: &store::Request,
    history_ref: &str,
    now: OffsetDateTime,
) -> Result<signer::Actor, Error> {
    let confirmation: ActorConfirmation = sqlx::query_as(
        "SELECT a.id,s.id_hash,sha256(convert_to(s.data->>'mfa_grant','UTF8')) AS mfa_hash,
                coalesce(s.ip::text,'') AS ip,a.created_at
         FROM audit_log a JOIN web_sessions s ON s.account_id=a.actor
           AND a.target=encode(sha256(s.id_hash),'hex')
         WHERE a.actor=$1 AND a.request_id=$2 AND a.action=$3 AND a.after->>'history_ref'=$4
           AND a.created_at>=$5::timestamptz-interval '5 minutes' AND a.created_at<=$5
           AND least(s.idle_expires_at,s.absolute_expires_at)>clock_timestamp()
           AND s.data->>'mfa_grant' IS NOT NULL
         ORDER BY a.created_at DESC,a.id DESC LIMIT 1 FOR SHARE OF s",
    )
    .bind(work.actor)
    .bind(work.request_id)
    .bind(ACTOR_CONFIRMED)
    .bind(history_ref)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Error::Forbidden)?;
    let proof = SessionProof {
        session_hash: confirmation
            .id_hash
            .try_into()
            .map_err(|_| Error::Conflict)?,
        grant_hash: confirmation
            .mfa_hash
            .try_into()
            .map_err(|_| Error::Conflict)?,
    };
    let op = operation(work)?;
    check_reader(
        pool,
        tx,
        CheckContext {
            account: work.actor,
            require_staff_mfa: true,
            mfa_verified: true,
            session_proof: Some(proof),
        },
        &scope(op, &work.target.0)?,
    )
    .await?;
    let roles = sqlx::query_scalar(
        "SELECT r.key FROM roles r JOIN account_roles a ON a.role_id=r.id WHERE a.account_id=$1 ORDER BY r.key",
    ).bind(work.actor).fetch_all(&mut **tx).await?;
    // original() holds the request row lock through issuance and audit commit.
    let consumed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audit_log WHERE request_id=$1
           AND action='console.command.replay_confirmation_consumed' AND target=$2)",
    )
    .bind(work.request_id)
    .bind(confirmation.id.to_string())
    .fetch_one(&mut **tx)
    .await?;
    if consumed {
        return Err(Error::Forbidden);
    }
    audit::append(
        tx,
        audit::Entry {
            context: audit::AuditContext {
                actor: Some(work.actor),
                request_id: work.request_id,
            },
            action: "console.command.replay_confirmation_consumed",
            target: &confirmation.id.to_string(),
            before: Value::Null,
            after: json!({"history_ref":history_ref}),
        },
    )
    .await
    .map_err(store::Error::Audit)?;
    let step_up = signing_time(confirmation.created_at)?;
    Ok(signer::Actor {
        admin_id: work.actor.to_string(),
        permission: op.permission.into(),
        roles,
        step_up_at: Some(step_up.clone()),
        mfa_at: step_up,
        ip_hash: hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
            confirmation.ip.as_bytes(),
        )),
        session_ref: commands::session_ref(&proof.session_hash),
    })
}

/// Issue one fresh replay delivery from the authenticated staff console.
pub(crate) async fn authorize_staff(
    pool: &PgPool,
    input: Authorization<'_>,
    signer: (&signer::KeyRing, &str),
    staff: StaffReplay<'_>,
    keys: &recovery::Keys,
    phase2: &store::Phase2Allowlist,
) -> Result<i64, Error> {
    issue(pool, input, signer, keys, phase2, Some(staff)).await
}

async fn issue(
    pool: &PgPool,
    input: Authorization<'_>,
    signer: (&signer::KeyRing, &str),
    keys: &recovery::Keys,
    phase2: &store::Phase2Allowlist,
    mut staff: Option<StaffReplay<'_>>,
) -> Result<i64, Error> {
    let staff_request = staff.is_some();
    decoded::<32>(input.history_ref)?;
    let proof = input.reader.session_proof.ok_or(Error::Forbidden)?;
    let password = match staff.as_mut() {
        Some(staff) => prove_staff(pool, &proof, staff).await?,
        None => credentials::PasswordProof::default(),
    };
    let mut tx = pool.begin().await?;
    crate::rbac::mutation_budget(&mut tx).await?;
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
    // Historical account-ban outcomes remain disclosable after enforcement
    // moved to Platform. Other fresh replays follow the current claim gate.
    let historical_account_ban = op.name == "sanction.ban.account";
    if !historical_account_ban && phase2.dispatched(op.name, work.operation_version).is_none() {
        return Err(Error::Forbidden);
    }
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
             AND ($4::text IS NULL OR $4=ANY(served_nodes)
                  OR (cardinality(served_nodes)=0 AND $3::text IS NOT NULL))
             AND ($5 OR advertised_operations @> jsonb_build_array(jsonb_build_object(
                 'operation',$6::text,'operation_version',$7::int,'kind','command'))))",
    )
    .bind(&owner.agent_id)
    .bind(owner.owner_epoch)
    .bind(&work.target.world_id)
    .bind(&work.target.node_id)
    .bind(historical_account_ban)
    .bind(op.name)
    .bind(work.operation_version)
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
    if (commands::requires_second_person(op)
        && !request.dry_run
        && op.name != "sanction.ban.account"
        && approvals.is_empty())
        || approvals.len() != request.approvals.len()
    {
        return Err(Error::Forbidden);
    }
    rbac::lock_accounts_and_mutation(&mut tx, &[input.reader.account, work.actor]).await?;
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
    // The owner of the character never replays its sanction, fresh approval or not.
    if commands::staff::targets(op, &work.target.0, input.reader.account) {
        return Err(Error::Forbidden);
    }
    dispatch::lock_identities(&mut tx).await?;
    let now = db_now(&mut tx).await?;
    let issued_at = now.replace_nanosecond(0).map_err(|_| Error::Invalid)?;
    let request_expiry = issued_at + Duration::seconds(60);
    let mut new_approval = None;
    let approval_required = !request.dry_run
        && op.name != "sanction.ban.account"
        && (commands::requires_second_person(op) || request.risk_class == signer::RiskClass::R4);
    if approval_required
        && !approvals.iter().any(|approval| {
            approval.approved_at <= issued_at
                && request_expiry - approval.approved_at < Duration::minutes(30)
        })
    {
        if work.actor == input.reader.account {
            return Err(Error::Forbidden);
        }
        let confirmation = staff.take().ok_or(Error::Forbidden)?;
        confirm_staff(&mut tx, input.reader, &password, confirmation).await?;
        let approval_id = Uuid::now_v7();
        request.approvals = vec![signer::Approval {
            admin_id: input.reader.account.to_string(),
            approved_at: signing_time(issued_at)?,
            approval_id: approval_id.to_string(),
        }];
        new_approval = Some(approval_id);
    }
    if commands::single_operator(op.name) && !request.dry_run {
        // One person is enough: the reader proves its identity as before but
        // approves nothing, and an approval of an older request is not repeated.
        let confirmation = staff.take().ok_or(Error::Forbidden)?;
        confirm_staff(&mut tx, input.reader, &password, confirmation).await?;
        request.approvals.clear();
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
    if request.risk_class >= signer::RiskClass::R3 {
        // Audit timestamps retain database precision while signed timestamps use whole seconds.
        request.actor = confirmed_actor(pool, &mut tx, &work, input.history_ref, now).await?;
    } else {
        request.actor.step_up_at = None;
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
    if staff_request {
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
    // Discover the session witness without locking the grant. Session revocation
    // holds the session row before invalidating its grant.
    let Some((principal, session_hash, mfa_hash)) = sqlx::query_as::<_, (Uuid, Vec<u8>, Vec<u8>)>(
        "SELECT principal,session_hash,mfa_hash FROM admin_control_replay_grants
             WHERE environment=$1 AND dispatch_ref=$2 AND revoked_at IS NULL",
    )
    .bind(env)
    .bind(reference)
    .fetch_optional(&mut **tx)
    .await?
    else {
        return Ok(None);
    };
    rbac::lock_accounts_and_mutation(tx, &[principal]).await?;
    let proof = SessionProof {
        session_hash: session_hash.try_into().map_err(|_| Error::Conflict)?,
        grant_hash: mfa_hash.try_into().map_err(|_| Error::Conflict)?,
    };
    let reader = CheckContext {
        account: principal,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: Some(proof),
    };
    let permissions = scope(operation(&work)?, &work.target.0)?;
    match check_reader(pool, tx, reader, &permissions).await {
        Err(Error::Forbidden) => return Ok(None),
        result => result?,
    }
    let Some(grant) = sqlx::query_as::<_, Grant>(
        "SELECT * FROM admin_control_replay_grants WHERE environment=$1 AND dispatch_ref=$2 FOR UPDATE",
    )
    .bind(env)
    .bind(reference)
    .fetch_optional(&mut **tx)
    .await?
    else {
        return Ok(None);
    };
    if super::retention::compacted(&grant.item)
        || principal != grant.principal
        || grant.session_hash != proof.session_hash
        || grant.mfa_hash != proof.grant_hash
        || grant.revoked_at.is_some()
        || delivery.history_ref.as_ref() != Some(&grant.history_ref)
    {
        return Ok(None);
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
mod tests;
