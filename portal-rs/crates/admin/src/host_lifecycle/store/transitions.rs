//! `stop` and `restart` after their dry run: the host's preview, the approval by a
//! second administrator and the real command. The host's preview lives for at most
//! 120 seconds, so all of it happens within that time or starts again.
use super::{
    CheckContext, Error, MutationCheck, Permission, PgConnection, PgPool, Postgres, Settings,
    Transaction, Uuid, enforcement_step_up, expire, json, lock_host, now, open_command, rbac,
    record, unresolved, wire,
};

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Preview {
    pub command_id: String,
    pub node_id: String,
    pub verb: String,
    pub drain_receipt: String,
    pub reason: String,
    pub requester: Uuid,
    pub digest: String,
    pub expected_revision: String,
    pub affected_world_id: Option<String>,
    pub active_sessions: i64,
    pub expires_at: i64,
    pub approval_id: Option<String>,
    pub approver: Option<Uuid>,
    pub approved_at: Option<i64>,
}

/// Keep a preview from a verified receipt. It ends when the host says so, and at
/// the latest one preview lifetime after it arrived.
pub(super) async fn store(
    tx: &mut Transaction<'_, Postgres>,
    requester: Uuid,
    impact: &wire::Impact,
    at: i64,
) -> Result<(), Error> {
    let number = |value: u64| i64::try_from(value).map_err(|_| Error::Malformed);
    let ends = at.saturating_add(number(wire::PREVIEW_SECONDS)?);
    sqlx::query(
        "INSERT INTO admin_host_lifecycle_previews
           (command_id,host_id,requester,digest,expected_revision,affected_world_id,
            active_sessions,expires_at)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8)",
    )
    .bind(&impact.command_id)
    .bind(&impact.host_id)
    .bind(requester)
    .bind(impact.digest.to_string())
    .bind(impact.expected_revision.to_string())
    .bind(&impact.affected_world_id)
    .bind(number(impact.active_sessions)?)
    .bind(number(impact.expires_at)?.min(ends))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The newest preview of this node that has not ended and allowed no command yet.
pub(super) async fn current(
    connection: &mut PgConnection,
    host_id: &str,
    node_id: &str,
    at: i64,
) -> Result<Option<Preview>, sqlx::Error> {
    sqlx::query_as(
        "SELECT p.command_id,c.node_id,c.verb,c.drain_receipt,c.reason,p.requester,p.digest,
                p.expected_revision,p.affected_world_id,p.active_sessions,p.expires_at,
                p.approval_id,p.approver,p.approved_at
           FROM admin_host_lifecycle_previews p
           JOIN admin_host_lifecycle_commands c ON c.command_id=p.command_id
          WHERE p.host_id=$1 AND c.node_id=$2 AND p.expires_at>$3
            AND NOT EXISTS(SELECT 1 FROM admin_host_lifecycle_commands e
              WHERE e.preview_command_id=p.command_id)
          ORDER BY c.seq DESC,p.command_id DESC LIMIT 1",
    )
    .bind(host_id)
    .bind(node_id)
    .bind(at)
    .fetch_optional(connection)
    .await
}

/// Authorize, demand a fresh step-up, lock the host and return the time, the
/// step-up time and the current preview if it is the one the administrator saw.
async fn seen(
    tx: &mut Transaction<'_, Postgres>,
    authority: &dyn MutationCheck,
    context: CheckContext,
    settings: &Settings,
    preview_id: &str,
    digest: &str,
) -> Result<(i64, i64, Preview), Error> {
    rbac::mutation_budget(tx).await?;
    rbac::authorize_mutation(
        tx,
        &[],
        authority,
        context,
        &[Permission::Access, Permission::ManageHostLifecycle],
    )
    .await?;
    if !settings.transitions {
        return Err(Error::Unavailable);
    }
    let step_up_at = enforcement_step_up::current_timestamp(tx, context)
        .await?
        .ok_or(Error::StepUp)?;
    lock_host(tx, &settings.host_id).await?;
    let at = now(tx).await?;
    let preview = current(tx, &settings.host_id, &settings.node_id, at)
        .await?
        .filter(|preview| preview.command_id == preview_id && preview.digest == digest)
        .ok_or(Error::PreviewStale)?;
    Ok((at, step_up_at, preview))
}

