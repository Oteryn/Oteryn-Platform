//! Scheduled execution uses two authenticated Game dry runs. Only the second
//! matching preview can release the original command intent for delivery.
use super::*;

#[derive(sqlx::FromRow)]
pub(crate) struct Schedule {
    pub due_at: OffsetDateTime,
    next_check_at: OffsetDateTime,
    pub preview_id: Option<Uuid>,
    recheck_id: Option<Uuid>,
    pub approval: Option<Json<Approval>>,
    approval_expires_at: Option<OffsetDateTime>,
    pub state: String,
    pub issue: Option<String>,
}

impl Schedule {
    pub(crate) fn awaiting_approval(&self, intent: &Intent, now: OffsetDateTime) -> bool {
        self.state == "pending"
            && self.preview_id.is_some()
            && intent.reason.is_some()
            && intent.dispatched.is_none()
            && self.due_at > now
            && intent.created_at + Duration::minutes(15) > now
            && intent.has_fresh_step(now)
            && self.approval.is_none()
    }

    pub(super) fn pending_for(&self, intent: &Intent, viewer: Uuid, now: OffsetDateTime) -> bool {
        intent.ready_for_review(viewer, now) && self.awaiting_approval(intent, now)
    }

    pub fn cancellable(&self) -> bool {
        matches!(self.state.as_str(), "pending" | "scheduled")
            && self.due_at > OffsetDateTime::now_utc()
    }
}

const SCHEDULE: &str = "SELECT * FROM admin_control_scheduled_commands WHERE intent_id=$1";

impl Commands {
    pub(super) async fn create_schedule(
        &self,
        tx: &mut Tx<'_>,
        id: Uuid,
        due: OffsetDateTime,
    ) -> Result<(), CommandError> {
        if sqlx::query(
            "INSERT INTO admin_control_scheduled_commands (intent_id,due_at,next_check_at)
            SELECT $1,$2,$2 WHERE $2>clock_timestamp()
              AND $2<date_trunc('second',clock_timestamp())+interval '5 minutes'",
        )
        .bind(id)
        .bind(due)
        .execute(&mut **tx)
        .await?
        .rows_affected()
            != 1
        {
            return Err(Error::InvalidInput.into());
        }
        Ok(())
    }

    pub async fn schedule(&self, id: Uuid) -> Result<Option<Schedule>, CommandError> {
        self.enabled()?;
        Ok(sqlx::query_as(SCHEDULE)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?)
    }

    pub(crate) async fn approval_preview(
        &self,
        intent: &Intent,
        schedule: Option<&Schedule>,
    ) -> Result<Option<(Value, String)>, CommandError> {
        let Some(id) = self.initial_preview_id(intent.id, schedule).await? else {
            return Ok(None);
        };
        let mut connection = self.pool.acquire().await?;
        let Some(receipt) = preview_receipt(&mut connection, id).await? else {
            return Ok(None);
        };
        let digest = digest_hex(&preview_digest(intent, schedule, &receipt)?);
        Ok(Some((
            json!({"preview": receipt.preview, "effective_revision": receipt.revision}),
            digest,
        )))
    }

    pub(crate) async fn initial_preview_id(
        &self,
        intent: Uuid,
        schedule: Option<&Schedule>,
    ) -> Result<Option<Uuid>, Error> {
        match schedule {
            Some(schedule) => Ok(schedule.preview_id),
            None => immediate_preview_id(&self.pool, intent).await,
        }
    }

