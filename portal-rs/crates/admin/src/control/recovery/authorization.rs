//! Platform-local bare recovery authorization. Game never receives these IDs.
use crate::control::{canonical, catalog, commands, dispatch, signer, store};
use crate::{audit, rbac, web};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

#[path = "../../console/recovery.rs"]
mod console;
pub(crate) use console::routes;
#[cfg(test)]
#[path = "authorization_tests.rs"]
pub(in crate::control::recovery) mod tests;

#[derive(Debug, thiserror::Error)]
pub enum Refusal {
    #[error("recovery authorization is disabled")]
    Disabled,
    #[error("invalid recovery authorization input")]
    Invalid,
    #[error("recovery authorization refused")]
    Forbidden,
    #[error("a live recovery authorization already exists")]
    Conflict,
    #[error("recovery authorization storage is unavailable")]
    Storage(#[from] sqlx::Error),
    #[error("recovery authorization permission check failed")]
    Authority(#[source] rbac::Error),
    #[error("could not fence recovery dispatch ownership")]
    Ownership(#[source] store::Error),
}

impl From<rbac::Error> for Refusal {
    fn from(value: rbac::Error) -> Self {
        match value {
            rbac::Error::Denied => Self::Forbidden,
            other => Self::Authority(other),
        }
    }
}

/// Platform-local binding to the independently verified Game evidence.
/// The caller must also verify its route, publisher, receipt and frame.
#[derive(Debug)]
pub struct EvidenceTarget<'a> {
    pub environment: &'a str,
    pub dispatch_ref: i64,
    pub request_fingerprint: &'a str,
}

struct Target {
    delivery: dispatch::Delivery,
    digest: String,
    operation: &'static catalog::GameOperation,
}

impl Target {
    fn from_delivery(delivery: dispatch::Delivery) -> Result<Self, Refusal> {
        let signed_request = delivery
            .signed_request
            .as_deref()
            .ok_or(Refusal::Forbidden)?;
        if delivery.mode != "execute"
            || delivery.admission_generation.is_some()
            || delivery.delivery_id != delivery.logical_request_id
            || delivery.delivered_event_id.is_none()
            || dispatch::fingerprint(signed_request) != delivery.request_fingerprint
        {
            return Err(Refusal::Forbidden);
        }
        let signed: signer::RequestEnvelope =
            serde_json::from_slice(signed_request).map_err(|_| Refusal::Forbidden)?;
        let operation = catalog::phase2_operation(&signed.operation)
            .filter(|op| op.kind == signer::Kind::Command)
            .ok_or(Refusal::Forbidden)?;
        if signed.contract != "oteryn.admin-control.v1"
            || signed.request_id != delivery.delivery_id
            || signed.admin_operation_id != delivery.admin_operation_id
            || signed.kind != operation.kind
            || i64::from(signed.operation_version) != i64::from(catalog::PHASE2_VERSION)
            || signed.actor.permission != operation.permission
            || signed.dry_run
            || !signed.params.0.is_object()
            || signed.target.world_id.as_ref().is_some_and(|world| {
                !dispatch::canonical_uuid_v7(world) || delivery.route != format!("world/{world}")
            })
        {
            return Err(Refusal::Forbidden);
        }
        let digest = target_digest(
            &signed.operation,
            signed.operation_version,
            &signed.params.0,
            signed.target.world_id.as_deref(),
        )?;
        Ok(Self {
            delivery,
            digest,
            operation,
        })
    }
}

fn target_digest(
    operation: &str,
    version: u32,
    params: &Value,
    world: Option<&str>,
) -> Result<String, Refusal> {
    canonical::encode_wire(&(
        "oteryn.admin-bare-recovery-target.v1",
        operation,
        version,
        params,
        world,
    ))
    .map(|bytes| dispatch::fingerprint(&bytes))
    .map_err(|_| Refusal::Forbidden)
}

fn enabled() -> Result<(), Refusal> {
    if dispatch::enabled() {
        Ok(())
    } else {
        Err(Refusal::Disabled)
    }
}

async fn lock_prefix(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<store::Request, Refusal> {
    rbac::mutation_budget(tx).await?;
    store::ownership_lock(tx, true)
        .await
        .map_err(Refusal::Ownership)?;
    dispatch::ingress_lock(tx, true).await?;
    dispatch::lock_request(tx, id).await?;
    sqlx::query_as("SELECT * FROM admin_control_requests WHERE request_id=$1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(Refusal::Forbidden)
}

async fn mapping(db: &mut PgConnection, request_id: Uuid) -> Result<dispatch::Delivery, Refusal> {
    let rows = sqlx::query_as(
        "SELECT * FROM admin_control_deliveries
         WHERE logical_request_id=$1 AND admission_generation IS NULL LIMIT 2",
    )
    .bind(request_id)
    .fetch_all(db)
    .await?;
    let [delivery]: [_; 1] = rows.try_into().map_err(|_| Refusal::Forbidden)?;
    Ok(delivery)
}

async fn lock_target(
    tx: &mut Transaction<'_, Postgres>,
    request_id: Uuid,
) -> Result<Target, Refusal> {
    let request = lock_prefix(tx, request_id).await?;
    let delivery = mapping(tx, request_id).await?;
    let delivery = dispatch::lock_delivery(tx, &delivery.environment, delivery.dispatch_ref)
        .await?
        .ok_or(Refusal::Forbidden)?;
    let signed = dispatch::signed_request(&request.canonical_envelope, &request.signature)
        .and_then(|signed| dispatch::exact_bytes(&signed))
        .map_err(|_| Refusal::Forbidden)?;
    if delivery.logical_request_id != request_id
        || request.admin_operation_id != delivery.admin_operation_id
        || request.delivered_at.is_none()
        || request.agent_id.as_deref() != Some(&delivery.agent_id)
        || delivery.signed_request.as_deref() != Some(signed.as_slice())
    {
        return Err(Refusal::Forbidden);
    }
    let target = Target::from_delivery(delivery)?;
    if request.operation != target.operation.name
        || request.operation_version != catalog::PHASE2_VERSION
        || request.dry_run
    {
        return Err(Refusal::Forbidden);
    }
    Ok(target)
}

fn matches(target: &Target, evidence: &EvidenceTarget<'_>) -> bool {
    let delivery = &target.delivery;
    delivery.environment == evidence.environment
        && delivery.dispatch_ref == evidence.dispatch_ref
        && delivery.request_fingerprint == evidence.request_fingerprint
}

fn validate_evidence(evidence: &EvidenceTarget<'_>) -> Result<(), Refusal> {
    if evidence.dispatch_ref <= 0 || evidence.request_fingerprint.len() != 43 {
        return Err(Refusal::Invalid);
    }
    Ok(())
}

async fn require_target_access(
    db: &mut PgConnection,
    target: &Target,
    admin: Uuid,
) -> Result<(), Refusal> {
    // Command detail also allows open reviews. A dispatched intent is no longer
    // reviewable, so recovery requires one of its recorded relationships.
    let related: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM admin_control_command_intents i
             LEFT JOIN admin_control_scheduled_commands s ON s.intent_id=i.id
             WHERE i.dispatched=$1 AND i.operation=$2 AND (
                 i.requester=$3 OR i.approved_by=$3 OR s.approval->>'approver'=$3::uuid::text
                 OR EXISTS (
                     SELECT 1 FROM audit_log
                     WHERE request_id=i.id AND action='console.command.rejected' AND actor=$3
                 )
             )
         )",
    )
    .bind(target.delivery.logical_request_id)
    .bind(target.operation.name)
    .bind(admin)
    .fetch_one(db)
    .await?;
    if related {
        Ok(())
    } else {
        Err(Refusal::Forbidden)
    }
}

async fn live_ids(
    db: &mut PgConnection,
    target: &Target,
    now: OffsetDateTime,
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT a.id FROM admin_control_recovery_authorizations a
         JOIN web_sessions s ON s.session_id=a.session_id AND s.account_id=a.admin_id
         JOIN accounts admin ON admin.id=s.account_id
         WHERE s.authorization_generation=admin.native_security_generation
         AND a.request_id=$1 AND a.dispatch_digest=$2 AND a.capability=$3 AND a.consumed_at IS NULL
         AND a.created_at<=$4 AND a.expires_at>$4
         AND least(s.idle_expires_at,s.absolute_expires_at)>$4 LIMIT 2",
    )
    .bind(target.delivery.delivery_id)
    .bind(&target.digest)
    .bind(target.operation.permission)
    .bind(now)
    .fetch_all(db)
    .await
}

async fn db_now(db: &mut PgConnection) -> Result<OffsetDateTime, sqlx::Error> {
    sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(db)
        .await
}

/// Locate the sole candidate. This hint grants no authority.
pub async fn lookup(pool: &PgPool, evidence: &EvidenceTarget<'_>) -> Result<Uuid, Refusal> {
    enabled()?;
    lookup_candidate(pool, evidence).await
}

pub(super) async fn lookup_candidate(
    pool: &PgPool,
    evidence: &EvidenceTarget<'_>,
) -> Result<Uuid, Refusal> {
    validate_evidence(evidence)?;
    let mut db = pool.acquire().await?;
    let delivery = dispatch::delivery(&mut *db, evidence.environment, evidence.dispatch_ref)
        .await?
        .ok_or(Refusal::Forbidden)?;
    let target = Target::from_delivery(delivery)?;
    if !matches(&target, evidence) {
        return Err(Refusal::Forbidden);
    }
    let now = db_now(&mut db).await?;
    let [id]: [_; 1] = live_ids(&mut db, &target, now)
        .await?
        .try_into()
        .map_err(|_| Refusal::Forbidden)?;
    Ok(id)
}

#[derive(sqlx::FromRow)]
struct Authorization {
    admin_id: Uuid,
    session_id: Uuid,
    created_at: OffsetDateTime,
    expires_at: OffsetDateTime,
    consumed_at: Option<OffsetDateTime>,
}

async fn lock_authorization(
    tx: &mut Transaction<'_, Postgres>,
    pool: &PgPool,
    evidence: &EvidenceTarget<'_>,
    id: Uuid,
) -> Result<(Target, Authorization, OffsetDateTime), Refusal> {
    validate_evidence(evidence)?;
    if id.is_nil() {
        return Err(Refusal::Invalid);
    }
    let delivery = dispatch::delivery(&mut **tx, evidence.environment, evidence.dispatch_ref)
        .await?
        .ok_or(Refusal::Forbidden)?;
    let target = lock_target(tx, delivery.logical_request_id).await?;
    if !matches(&target, evidence) {
        return Err(Refusal::Forbidden);
    }
    let owner: (Uuid, Uuid) = sqlx::query_as(
        "SELECT admin_id,session_id FROM admin_control_recovery_authorizations WHERE id=$1 AND request_id=$2",
    )
    .bind(id).bind(target.delivery.delivery_id).fetch_optional(&mut **tx).await?
    .ok_or(Refusal::Forbidden)?;
    rbac::lock_accounts_and_mutation(tx, &[owner.0]).await?;
    // Lock and revalidate the durable session before its dependent authorization.
    let proof: Option<(Vec<u8>, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT id_hash,sha256(convert_to(data->>'mfa_grant','UTF8'))
         FROM web_sessions WHERE session_id=$1 AND account_id=$2 FOR UPDATE",
    )
    .bind(owner.1)
    .bind(owner.0)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((session, Some(grant))) = proof else {
        return Err(Refusal::Forbidden);
    };
    let mut context = rbac::CheckContext::new(owner.0);
    context.mfa_verified = true;
    context.session_proof = Some(rbac::SessionProof {
        session_hash: session.try_into().map_err(|_| Refusal::Forbidden)?,
        grant_hash: grant.try_into().map_err(|_| Refusal::Forbidden)?,
    });
    let auth = rbac::Authorizer::new(pool.clone(), web::PortalIdentity::configured(pool.clone()))
        .with_game_flags(rbac::GamePermissionFlags {
            enabled: true,
            deploy: false,
        });
    for permission in
        commands::required_permissions(target.operation).map_err(|_| Refusal::Forbidden)?
    {
        auth.check_in(tx, context, permission).await?;
    }
    require_target_access(tx, &target, owner.0).await?;
    let row: Authorization = sqlx::query_as(
        "SELECT admin_id,session_id,created_at,expires_at,consumed_at
         FROM admin_control_recovery_authorizations
         WHERE id=$1 AND request_id=$2 AND dispatch_digest=$3 AND capability=$4 FOR UPDATE",
    )
    .bind(id)
    .bind(target.delivery.delivery_id)
    .bind(&target.digest)
    .bind(target.operation.permission)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Refusal::Forbidden)?;
    let now = db_now(tx).await?;
    if (row.admin_id, row.session_id) != owner || row.created_at > now || row.expires_at <= now {
        return Err(Refusal::Forbidden);
    }
    if !rbac::valid_durable_session_in(
        tx,
        owner.0,
        context.session_proof.ok_or(Refusal::Forbidden)?,
        None,
    )
    .await?
    {
        return Err(Refusal::Forbidden);
    }
    Ok((target, row, now))
}