/// Approve exactly the preview `digest` names. The approver is another
/// administrator than its requester and confirms their own identity.
pub async fn approve(
    pool: &PgPool,
    authority: &dyn MutationCheck,
    context: CheckContext,
    settings: &Settings,
    preview_id: &str,
    digest: &str,
) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    let (at, _, preview) = seen(&mut tx, authority, context, settings, preview_id, digest).await?;
    if preview.requester == context.account {
        return Err(Error::OwnApproval);
    }
    if preview.approver.is_some() {
        return Err(Error::Conflict);
    }
    let approval_id = Uuid::now_v7().to_string();
    sqlx::query(
        "UPDATE admin_host_lifecycle_previews SET approval_id=$2,approver=$3,approved_at=$4
          WHERE command_id=$1",
    )
    .bind(preview_id)
    .bind(&approval_id)
    .bind(context.account)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    record(
        &mut tx,
        Some(context.account),
        "admin.host.preview.approved",
        preview_id,
        json!({
            "host_id": settings.host_id,
            "node_id": settings.node_id,
            "verb": preview.verb,
            "requester": preview.requester,
            "preview_digest": digest,
            "approval_id": approval_id,
        }),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// The real run of an approved preview. `confirmation` is the typed node identifier.
#[derive(Debug)]
pub struct Execution<'a> {
    pub preview_id: &'a str,
    pub digest: &'a str,
    pub confirmation: Option<&'a str>,
}

/// Record the real `stop` or `restart` under the preview's requester, action and
/// reason. Its approval is the one of the preview; none can be named here.
pub async fn execute(
    pool: &PgPool,
    authority: &dyn MutationCheck,
    context: CheckContext,
    settings: &Settings,
    execution: Execution<'_>,
) -> Result<String, Error> {
    let mut tx = pool.begin().await?;
    let (at, step_up_at, preview) = seen(
        &mut tx,
        authority,
        context,
        settings,
        execution.preview_id,
        execution.digest,
    )
    .await?;
    if preview.requester != context.account {
        return Err(Error::Denied);
    }
    if execution.confirmation != Some(settings.node_id.as_str()) {
        return Err(Error::Confirmation);
    }
    if preview.approver.is_none() {
        return Err(Error::ApprovalMissing);
    }
    expire(&mut tx, &settings.host_id, at).await?;
    if open_command(&mut tx, &settings.host_id).await? {
        return Err(Error::Busy);
    }
    if unresolved(&mut tx, &settings.host_id).await? {
        return Err(Error::Unresolved);
    }
    let command_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO admin_host_lifecycle_commands
           (command_id,host_id,node_id,verb,reason,requester,step_up_at,requested_at,
            drain_receipt,preview_command_id,preview_digest,approval_id,approver,approved_at)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)",
    )
    .bind(&command_id)
    .bind(&settings.host_id)
    .bind(&settings.node_id)
    .bind(&preview.verb)
    .bind(&preview.reason)
    .bind(context.account)
    .bind(step_up_at)
    .bind(at)
    .bind(&preview.drain_receipt)
    .bind(&preview.command_id)
    .bind(&preview.digest)
    .bind(&preview.approval_id)
    .bind(preview.approver)
    .bind(preview.approved_at)
    .execute(&mut *tx)
    .await?;
    record(
        &mut tx,
        Some(context.account),
        "admin.host.command.requested",
        &command_id,
        json!({
            "host_id": settings.host_id,
            "node_id": settings.node_id,
            "verb": preview.verb,
            "dry_run": false,
            "drain_receipt": preview.drain_receipt,
            "preview": preview.command_id,
            "preview_digest": preview.digest,
            "approver": preview.approver,
            "approval_id": preview.approval_id,
            "reason": preview.reason,
        }),
    )
    .await?;
    tx.commit().await?;
    Ok(command_id)
}