    pub(crate) async fn reviewable_schedule(
        &self,
        intent: &Intent,
        schedule: &Schedule,
    ) -> Result<bool, CommandError> {
        if !schedule.awaiting_approval(intent, OffsetDateTime::now_utc()) {
            return Ok(false);
        }
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        let now = db_now(&mut tx).await?;
        if intent.operation == "node.drain" {
            let Ok(op) = self.operation("node.drain") else {
                return Ok(false);
            };
            match self
                .require_drain_owner(&mut tx, op, &intent.target.0)
                .await
            {
                Ok(()) => (),
                Err(Error::Unavailable) => return Ok(false),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(schedule.awaiting_approval(intent, now)
            && preview_receipt(&mut tx, schedule.preview_id.ok_or(Error::Conflict)?)
                .await?
                .is_some())
    }

    pub(super) async fn schedule_in(
        tx: &mut Tx<'_>,
        id: Uuid,
    ) -> Result<Option<Schedule>, sqlx::Error> {
        sqlx::query_as(
            "SELECT * FROM admin_control_scheduled_commands WHERE intent_id=$1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
    }

    pub(super) async fn advance_schedule(
        &self,
        tx: &mut Tx<'_>,
        context: CheckContext,
        mut intent: Intent,
        op: &catalog::GameOperation,
        schedule: Schedule,
        decision: (Action, Review),
    ) -> Result<(), CommandError> {
        let (action, review) = decision;
        let id = intent.id;
        let now = db_now(tx).await?;
        let requester = context.account == intent.requester;
        if matches!(action, Action::Approve) && requester {
            return Err(Error::SelfApproval.into());
        }
        if let Action::Cancel = action {
            if !requester {
                return Err(CommandError::Denied);
            }
            if schedule.state == "cancelled" {
                return Ok(());
            }
            if now >= schedule.due_at || !matches!(schedule.state.as_str(), "pending" | "scheduled")
            {
                return Err(Error::Conflict.into());
            }
            sqlx::query(
                "UPDATE admin_control_scheduled_commands SET state='cancelled' WHERE intent_id=$1",
            )
            .bind(id)
            .execute(&mut **tx)
            .await?;
            return command_audit(
                tx,
                id,
                context.account,
                "console.command.cancelled",
                json!({"due_at": stamp(schedule.due_at)?}),
            )
            .await
            .map_err(Into::into);
        }
        if let Action::Approve = action
            && schedule
                .approval
                .as_ref()
                .is_some_and(|a| a.approver == context.account)
            && matches!(schedule.state.as_str(), "scheduled" | "executed")
        {
            return Ok(());
        }
        if schedule.state != "pending"
            || now >= schedule.due_at
            || now >= intent.created_at + Duration::minutes(15)
        {
            return Err(CommandError::Expired);
        }
        if !generic_command(op) && world_preview(&mut **tx, id).await?.is_none() {
            return Err(Error::Conflict.into());
        }
        self.check_live_agent(tx, op, &intent.target.0).await?;
        match action {
            Action::Confirm(reason) => {
                if !requester {
                    return Err(Error::NotFound.into());
                }
                if let Some(saved) = intent.reason.as_ref() {
                    return if saved.0 == reason {
                        Ok(())
                    } else {
                        Err(Error::Conflict.into())
                    };
                }
                validate_reason(op, &reason, &intent.params)?;
                let actor = actor_evidence(self, id, tx, context, op).await?;
                let preview_id = Uuid::now_v7();
                sqlx::query("UPDATE admin_control_command_intents SET reason=$2,requester_evidence=$3 WHERE id=$1")
                    .bind(id).bind(Json(&reason)).bind(Json(&actor)).execute(&mut **tx).await?;
                command_audit(
                    tx,
                    id,
                    context.account,
                    "console.command.confirmed",
                    json!({"reason": reason,"actor":actor,"preview_id":preview_id}),
                )
                .await?;
                intent.reason = Some(Json(reason));
                intent.requester_evidence = Some(Json(actor));
                self.dispatch(tx, &intent, op, None, preview_id).await?;
                sqlx::query(
                    "UPDATE admin_control_scheduled_commands SET preview_id=$2 WHERE intent_id=$1",
                )
                .bind(id)
                .bind(preview_id)
                .execute(&mut **tx)
                .await?;
            }
            Action::Approve => {
                self.check_live_agent(tx, op, &intent.target.0).await?;
                let auth = self.authorizer();
                for scope in required_permissions(op)? {
                    auth.check_subject_in(tx, intent.requester, scope).await?;
                }
                let original = &intent.requester_evidence.as_ref().ok_or(Error::Conflict)?.0;
                if !fresh_step(original.step_up_at.as_deref(), now) {
                    return Err(CommandError::Expired);
                }
                let actor = actor_evidence(self, id, tx, context, op).await?;
                self.check_live_agent(tx, op, &intent.target.0).await?;
                let deadline = step_deadline(original.step_up_at.as_deref())
                    .zip(step_deadline(actor.step_up_at.as_deref()))
                    .map(|(requester, approver)| requester.min(approver))
                    .filter(|deadline| schedule.due_at < *deadline)
                    .ok_or(CommandError::Expired)?;
                self.require_drain_owner(tx, op, &intent.target.0).await?;
                ownership_lock(tx, true).await?;
                let receipt = preview_receipt(tx, schedule.preview_id.ok_or(Error::Conflict)?)
                    .await?
                    .ok_or(Error::Unavailable)?;
                let reviewed = preview_digest(&intent, Some(&schedule), &receipt)?;
                review.check_digest(&digest_hex(&reviewed))?;
                let approval = Approval {
                    approval_id: Uuid::now_v7(),
                    approver: context.account,
                    approved_at: now.replace_nanosecond(0).map_err(|_| Error::InvalidInput)?,
                    preview_digest: reviewed,
                    decision: Decision::Approved,
                };
                let fresh_deadline =
                    approval_deadline(original, &actor, now).ok_or(CommandError::Expired)?;
                let deadline = deadline.min(fresh_deadline);
                sqlx::query(
                    "UPDATE admin_control_scheduled_commands
                    SET approval=$2,approval_expires_at=$3,state='scheduled' WHERE intent_id=$1",
                )
                .bind(id)
                .bind(Json(&approval))
                .bind(deadline)
                .execute(&mut **tx)
                .await?;
                command_audit(
                    tx,
                    id,
                    context.account,
                    "console.command.approved",
                    json!({"approval":approval,"actor":actor,"due_at":stamp(schedule.due_at)?}),
                )
                .await?;
            }
            Action::Execute | Action::Reject => return Err(Error::NotFound.into()),
            Action::Cancel => return Err(Error::Conflict.into()),
        }
        Ok(())
    }

    pub fn start_scheduler(self) {
        if self.enabled().is_err() || self.signer.is_none() {
            return;
        }
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                if self.pool.is_closed() {
                    break;
                }
                if let Err(error) = self.tick().await {
                    tracing::warn!(%error, "admin command scheduler tick failed");
                }
            }
        });
    }