/// Mark this authorization single-use. The grant writer must retain the same
/// transaction and roll back on either refusal or failed grant insertion.
/// Call before locking grant/outcome rows, after the verified dispatch fences.
pub async fn consume(
    tx: &mut Transaction<'_, Postgres>,
    pool: &PgPool,
    evidence: &EvidenceTarget<'_>,
    id: Uuid,
) -> Result<OffsetDateTime, Refusal> {
    enabled()?;
    consume_candidate(tx, pool, evidence, id).await
}

pub(super) async fn consume_candidate(
    tx: &mut Transaction<'_, Postgres>,
    pool: &PgPool,
    evidence: &EvidenceTarget<'_>,
    id: Uuid,
) -> Result<OffsetDateTime, Refusal> {
    let (target, row, now) = lock_authorization(tx, pool, evidence, id).await?;
    if row.consumed_at.is_some() || live_ids(tx, &target, now).await? != [id] {
        return Err(Refusal::Forbidden);
    }
    sqlx::query("UPDATE admin_control_recovery_authorizations SET consumed_at=$2 WHERE id=$1")
        .bind(id)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    Ok(row.expires_at)
}

/// Recheck the grant's originating authorization before acceptance or disclosure.
/// Keep these locks through the caller's grant and outcome checks.
pub async fn check_consumed(
    tx: &mut Transaction<'_, Postgres>,
    pool: &PgPool,
    evidence: &EvidenceTarget<'_>,
    id: Uuid,
) -> Result<OffsetDateTime, Refusal> {
    enabled()?;
    check_candidate(tx, pool, evidence, id).await
}

