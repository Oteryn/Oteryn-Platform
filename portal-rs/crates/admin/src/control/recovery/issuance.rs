use super::{Error, dispatch, signer, store};
use serde_json::Value;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

#[derive(Debug)]
pub(in crate::control) struct Issuance {
    pub(in crate::control) request: Value,
    pub(in crate::control) original_agent: String,
    pub(in crate::control) original_epoch: i64,
    pub(in crate::control) delivered_event: Uuid,
    pub(in crate::control) signing_event: Option<Uuid>,
    pub(in crate::control) route: String,
}

#[derive(sqlx::FromRow)]
struct DeliveredAudit {
    id: Uuid,
    after: Value,
    before: Value,
    actor: Option<Uuid>,
    target: String,
}

pub(in crate::control) async fn lookup_bare(
    tx: &mut Transaction<'_, Postgres>,
    env: &str,
    id: Uuid,
    historical: bool,
) -> Result<Issuance, Error> {
    lookup_bare_with_route(tx, env, id, historical, None).await
}

/// The caller must verify the historical statement and bind its route to this
/// exact issuance, including the signed Node selector and the original epoch.
pub(in crate::control) async fn lookup_bare_with_route(
    tx: &mut Transaction<'_, Postgres>,
    env: &str,
    id: Uuid,
    historical: bool,
    historical_route: Option<&str>,
) -> Result<Issuance, Error> {
    dispatch::lock_request(tx, id).await?;
    let work: store::Request =
        sqlx::query_as("SELECT * FROM admin_control_requests WHERE request_id=$1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(Error::Missing)?;
    if work.delivered_at.is_none() || dispatch::negotiated_delivery_exists(tx, id).await? {
        return Err(Error::Missing);
    }
    let original_agent = work
        .agent_id
        .clone()
        .filter(|agent| dispatch::valid_id(agent))
        .ok_or(Error::Missing)?;
    let delivered: Vec<DeliveredAudit> = sqlx::query_as(
        "SELECT id, after, before, actor, target FROM audit_log
         WHERE request_id=$1 AND action='admin.control.transition'
           AND after->>'status'='delivered' LIMIT 2",
    )
    .bind(id)
    .fetch_all(&mut **tx)
    .await?;
    let [audit] = delivered.as_slice() else {
        return Err(Error::Missing);
    };
    if audit.before["status"] != "queued" || audit.actor.is_some() || audit.target != id.to_string()
    {
        return Err(Error::Missing);
    }
    let original_epoch = audit
        .after
        .get("owner_epoch")
        .and_then(Value::as_i64)
        .filter(|epoch| (1..=dispatch::MAX_EPOCH).contains(epoch))
        .ok_or(Error::Missing)?;
    let request = dispatch::signed_request(&work.canonical_envelope, &work.signature)?;
    dispatch::exact_bytes(&request)?;
    let signed: signer::RequestEnvelope =
        serde_json::from_value(request.clone()).map_err(|_| Error::Conflict)?;
    if signed.contract != "oteryn.admin-control.v1"
        || signed.request_id != id
        || signed.admin_operation_id != work.admin_operation_id
        || signed.operation != work.operation
        || i32::try_from(signed.operation_version) != Ok(work.operation_version)
        || request["kind"] != work.kind.as_str()
        || signed.params.0 != work.params
        || signed.dry_run != work.dry_run
        || request["target"] != serde_json::to_value(&work.target).map_err(|_| Error::Conflict)?
        || signer::adm_x1_signing_bytes(&request).map_err(|_| Error::Conflict)?
            != work.canonical_envelope
    {
        return Err(Error::Conflict);
    }
    let signing_event = if !super::super::result_schema::qualified_read(&work) {
        let audits: Vec<(Uuid, Option<Uuid>, String)> = sqlx::query_as(
            "SELECT id, actor, target FROM audit_log
             WHERE request_id=$1 AND action='admin.control.phase2.signed' LIMIT 2",
        )
        .bind(id)
        .fetch_all(&mut **tx)
        .await?;
        let [(audit, actor, target)] = audits.as_slice() else {
            return Err(Error::Missing);
        };
        if *actor != Some(work.actor)
            || *target != id.to_string()
            || work.operation_version
                != super::super::result_schema::request_version(&work.operation, &work.params)
            || !super::super::result_schema::has_phase2_schemas(&work.operation)
        {
            return Err(Error::Missing);
        }
        Some(*audit)
    } else {
        None
    };
    let route = match (&work.target.0.world_id, &work.target.0.node_id) {
        (Some(world), _) if dispatch::canonical_uuid_v7(world) => format!("world/{world}"),
        (None, Some(_)) if historical => historical_route
            .filter(|route| {
                route
                    .strip_prefix("world/")
                    .is_some_and(dispatch::canonical_uuid_v7)
            })
            .ok_or(Error::Missing)?
            .to_owned(),
        (None, None)
            if super::super::catalog::global_read(&work.operation)
                || super::super::catalog::global_alerts(&work.operation, &work.target.0)
                || (historical && work.operation == "sanction.ban.account") =>
        {
            "global".into()
        }
        _ => return Err(Error::Missing),
    };
    if dispatch::route_owner(&mut **tx, env, &route)
        .await?
        .is_none()
    {
        return Err(Error::Missing);
    }
    let now = super::super::retention::db_now(tx).await?;
    if super::super::retention::bare_mapping_expired(tx, id, now).await? {
        return Err(Error::Missing);
    }
    Ok(Issuance {
        request,
        original_agent,
        original_epoch,
        delivered_event: audit.id,
        signing_event,
        route,
    })
}