    pub(super) async fn tick(&self) -> Result<(), CommandError> {
        self.enabled()?;
        let rows: Vec<(Uuid, Uuid, Uuid)> = sqlx::query_as(
            "SELECT i.id,i.requester,(s.approval->>'approver')::uuid
             FROM admin_control_scheduled_commands s JOIN admin_control_command_intents i ON i.id=s.intent_id
             WHERE s.state='scheduled' AND s.next_check_at<=clock_timestamp()
             ORDER BY s.next_check_at,s.intent_id LIMIT 32")
            .fetch_all(&self.pool).await?;
        for (id, requester, approver) in rows {
            if let Err(error) = self.run_due(id, requester, approver).await {
                tracing::warn!(%id, %error, "scheduled admin command check failed");
                if let Err(error) = sqlx::query(
                    "UPDATE admin_control_scheduled_commands
                     SET next_check_at=clock_timestamp()+interval '5 seconds',issue='commands-schedule-preview-unavailable'
                     WHERE intent_id=$1 AND state='scheduled' AND next_check_at<=clock_timestamp()",
                ).bind(id).execute(&self.pool).await {
                    tracing::warn!(%id, %error, "admin command retry could not be deferred");
                }
            }
        }
        Ok(())
    }

    async fn run_due(&self, id: Uuid, requester: Uuid, approver: Uuid) -> Result<(), CommandError> {
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        // Match channel admission: ownership precedes account, RBAC and intent locks.
        ownership_lock(&mut tx, true).await?;
        rbac::lock_accounts_and_mutation(&mut tx, &[requester, approver]).await?;
        let mut intent: Intent =
            sqlx::query_as("SELECT i.*, NULL::uuid AS rejected_by, false AS cancelled FROM admin_control_command_intents i WHERE id=$1 FOR UPDATE")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        let schedule = Self::schedule_in(&mut tx, id)
            .await?
            .ok_or(Error::NotFound)?;
        let now = db_now(&mut tx).await?;
        if schedule.state != "scheduled" || now < schedule.due_at || now < schedule.next_check_at {
            return Ok(());
        }
        let approval = schedule.approval.as_ref().ok_or(Error::Conflict)?.0.clone();
        if approval.approver != approver || requester == approver || intent.requester != requester {
            return Err(Error::Conflict.into());
        }
        if schedule
            .approval_expires_at
            .is_none_or(|deadline| deadline <= now)
        {
            return reconfirm(tx, &intent, "commands-schedule-authorization-expired").await;
        }
        let op = match self.operation(&intent.operation) {
            Ok(op) => op,
            Err(Error::Disabled) => {
                return reconfirm(tx, &intent, "commands-schedule-disabled").await;
            }
            Err(e) => return Err(e.into()),
        };
        if !generic_command(op) && world_preview(&mut *tx, id).await?.is_none() {
            return reconfirm(tx, &intent, "commands-schedule-changed").await;
        }
        let evidence = &intent.requester_evidence.as_ref().ok_or(Error::Conflict)?.0;
        if !authorization_current(evidence.step_up_at.as_deref(), approval.approved_at, now)
            || !schedule_authorized_at(op.minimum, evidence, approval.approved_at, now)
            || !schedule_authorized(&intent, &approval, now)
            || !fresh_phase2_authorization(
                op.minimum,
                evidence,
                std::slice::from_ref(&approval),
                db_now(&mut tx).await?,
            )
        {
            return reconfirm(tx, &intent, "commands-schedule-authorization-expired").await;
        }
        if intent.operation == "node.drain"
            && !schedule_authorization_current(&intent, &approval, now)
        {
            return reconfirm(tx, &intent, "commands-schedule-authorization-expired").await;
        }
        let auth = self.authorizer();
        for account in [approver, requester] {
            for scope in required_permissions(op)? {
                match auth.check_subject_in(&mut tx, account, scope).await {
                    Ok(()) => (),
                    Err(rbac::Error::Denied) => {
                        return reconfirm(tx, &intent, "commands-schedule-scope").await;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        }
        if let Err(error) = self.check_live_agent(&mut tx, op, &intent.target.0).await {
            return match error {
                CommandError::Unavailable(_) | CommandError::Store(Error::Unavailable) => {
                    reconfirm(tx, &intent, "commands-agent-unavailable").await
                }
                _ => Err(error),
            };
        }
        let now = db_now(&mut tx).await?;
        if schedule
            .approval_expires_at
            .is_none_or(|deadline| deadline <= now)
        {
            return reconfirm(tx, &intent, "commands-schedule-authorization-expired").await;
        }
        let Some(recheck) = schedule.recheck_id else {
            let recheck = Uuid::now_v7();
            match self.dispatch(&mut tx, &intent, op, None, recheck).await {
                Ok(()) => (),
                Err(error) if schedule_owner_unavailable(&error) => {
                    return reconfirm(tx, &intent, "commands-agent-unavailable").await;
                }
                Err(error) => return Err(error),
            }
            sqlx::query("UPDATE admin_control_scheduled_commands SET recheck_id=$2,next_check_at=clock_timestamp()+interval '2 seconds',issue=NULL WHERE intent_id=$1")
                .bind(id).bind(recheck).execute(&mut *tx).await?;
            tx.commit().await?;
            return Ok(());
        };
        if let Some(receipt) = preview_receipt(&mut tx, recheck).await? {
            if preview_digest(&intent, Some(&schedule), &receipt)? != approval.preview_digest {
                return reconfirm(tx, &intent, "commands-schedule-changed").await;
            }
            // Forward the Game digest through the existing execution parameter
            // so an agent that fences execution can verify its own preview.
            intent.params["preview_digest"] = receipt.preview["digest"].clone();
            match self.dispatch(&mut tx, &intent, op, Some(approval), id).await {
                Ok(()) => (),
                Err(error) if schedule_owner_unavailable(&error) => {
                    return reconfirm(tx, &intent, "commands-agent-unavailable").await;
                }
                Err(error) => return Err(error),
            }
            sqlx::query("UPDATE admin_control_scheduled_commands SET state='executed',issue=NULL WHERE intent_id=$1")
                .bind(id).execute(&mut *tx).await?;
            command_audit(&mut tx,id,requester,"console.command.schedule_dispatched",json!({"recheck_id":recheck,"agent_id":receipt.agent_id,"owner_epoch":receipt.owner_epoch.to_string()})).await?;
        } else if sqlx::query_scalar::<_, bool>(
            "SELECT expires_at<=clock_timestamp() OR status IN ('failed','rejected','cancelled','expired','succeeded')
             FROM admin_control_requests WHERE request_id=$1")
            .bind(recheck).fetch_one(&mut *tx).await?
        {
            return reconfirm(tx, &intent, "commands-schedule-preview-unavailable").await;
        } else {
            sqlx::query("UPDATE admin_control_scheduled_commands SET next_check_at=clock_timestamp()+interval '2 seconds',issue=NULL WHERE intent_id=$1")
                .bind(id).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

fn approval_deadline(
    requester: &signer::Actor,
    reviewer: &signer::Actor,
    now: OffsetDateTime,
) -> Option<OffsetDateTime> {
    let deadline = |actor: &signer::Actor| {
        let step = actor.step_up_at.as_deref()?;
        fresh_step(Some(step), now).then_some(())?;
        Some(OffsetDateTime::parse(step, &Rfc3339).ok()? + Duration::minutes(5))
    };
    Some(deadline(requester)?.min(deadline(reviewer)?))
}

/// Under shared ownership, lock all participants before selecting requests.
/// A schedule queued after discovery is considered next poll.
pub(in crate::control) async fn authorize_delivery(
    tx: &mut Tx<'_>,
    pool: &PgPool,
    agent: &str,
    epoch: i64,
    limit: u32,
) -> Result<(Vec<Uuid>, Vec<(Uuid, &'static str)>), Error> {
    let candidates: Vec<(Uuid, Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT r.request_id,i.requester,(s.approval->>'approver')::uuid,r.operation
         FROM admin_control_requests r
         JOIN admin_control_scheduled_commands s ON s.intent_id=r.request_id
         JOIN admin_control_command_intents i ON i.id=s.intent_id
         WHERE r.status='queued' AND r.expires_at>clock_timestamp() AND s.state='executed'
         AND EXISTS (SELECT 1 FROM audit_log e WHERE e.request_id=r.request_id
             AND e.action='console.command.schedule_dispatched'
             AND e.after->>'agent_id'=$1 AND e.after->>'owner_epoch'=$2::text)
         ORDER BY r.issued_at,r.request_id LIMIT $3",
    )
    .bind(agent)
    .bind(epoch.to_string())
    .bind(i64::from(limit))
    .fetch_all(&mut **tx)
    .await?;
    if candidates.is_empty() {
        return Ok((vec![], vec![]));
    }
    let participants: Vec<_> = candidates
        .iter()
        .flat_map(|(_, requester, reviewer, _)| [*requester, *reviewer])
        .collect();
    rbac::lock_accounts_and_mutation(tx, &participants).await?;
    let auth = rbac::Authorizer::new(pool.clone(), web::PortalIdentity::configured(pool.clone()));
    let mut eligible = Vec::new();
    let mut blocked = Vec::new();
    for (id, requester, reviewer, operation) in candidates {
        let op = catalog::phase2_operation(&operation).ok_or(Error::InvalidInput)?;
        let scopes = required_permissions(op)?;
        let approved: bool = sqlx::query_scalar(
            "SELECT approval_expires_at>clock_timestamp() FROM admin_control_scheduled_commands WHERE intent_id=$1",
        ).bind(id).fetch_one(&mut **tx).await?;
        if !approved {
            blocked.push((id, "commands-schedule-authorization-expired"));
            continue;
        }
        let mut authorized = requester != reviewer;
        for account in [requester, reviewer] {
            for scope in &scopes {
                match auth.check_subject_in(tx, account, *scope).await {
                    Ok(()) => (),
                    Err(rbac::Error::Denied) => authorized = false,
                    Err(_) => return Err(Error::Unavailable),
                }
            }
        }
        if authorized {
            eligible.push(id);
        } else {
            blocked.push((id, "commands-schedule-scope"));
        }
    }
    Ok((eligible, blocked))
}

pub(in crate::control) async fn block_delivery(
    tx: &mut Tx<'_>,
    id: Uuid,
    reason: &str,
) -> Result<(), Error> {
    let requester: Option<Uuid> = sqlx::query_scalar(
        "UPDATE admin_control_requests SET status='cancelled',updated_at=clock_timestamp()
         WHERE request_id=$1 AND status='queued' RETURNING actor",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(requester) = requester {
        sqlx::query(
            "UPDATE admin_control_scheduled_commands SET state='needs-reconfirmation',issue=$2
                     WHERE intent_id=$1",
        )
        .bind(id)
        .bind(reason)
        .execute(&mut **tx)
        .await?;
        command_audit(
            tx,
            id,
            requester,
            "console.command.schedule_blocked",
            json!({"reason":reason}),
        )
        .await?;
    }
    Ok(())
}

fn step_deadline(proof: Option<&str>) -> Option<OffsetDateTime> {
    proof
        .and_then(|stamp| OffsetDateTime::parse(stamp, &Rfc3339).ok())
        .and_then(|at| at.checked_add(Duration::minutes(5)))
}

fn schedule_authorization_current(
    intent: &Intent,
    approval: &Approval,
    now: OffsetDateTime,
) -> bool {
    authorization_current(
        intent
            .requester_evidence
            .as_ref()
            .and_then(|actor| actor.step_up_at.as_deref()),
        approval.approved_at,
        now,
    )
}

fn schedule_owner_unavailable(error: &CommandError) -> bool {
    matches!(
        error,
        CommandError::Unavailable(_) | CommandError::Store(Error::Unavailable)
    )
}

pub(super) fn schedule_authorized(
    intent: &Intent,
    approval: &Approval,
    now: OffsetDateTime,
) -> bool {
    approval.approved_at <= now
        && approval.approver != intent.requester
        && now - approval.approved_at < Duration::minutes(30)
        && intent
            .requester_evidence
            .as_ref()
            .is_some_and(|actor| fresh_step(actor.step_up_at.as_deref(), now))
}

pub(super) fn schedule_authorized_at(
    risk: signer::RiskClass,
    requester: &signer::Actor,
    approved_at: OffsetDateTime,
    at: OffsetDateTime,
) -> bool {
    approved_at <= at
        && at - approved_at < Duration::minutes(15)
        && (risk < signer::RiskClass::R3 || fresh_step(requester.step_up_at.as_deref(), at))
}

fn authorization_current(
    step: Option<&str>,
    approved_at: OffsetDateTime,
    now: OffsetDateTime,
) -> bool {
    fresh_step(step, now) && approved_at <= now && now - approved_at < Duration::minutes(5)
}

#[test]
fn adm2_world_schedule_expiry_checks_step_up_and_approval() -> Result<(), Error> {
    let now = OffsetDateTime::from_unix_timestamp(1000).map_err(|_| Error::InvalidInput)?;
    let expired = now - Duration::minutes(5);
    let current = stamp(now)?;
    let stale = stamp(expired)?;
    assert!(authorization_current(Some(&current), now, now));
    assert!(!authorization_current(Some(&stale), now, now));
    assert!(!authorization_current(Some(&current), expired, now));
    assert!(!authorization_current(None, now, now));
    Ok(())
}

async fn db_now(tx: &mut Tx<'_>) -> Result<OffsetDateTime, sqlx::Error> {
    sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut **tx)
        .await
}

async fn reconfirm(mut tx: Tx<'_>, intent: &Intent, reason: &str) -> Result<(), CommandError> {
    record_reconfirmation(&mut tx, intent, reason).await?;
    tx.commit().await?;
    Ok(())
}

async fn record_reconfirmation(
    tx: &mut Tx<'_>,
    intent: &Intent,
    reason: &str,
) -> Result<(), Error> {
    sqlx::query("UPDATE admin_control_scheduled_commands SET state='needs-reconfirmation',issue=$2 WHERE intent_id=$1")
        .bind(intent.id).bind(reason).execute(&mut **tx).await?;
    command_audit(
        tx,
        intent.id,
        intent.requester,
        "console.command.schedule_blocked",
        json!({"reason":reason}),
    )
    .await
}

#[derive(sqlx::FromRow)]
pub(super) struct PreviewReceipt {
    pub(super) preview: Value,
    revision: Option<String>,
    pub(super) agent_id: String,
    pub(super) owner_epoch: i64,
}

pub(super) async fn preview_receipt(
    connection: &mut sqlx::PgConnection,
    id: Uuid,
) -> Result<Option<PreviewReceipt>, CommandError> {
    // Result ingestion authenticates the receipt, assignment and delivery epoch.
    // Require that epoch to still own the target and that the result is fresh.
    let result: Option<PreviewReceipt> = sqlx::query_as(
        "SELECT r.payload->'dry_run_preview' AS preview,r.payload->>'effective_revision' AS revision,
                a.agent_id,a.owner_epoch
         FROM admin_control_results r JOIN admin_control_requests q USING(request_id)
         JOIN admin_control_agents a ON a.agent_id=r.agent_id
         WHERE q.request_id=$1 AND q.dry_run AND q.status='succeeded' AND r.status='succeeded'
           AND q.expires_at>clock_timestamp()
           AND a.last_seen_at BETWEEN clock_timestamp()-interval '30 seconds' AND clock_timestamp()
           AND (q.target->>'world_id' IS NULL OR q.target->>'world_id'=ANY(a.served_worlds))
           AND (q.target->>'node_id' IS NULL OR q.target->>'node_id'=ANY(a.served_nodes)
               OR (cardinality(a.served_nodes)=0 AND q.target->>'world_id' IS NOT NULL))
           AND EXISTS (SELECT 1 FROM audit_log e WHERE e.request_id=q.request_id
               AND e.action='admin.control.transition' AND e.after->>'status'='succeeded'
               AND e.after->>'owner_epoch'=a.owner_epoch::text)
           AND NOT EXISTS (SELECT 1 FROM admin_control_agents other WHERE other.agent_id<>a.agent_id
               AND other.owner_epoch>=a.owner_epoch
               AND (q.target->>'world_id'=ANY(other.served_worlds) OR q.target->>'node_id'=ANY(other.served_nodes)))")
        .bind(id).fetch_optional(connection).await?;
    Ok(result.filter(|r| {
        r.preview["digest"].as_str().is_some_and(|s| !s.is_empty())
            && (r.revision.as_ref().is_some_and(|s| !s.is_empty())
                || r.preview["effects"].as_array().is_some_and(|effects| {
                    !effects.is_empty()
                        && effects
                            .iter()
                            .all(|e| e["before_revision"].as_str().is_some_and(|s| !s.is_empty()))
                }))
    }))
}

pub(super) fn preview_digest(
    intent: &Intent,
    schedule: Option<&Schedule>,
    receipt: &PreviewReceipt,
) -> Result<Vec<u8>, Error> {
    digest(&(
        intent.id,
        &intent.operation,
        catalog::PHASE2_VERSION,
        &intent.target.0,
        &intent.params,
        &intent.reason,
        schedule
            .map(|schedule| schedule.due_at.format(&Rfc3339))
            .transpose()
            .map_err(|_| Error::InvalidInput)?,
        &receipt.preview,
        &receipt.revision,
        &receipt.agent_id,
        receipt.owner_epoch,
    ))
}

#[cfg(test)]
#[test]
fn adm2_ops_schedule_digest_binds_game_target_state_and_inputs() -> Result<(), Error> {
    let mut intent = Intent {
        id: Uuid::nil(),
        requester: Uuid::nil(),
        operation: "world.restart".into(),
        target: Json(Target {
            world_id: Some("world-a".into()),
            ..Default::default()
        }),
        params: json!({"countdown_seconds": 30}),
        created_at: OffsetDateTime::UNIX_EPOCH,
        reason: None,
        requester_evidence: None,
        approved_by: None,
        dispatched: None,
        rejected_by: None,
        cancelled: false,
    };
    let schedule = Schedule {
        due_at: OffsetDateTime::UNIX_EPOCH,
        next_check_at: OffsetDateTime::UNIX_EPOCH,
        preview_id: None,
        recheck_id: None,
        approval: None,
        approval_expires_at: None,
        state: "pending".into(),
        issue: None,
    };
    let mut receipt = PreviewReceipt {
        preview: json!({"digest": "game-preview", "effects": []}),
        revision: Some("10".into()),
        agent_id: "agent-a".into(),
        owner_epoch: 1,
    };
    let approved = preview_digest(&intent, Some(&schedule), &receipt)?;
    assert_eq!(
        approved,
        preview_digest(&intent, Some(&schedule), &receipt)?
    );
    receipt.revision = Some("11".into());
    assert_ne!(
        approved,
        preview_digest(&intent, Some(&schedule), &receipt)?
    );
    receipt.revision = Some("10".into());
    intent.target.0.world_id = Some("world-b".into());
    assert_ne!(
        approved,
        preview_digest(&intent, Some(&schedule), &receipt)?
    );
    intent.target.0.world_id = Some("world-a".into());
    intent.params["countdown_seconds"] = json!(60);
    assert_ne!(
        approved,
        preview_digest(&intent, Some(&schedule), &receipt)?
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn adm2_schedule_approval_deadline_requires_both_fresh_steps() -> Result<(), Error> {
    let now = OffsetDateTime::UNIX_EPOCH + Duration::minutes(10);
    let mut requester = signer::Actor {
        admin_id: Uuid::now_v7().to_string(),
        roles: vec![],
        permission: "game.world.ops".into(),
        mfa_at: stamp(now - Duration::minutes(10))?,
        step_up_at: Some(stamp(now - Duration::minutes(1))?),
        ip_hash: String::new(),
        session_ref: String::new(),
    };
    let mut reviewer = requester.clone();
    reviewer.step_up_at = Some(stamp(now - Duration::minutes(2))?);
    assert_eq!(
        approval_deadline(&requester, &reviewer, now),
        Some(now + Duration::minutes(3))
    );
    reviewer.step_up_at = Some(stamp(now - Duration::minutes(5))?);
    assert_eq!(approval_deadline(&requester, &reviewer, now), None);
    requester.step_up_at = Some(stamp(now - Duration::minutes(5))?);
    reviewer.step_up_at = Some(stamp(now)?);
    assert_eq!(approval_deadline(&requester, &reviewer, now), None);
    Ok(())
}

#[cfg(test)]
#[test]
fn adm2_schedule_step_deadline_is_bounded_by_original_proof() {
    let at = OffsetDateTime::UNIX_EPOCH;
    let proof = "1970-01-01T00:00:00Z";
    assert_eq!(step_deadline(Some(proof)), Some(at + Duration::minutes(5)));
    assert_eq!(step_deadline(Some("invalid")), None);
    assert_eq!(step_deadline(None), None);
}

#[cfg(test)]
#[test]
fn adm2_drain_schedule_does_not_reuse_expired_authority() -> Result<(), Error> {
    let now = OffsetDateTime::UNIX_EPOCH + Duration::hours(1);
    let mut intent = Intent {
        id: Uuid::now_v7(),
        requester: Uuid::now_v7(),
        operation: "node.drain".into(),
        target: Json(Target::default()),
        params: json!({}),
        created_at: now - Duration::minutes(14),
        reason: Some(Json(signer::Reason {
            code: "MAINTENANCE".into(),
            text: "Drain for maintenance".into(),
            ticket_ref: None,
        })),
        requester_evidence: Some(Json(signer::Actor {
            admin_id: String::new(),
            roles: vec![],
            permission: "game.node.ops".into(),
            mfa_at: stamp(now)?,
            step_up_at: Some(stamp(now - Duration::minutes(4))?),
            ip_hash: String::new(),
            session_ref: String::new(),
        })),
        approved_by: None,
        dispatched: None,
        rejected_by: None,
        cancelled: false,
    };
    let schedule = Schedule {
        due_at: now + Duration::hours(1),
        next_check_at: now + Duration::hours(1),
        preview_id: Some(Uuid::now_v7()),
        recheck_id: None,
        approval: None,
        approval_expires_at: None,
        state: "pending".into(),
        issue: None,
    };
    assert!(schedule.awaiting_approval(&intent, now));
    intent.created_at = now - Duration::minutes(15);
    assert!(!schedule.awaiting_approval(&intent, now));

    let mut approval = Approval {
        approval_id: Uuid::now_v7(),
        approver: Uuid::now_v7(),
        approved_at: now,
        preview_digest: vec![1; 32],
        decision: Decision::Approved,
    };
    assert!(schedule_authorization_current(&intent, &approval, now));
    assert!(!schedule_authorization_current(
        &intent,
        &approval,
        now + Duration::minutes(1)
    ));
    approval.approved_at = now - Duration::minutes(5);
    assert!(!schedule_authorization_current(&intent, &approval, now));
    Ok(())
}

#[test]
fn adm2_command_schedule_authorization_expires_at_the_earliest_bound() -> Result<(), Error> {
    let approved_at =
        OffsetDateTime::from_unix_timestamp(1_700_000_000).map_err(|_| Error::InvalidInput)?;
    let actor = signer::Actor {
        admin_id: Uuid::now_v7().to_string(),
        roles: Vec::new(),
        permission: String::new(),
        mfa_at: stamp(approved_at)?,
        step_up_at: Some(stamp(approved_at - Duration::minutes(1))?),
        ip_hash: String::new(),
        session_ref: String::new(),
    };
    for (risk, offset) in [(signer::RiskClass::R2, 15), (signer::RiskClass::R3, 4)] {
        let deadline = approved_at + Duration::minutes(offset);
        assert!(schedule_authorized_at(
            risk,
            &actor,
            approved_at,
            deadline - Duration::seconds(1)
        ));
        assert!(!schedule_authorized_at(risk, &actor, approved_at, deadline));
    }
    Ok(())
}

#[test]
fn adm2_r2_schedule_requires_a_distinct_reviewer_and_a_preview() -> Result<(), Error> {
    let now = OffsetDateTime::UNIX_EPOCH + Duration::hours(1);
    let (intent, approval) = super::tests::scheduled_player_intent(now)?;
    let mut schedule = Schedule {
        due_at: now + Duration::minutes(1),
        next_check_at: now + Duration::minutes(1),
        preview_id: Some(Uuid::now_v7()),
        recheck_id: None,
        approval: None,
        approval_expires_at: None,
        state: "pending".into(),
        issue: None,
    };
    assert!(!intent.pending_for(approval.approver, signer::RiskClass::R2, now));
    assert!(schedule.pending_for(&intent, approval.approver, now));
    assert!(!schedule.pending_for(&intent, intent.requester, now));
    schedule.preview_id = None;
    assert!(!schedule.pending_for(&intent, approval.approver, now));
    Ok(())
}