pub(super) async fn check_candidate(
    tx: &mut Transaction<'_, Postgres>,
    pool: &PgPool,
    evidence: &EvidenceTarget<'_>,
    id: Uuid,
) -> Result<OffsetDateTime, Refusal> {
    let (_, row, now) = lock_authorization(tx, pool, evidence, id).await?;
    if !row.consumed_at.is_some_and(|at| at <= now) {
        return Err(Refusal::Forbidden);
    }
    Ok(row.expires_at)
}

async fn prune(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let deleted = sqlx::query(
        "WITH expired AS (
            SELECT id FROM admin_control_recovery_authorizations
            WHERE expires_at<=statement_timestamp()-interval '23 hours'
            ORDER BY expires_at LIMIT 1000 FOR UPDATE SKIP LOCKED
         )
         DELETE FROM admin_control_recovery_authorizations a USING expired
         WHERE a.id=expired.id",
    )
    .execute(pool)
    .await?;
    Ok(deleted.rows_affected())
}

/// Start the bounded retention sweep with the console's other command jobs.
pub(crate) fn start_retention(pool: PgPool) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            interval.tick().await;
            loop {
                match prune(&pool).await {
                    Ok(count) if count < 1000 => break,
                    Ok(_) => tokio::task::yield_now().await,
                    Err(error) => {
                        tracing::warn!(%error, "recovery authorization retention failed");
                        break;
                    }
                }
            }
        }
    });
}
