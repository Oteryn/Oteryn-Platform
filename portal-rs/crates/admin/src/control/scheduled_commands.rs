//! Scheduled execution uses two authenticated Game dry runs. Only the second
//! matching preview can release the original command intent for delivery.
use super::*;

#[derive(sqlx::FromRow)]
pub(crate) struct Schedule {
    pub due_at: OffsetDateTime,
    pub preview_id: Option<Uuid>,
    recheck_id: Option<Uuid>,
    pub approval: Option<Json<Approval>>,
    authorization_expires_at: Option<OffsetDateTime>,
    pub state: String,
    pub issue: Option<String>,
}

impl Schedule {
    pub fn awaiting_approval(&self) -> bool {
        self.state == "pending"
            && self.preview_id.is_some()
            && self.due_at > OffsetDateTime::now_utc()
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
            SELECT $1,$2,$2 WHERE $2>clock_timestamp()",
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

    pub(super) async fn schedule_has_preview(
        &self,
        schedule: &Schedule,
    ) -> Result<bool, CommandError> {
        let Some(id) = schedule.preview_id else {
            return Ok(false);
        };
        let mut tx = self.pool.begin().await?;
        Ok(preview_receipt(&mut tx, id).await?.is_some())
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
        action: Action,
    ) -> Result<(), CommandError> {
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
                validate_reason(&reason)?;
                let actor = actor_evidence(tx, context, op).await?;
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
                let auth = self.authorizer();
                for scope in required_permissions(op)? {
                    auth.check_subject_in(tx, intent.requester, scope).await?;
                }
                let original = &intent.requester_evidence.as_ref().ok_or(Error::Conflict)?.0;
                if !fresh_step(original.step_up_at.as_deref(), now) {
                    return Err(CommandError::Expired);
                }
                let actor = actor_evidence(tx, context, op).await?;
                self.check_live_agent(tx, op, &intent.target.0).await?;
                let deadline = step_deadline(original.step_up_at.as_deref())
                    .zip(step_deadline(actor.step_up_at.as_deref()))
                    .map(|(requester, approver)| requester.min(approver))
                    .filter(|deadline| schedule.due_at < *deadline)
                    .ok_or(CommandError::Expired)?;
                ownership_lock(tx, true).await?;
                let receipt = preview_receipt(tx, schedule.preview_id.ok_or(Error::Conflict)?)
                    .await?
                    .ok_or(Error::Unavailable)?;
                let approval = Approval {
                    approval_id: Uuid::now_v7(),
                    approver: context.account,
                    approved_at: now.replace_nanosecond(0).map_err(|_| Error::InvalidInput)?,
                    preview_digest: preview_digest(&intent, &schedule, &receipt)?,
                    decision: Decision::Approved,
                };
                sqlx::query("UPDATE admin_control_scheduled_commands SET approval=$2,authorization_expires_at=$3,state='scheduled' WHERE intent_id=$1")
                    .bind(id).bind(Json(&approval)).bind(deadline).execute(&mut **tx).await?;
                command_audit(
                    tx,
                    id,
                    context.account,
                    "console.command.approved",
                    json!({"approval":approval,"actor":actor,"due_at":stamp(schedule.due_at)?}),
                )
                .await?;
            }
            Action::Reject => return Err(Error::NotFound.into()),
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
                     SET next_check_at=clock_timestamp()+interval '5 seconds',issue='commands-agent-unavailable'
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
        rbac::lock_accounts_and_mutation(&mut tx, &[requester, approver]).await?;
        let mut intent: Intent =
            sqlx::query_as("SELECT i.*, NULL::uuid AS rejected_by FROM admin_control_command_intents i WHERE id=$1 FOR UPDATE")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        let schedule = Self::schedule_in(&mut tx, id)
            .await?
            .ok_or(Error::NotFound)?;
        let now = db_now(&mut tx).await?;
        if schedule.state != "scheduled" || now < schedule.due_at {
            return Ok(());
        }
        if schedule
            .authorization_expires_at
            .is_none_or(|deadline| now >= deadline)
        {
            return reconfirm(tx, &intent, "commands-schedule-authority-expired").await;
        }
        let approval = schedule.approval.as_ref().ok_or(Error::Conflict)?.0.clone();
        if approval.approver != approver || requester == approver || intent.requester != requester {
            return Err(Error::Conflict.into());
        }
        let op = match self.operation(&intent.operation) {
            Ok(op) => op,
            Err(Error::Disabled) => {
                return reconfirm(tx, &intent, "commands-schedule-disabled").await;
            }
            Err(e) => return Err(e.into()),
        };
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
        match self.check_live_agent(&mut tx, op, &intent.target.0).await {
            Ok(()) => (),
            Err(CommandError::Unavailable(reason)) => return reconfirm(tx, &intent, reason).await,
            Err(error) => return Err(error),
        }
        let Some(recheck) = schedule.recheck_id else {
            let recheck = Uuid::now_v7();
            match self.dispatch(&mut tx, &intent, op, None, recheck).await {
                Ok(()) => (),
                Err(CommandError::Store(Error::Unavailable)) => {
                    return reconfirm(tx, &intent, "commands-agent-unavailable").await;
                }
                Err(error) => return Err(error),
            }
            sqlx::query("UPDATE admin_control_scheduled_commands SET recheck_id=$2,next_check_at=clock_timestamp()+interval '2 seconds',issue=NULL WHERE intent_id=$1")
                .bind(id).bind(recheck).execute(&mut *tx).await?;
            tx.commit().await?;
            return Ok(());
        };
        ownership_lock(&mut tx, true).await?;
        if let Some(receipt) = preview_receipt(&mut tx, recheck).await? {
            if preview_digest(&intent, &schedule, &receipt)? != approval.preview_digest {
                return reconfirm(tx, &intent, "commands-schedule-changed").await;
            }
            // Forward the Game digest through the existing execution parameter
            // so an agent that fences execution can verify its own preview.
            intent.params["preview_digest"] = receipt.preview["digest"].clone();
            self.dispatch(&mut tx, &intent, op, Some(approval), id).await?;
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
            sqlx::query("UPDATE admin_control_scheduled_commands SET next_check_at=clock_timestamp()+interval '2 seconds' WHERE intent_id=$1")
                .bind(id).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

fn step_deadline(proof: Option<&str>) -> Option<OffsetDateTime> {
    proof
        .and_then(|stamp| OffsetDateTime::parse(stamp, &Rfc3339).ok())
        .and_then(|at| at.checked_add(Duration::minutes(5)))
}

async fn db_now(tx: &mut Tx<'_>) -> Result<OffsetDateTime, sqlx::Error> {
    sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut **tx)
        .await
}

async fn reconfirm(mut tx: Tx<'_>, intent: &Intent, reason: &str) -> Result<(), CommandError> {
    sqlx::query("UPDATE admin_control_scheduled_commands SET state='needs-reconfirmation',issue=$2 WHERE intent_id=$1")
        .bind(intent.id).bind(reason).execute(&mut *tx).await?;
    command_audit(
        &mut tx,
        intent.id,
        intent.requester,
        "console.command.schedule_blocked",
        json!({"reason":reason}),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct PreviewReceipt {
    preview: Value,
    revision: Option<String>,
    agent_id: String,
    owner_epoch: i64,
}

async fn preview_receipt(
    tx: &mut Tx<'_>,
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
           AND (q.target->>'node_id' IS NULL OR q.target->>'node_id'=ANY(a.served_nodes))
           AND EXISTS (SELECT 1 FROM audit_log e WHERE e.request_id=q.request_id
               AND e.action='admin.control.transition' AND e.after->>'status'='succeeded'
               AND e.after->>'owner_epoch'=a.owner_epoch::text)
           AND NOT EXISTS (SELECT 1 FROM admin_control_agents other WHERE other.agent_id<>a.agent_id
               AND other.owner_epoch>=a.owner_epoch
               AND (q.target->>'world_id'=ANY(other.served_worlds) OR q.target->>'node_id'=ANY(other.served_nodes)))")
        .bind(id).fetch_optional(&mut **tx).await?;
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

fn preview_digest(
    intent: &Intent,
    schedule: &Schedule,
    receipt: &PreviewReceipt,
) -> Result<Vec<u8>, Error> {
    digest(&(
        &intent.operation,
        catalog::PHASE2_VERSION,
        &intent.target.0,
        &intent.params,
        &intent.reason,
        schedule
            .due_at
            .format(&Rfc3339)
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
    };
    let schedule = Schedule {
        due_at: OffsetDateTime::UNIX_EPOCH,
        preview_id: None,
        recheck_id: None,
        approval: None,
        authorization_expires_at: None,
        state: "pending".into(),
        issue: None,
    };
    let mut receipt = PreviewReceipt {
        preview: json!({"digest": "game-preview", "effects": []}),
        revision: Some("10".into()),
        agent_id: "agent-a".into(),
        owner_epoch: 1,
    };
    let approved = preview_digest(&intent, &schedule, &receipt)?;
    assert_eq!(approved, preview_digest(&intent, &schedule, &receipt)?);
    receipt.revision = Some("11".into());
    assert_ne!(approved, preview_digest(&intent, &schedule, &receipt)?);
    receipt.revision = Some("10".into());
    intent.target.0.world_id = Some("world-b".into());
    assert_ne!(approved, preview_digest(&intent, &schedule, &receipt)?);
    intent.target.0.world_id = Some("world-a".into());
    intent.params["countdown_seconds"] = json!(60);
    assert_ne!(approved, preview_digest(&intent, &schedule, &receipt)?);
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
