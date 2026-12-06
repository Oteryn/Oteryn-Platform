//! Durable staff intent, confirmation, approval and dispatch for ADM-01 commands.
use super::{canonical, catalog, controls, result_schema, signer, store::*};
use crate::{audit, rbac, web};
use rbac::{CheckContext, Permission};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction, types::Json};
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

#[path = "scheduled_commands.rs"]
mod scheduled;
pub(crate) use scheduled::Schedule;

async fn load_intent<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    id: Uuid,
) -> Result<Option<Intent>, sqlx::Error> {
    sqlx::query_as(
        "SELECT i.*, (SELECT actor FROM audit_log
         WHERE request_id=i.id AND action='console.command.rejected') AS rejected_by
         FROM admin_control_command_intents i WHERE i.id=$1",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

type Tx<'a> = Transaction<'a, Postgres>;

#[derive(Debug, thiserror::Error)]
pub(crate) enum CommandError {
    #[error("sudo confirmation required")]
    Sudo,
    #[error("command expired")]
    Expired,
    #[error("announcement has no successful receipt")]
    Announcement,
    #[error("access refused")]
    Denied,
    #[error("command unavailable ({0})")]
    Unavailable(&'static str),
    #[error(transparent)]
    Store(#[from] Error),
    #[error(transparent)]
    Authorization(#[from] rbac::Error),
    #[error(transparent)]
    Storage(#[from] sqlx::Error),
}

#[derive(sqlx::FromRow)]
pub(crate) struct Intent {
    pub id: Uuid,
    pub requester: Uuid,
    pub operation: String,
    pub target: Json<Target>,
    pub params: Value,
    pub created_at: OffsetDateTime,
    pub reason: Option<Json<signer::Reason>>,
    requester_evidence: Option<Json<signer::Actor>>,
    pub approved_by: Option<Uuid>,
    pub dispatched: Option<Uuid>,
    pub rejected_by: Option<Uuid>,
}

#[derive(Clone)]
pub(crate) struct Commands {
    pub pool: PgPool,
    pub store: Store,
    pub signer: Option<(std::sync::Arc<signer::KeyRing>, String)>,
    enabled: bool,
    require_live_agent: bool,
}

impl Commands {
    pub fn new(
        pool: PgPool,
        store: Store,
        signer: Option<(std::sync::Arc<signer::KeyRing>, String)>,
        enabled: bool,
    ) -> Self {
        Self {
            pool,
            store,
            signer,
            enabled,
            require_live_agent: false,
        }
    }

    pub(crate) fn with_live_agent_requirement(mut self) -> Self {
        self.require_live_agent = true;
        self
    }

    async fn check_live_agent(
        &self,
        tx: &mut Tx<'_>,
        op: &catalog::GameOperation,
        target: &Target,
    ) -> Result<(), CommandError> {
        if self.require_live_agent {
            ownership_lock(tx, true).await?;
            let agents = self.store.agents_in(&mut **tx).await?;
            if let Some(reason) = self.disabled_reason(op, &agents, Some(target)) {
                return Err(CommandError::Unavailable(reason));
            }
        }
        Ok(())
    }

    pub fn enabled(&self) -> Result<(), Error> {
        if !self.enabled {
            return Err(Error::Disabled);
        }
        self.store.enabled()
    }

    pub fn operation(&self, name: &str) -> Result<&'static catalog::GameOperation, Error> {
        self.enabled()?;
        self.store
            .phase2()
            .operation(name, catalog::PHASE2_VERSION)
            .filter(|op| {
                op.kind == signer::Kind::Command
                    && op.minimum <= signer::RiskClass::R3
                    && op.name != "sanction.ban.account"
            })
            .ok_or(Error::Disabled)
    }

    pub(crate) async fn character_agent<'e>(
        &self,
        executor: impl sqlx::PgExecutor<'e>,
        world: &str,
    ) -> Result<Option<Agent>, Error> {
        let mut owners = sqlx::query_as::<_, Agent>(
            "SELECT *, (last_seen_at>clock_timestamp()-interval '30 seconds'
                AND last_seen_at<=clock_timestamp()) AS connected
             FROM admin_control_agents WHERE $1=ANY(served_worlds)
             ORDER BY owner_epoch DESC LIMIT 2",
        )
        .bind(world)
        .fetch_all(executor)
        .await?
        .into_iter();
        let Some(owner) = owners.next() else {
            return Ok(None);
        };
        if !owner.connected
            || owners
                .next()
                .is_some_and(|other| other.owner_epoch == owner.owner_epoch)
        {
            return Ok(None);
        }
        let bindings =
            crate::control_http::configured_bindings().map_err(|_| Error::Unavailable)?;
        Ok(binding_is_live(
            &bindings,
            &owner,
            OffsetDateTime::now_utc().unix_timestamp(),
        )
        .then_some(owner))
    }

    pub(crate) fn disabled_reason(
        &self,
        op: &catalog::GameOperation,
        agents: &[super::Agent],
        target: Option<&Target>,
    ) -> Option<&'static str> {
        if op.name == "sanction.ban.account" {
            return Some("commands-platform-account");
        }
        if self.operation(op.name).is_err() {
            return Some("commands-not-allowlisted");
        }
        if self.signer.is_none() {
            return Some("commands-signer-unavailable");
        }
        let bindings = if self.require_live_agent {
            match crate::control_http::configured_bindings() {
                Ok(bindings) => Some(bindings),
                Err(_) => return Some("commands-agent-unavailable"),
            }
        } else {
            None
        };
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let offered = |agent: &super::Agent| {
            agent.connected
                && bindings
                    .as_ref()
                    .is_none_or(|bindings| binding_is_live(bindings, agent, now))
                && agent.advertised_operations.iter().any(|entry| {
                    entry.operation == op.name
                        && entry.operation_version == catalog::PHASE2_VERSION
                        && entry.kind == super::Kind::Command
                })
        };
        let owner_offers = |target: &Target| {
            let matches = |agent: &super::Agent| {
                target
                    .world_id
                    .as_ref()
                    .is_none_or(|id| agent.served_worlds.contains(id))
                    && target
                        .node_id
                        .as_ref()
                        .is_none_or(|id| agent.served_nodes.contains(id))
            };
            agents.iter().any(|agent| {
                matches(agent)
                    && offered(agent)
                    && !agents.iter().any(|other| {
                        other.agent_id != agent.agent_id
                            && other.owner_epoch >= agent.owner_epoch
                            && (target
                                .world_id
                                .as_ref()
                                .is_some_and(|id| other.served_worlds.contains(id))
                                || target
                                    .node_id
                                    .as_ref()
                                    .is_some_and(|id| other.served_nodes.contains(id)))
                    })
            })
        };
        let available = target.map_or_else(
            || {
                agents.iter().filter(|agent| offered(agent)).any(|agent| {
                    let world = op.name != "node.drain"
                        && agent.served_worlds.iter().any(|id| {
                            owner_offers(&Target {
                                world_id: Some(id.clone()),
                                ..Default::default()
                            })
                        });
                    let node = matches!(op.name, "node.drain" | "ops.alerts.ack")
                        && agent.served_nodes.iter().any(|id| {
                            owner_offers(&Target {
                                node_id: Some(id.clone()),
                                ..Default::default()
                            })
                        });
                    world || node
                })
            },
            |target| {
                (target.world_id.is_some() || target.node_id.is_some()) && owner_offers(target)
            },
        );
        (!available).then_some("commands-agent-unavailable")
    }

    pub fn authorizer(&self) -> rbac::Authorizer<web::PortalIdentity> {
        rbac::Authorizer::new(
            self.pool.clone(),
            web::PortalIdentity::configured(self.pool.clone()),
        )
        .with_game_flags(rbac::GamePermissionFlags {
            enabled: true,
            deploy: false,
        })
    }

    pub async fn preview(
        &self,
        context: CheckContext,
        operation: &str,
        target: Target,
        raw: &str,
    ) -> Result<Uuid, CommandError> {
        self.preview_with_schedule(context, operation, target, raw, None)
            .await
    }

    pub async fn preview_with_schedule(
        &self,
        context: CheckContext,
        operation: &str,
        target: Target,
        raw: &str,
        due_at: Option<OffsetDateTime>,
    ) -> Result<Uuid, CommandError> {
        let op = self.operation(operation)?;
        if op.name == "world.state.set" || due_at.is_some() && op.name.starts_with("sanction.") {
            return Err(Error::Disabled.into());
        }
        let params = parse_params(op, raw)?;
        validate_target(op, &target, &params)?;
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        let id = self
            .preview_in(&mut tx, context, op, &target, &params, due_at)
            .await?;
        tx.commit().await?;
        Ok(id)
    }

    pub async fn preview_world(
        &self,
        context: CheckContext,
        operation: &str,
        target: &Target,
        raw: &str,
        announcement: Option<&str>,
    ) -> Result<Uuid, CommandError> {
        let op = self.operation(operation)?;
        let params = parse_params(op, raw)?;
        validate_target(op, target, &params)?;
        if op.name == "world.state.set"
            && params["expected_revision"]
                .as_str()
                .is_none_or(str::is_empty)
        {
            return Err(Error::InvalidInput.into());
        }
        let world = target.world_id.as_deref().ok_or(Error::InvalidInput)?;
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        let id = self
            .preview_in(&mut tx, context, op, target, &params, None)
            .await?;
        let broadcast = if let Some(raw) = announcement {
            if operation != "world.restart" {
                return Err(Error::InvalidInput.into());
            }
            let broadcast_op = self.operation("world.broadcast")?;
            let broadcast_params = parse_params(broadcast_op, raw)?;
            validate_target(broadcast_op, target, &broadcast_params)?;
            let broadcast = self
                .preview_in(
                    &mut tx,
                    context,
                    broadcast_op,
                    target,
                    &broadcast_params,
                    None,
                )
                .await?;
            command_audit(
                &mut tx,
                broadcast,
                context.account,
                WORLD_PREVIEW,
                json!({ "restart": id }),
            )
            .await?;
            Some((broadcast, broadcast_op))
        } else {
            None
        };
        ownership_lock(&mut tx, true).await?;
        if world_agent(&mut *tx, world, op).await?.is_none() {
            return Err(Error::Unavailable.into());
        }
        if let Some((_, broadcast_op)) = broadcast
            && world_agent(&mut *tx, world, broadcast_op).await?.is_none()
        {
            return Err(Error::Unavailable.into());
        }
        let broadcast = broadcast.map(|(id, _)| id);
        command_audit(
            &mut tx,
            id,
            context.account,
            WORLD_PREVIEW,
            json!({
                "broadcast": broadcast,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(broadcast.unwrap_or(id))
    }

    async fn preview_in(
        &self,
        tx: &mut Tx<'_>,
        context: CheckContext,
        op: &catalog::GameOperation,
        target: &Target,
        params: &Value,
        due_at: Option<OffsetDateTime>,
    ) -> Result<Uuid, CommandError> {
        let id = Uuid::now_v7();
        rbac::authorize_mutation(
            tx,
            &[],
            &self.authorizer(),
            context,
            &required_permissions(op)?,
        )
        .await?;
        if let Some(operation_id) = params.get("operation_id").and_then(Value::as_str) {
            let saved: Option<(Uuid, Uuid, String, Json<Target>, Value)> = sqlx::query_as(
                "SELECT id,requester,operation,target,params FROM admin_control_command_intents
                 WHERE params->>'operation_id'=$1 ORDER BY created_at,id LIMIT 1",
            )
            .bind(operation_id)
            .fetch_optional(&mut **tx)
            .await?;
            if let Some((id, requester, operation, saved_target, saved_params)) = saved {
                if requester == context.account
                    && operation == op.name
                    && &saved_target.0 == target
                    && &saved_params == params
                {
                    return Ok(id);
                }
                return Err(Error::Conflict.into());
            }
        }
        self.require_drain_owner(tx, op, target).await?;
        self.check_live_agent(tx, op, target).await?;
        sqlx::query(
            "INSERT INTO admin_control_command_intents (id,requester,operation,target,params)
            VALUES ($1,$2,$3,$4,$5)",
        )
        .bind(id)
        .bind(context.account)
        .bind(op.name)
        .bind(Json(target))
        .bind(params)
        .execute(&mut **tx)
        .await?;
        if let Some(due_at) = due_at {
            self.create_schedule(tx, id, due_at).await?;
        }
        command_audit(
            tx,
            id,
            context.account,
            "console.command.previewed",
            json!({
                "operation": op.name, "target": target, "risk": op.minimum,
                "params_digest": digest(params)?, "due_at": due_at.map(|at| at.to_string()),
            }),
        )
        .await?;
        Ok(id)
    }

    pub async fn intent(&self, id: Uuid) -> Result<Intent, Error> {
        self.enabled()?;
        load_intent(&self.pool, id).await?.ok_or(Error::NotFound)
    }

    pub async fn pending(&self, viewer: Uuid) -> Result<Vec<Intent>, Error> {
        self.enabled()?;
        Ok(sqlx::query_as(
            "SELECT i.*, NULL::uuid AS rejected_by FROM admin_control_command_intents i
             WHERE i.requester<>$1 AND i.reason IS NOT NULL
             AND i.dispatched IS NULL AND i.created_at>clock_timestamp()-interval '15 minutes'
             AND NOT EXISTS (SELECT 1 FROM audit_log WHERE request_id=i.id
                             AND action='console.command.rejected')
             AND NOT EXISTS (
                 SELECT 1 FROM admin_control_scheduled_commands s WHERE s.intent_id=i.id
                 AND (s.state<>'pending' OR s.preview_id IS NULL OR s.due_at<=clock_timestamp())
             )
             ORDER BY i.created_at, i.id",
        )
        .bind(viewer)
        .fetch_all(&self.pool)
        .await?)
    }

    pub(crate) async fn reviewable(
        &self,
        intent: &Intent,
        op: &catalog::GameOperation,
        viewer: Uuid,
    ) -> Result<bool, CommandError> {
        let now = OffsetDateTime::now_utc();
        let Some(schedule) = self.schedule(intent.id).await? else {
            return Ok(intent.pending_for(viewer, op.minimum, now));
        };
        Ok(viewer != intent.requester
            && intent.reason.is_some()
            && intent.created_at + Duration::minutes(15) > now
            && intent
                .requester_evidence
                .as_ref()
                .is_some_and(|proof| fresh_step(proof.step_up_at.as_deref(), now))
            && schedule.awaiting_approval()
            && self.schedule_has_preview(&schedule).await?)
    }

    /// Approval uses the same scope as submission. Serializing under the row
    /// lock makes the winning actor and immutable intent the retry identity.
    pub async fn advance(
        &self,
        context: CheckContext,
        id: Uuid,
        action: Action,
    ) -> Result<Uuid, CommandError> {
        let saved = self.intent(id).await?;
        let op = if matches!(action, Action::Cancel) {
            definitions()
                .find(|op| op.name == saved.operation)
                .ok_or(Error::NotFound)?
        } else {
            self.operation(&saved.operation)?
        };
        let permissions = required_permissions(op)?;
        let auth = self.authorizer();
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        rbac::authorize_mutation(&mut tx, &[saved.requester], &auth, context, &permissions).await?;
        sqlx::query("SELECT id FROM admin_control_command_intents WHERE id=$1 FOR UPDATE")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        let mut intent: Intent = load_intent(&mut *tx, id).await?.ok_or(Error::NotFound)?;
        if !matches!(action, Action::Cancel) {
            parse_params(op, &intent.params.to_string())?;
        }
        if let Some(schedule) = Self::schedule_in(&mut tx, id).await? {
            self.advance_schedule(&mut tx, context, intent, op, schedule, action)
                .await?;
            tx.commit().await?;
            return Ok(id);
        }
        if intent.replayed(context.account, op.minimum, &action)? {
            tx.commit().await?;
            return Ok(id);
        }
        let link = world_preview(&mut *tx, id).await?;
        if op.name == "world.state.set" && link.is_none() {
            return Err(Error::Conflict.into());
        }
        if let Some(link) = link {
            if let Some(broadcast) = link.broadcast
                && announcement_status(&mut *tx, broadcast).await? != AnnouncementStatus::Succeeded
            {
                return Err(CommandError::Announcement);
            }
            let world = intent
                .target
                .world_id
                .as_deref()
                .ok_or(Error::InvalidInput)?;
            ownership_lock(&mut tx, true).await?;
            if world_agent(&mut *tx, world, op).await?.is_none() {
                return Err(Error::Unavailable.into());
            }
        }
        if let Action::Confirm(reason) = &action {
            validate_reason(reason)?;
        }
        let actor = actor_evidence(&mut tx, context, op).await?;
        let now: OffsetDateTime =
            sqlx::query_scalar("SELECT date_trunc('second', clock_timestamp())")
                .fetch_one(&mut *tx)
                .await?;
        if intent.created_at + Duration::minutes(15) <= now {
            return Err(CommandError::Expired);
        }
        self.check_live_agent(&mut tx, op, &intent.target.0).await?;
        let approval = match action {
            Action::Confirm(reason) => {
                sqlx::query("UPDATE admin_control_command_intents SET reason=$2,requester_evidence=$3 WHERE id=$1")
                    .bind(id).bind(Json(&reason)).bind(Json(&actor)).execute(&mut *tx).await?;
                command_audit(
                    &mut tx,
                    id,
                    context.account,
                    "console.command.confirmed",
                    json!({
                        "reason": reason, "actor": actor,
                    }),
                )
                .await?;
                intent.reason = Some(Json(reason));
                intent.requester_evidence = Some(Json(actor));
                None
            }
            Action::Cancel => return Err(Error::NotFound.into()),
            Action::Approve | Action::Reject => {
                for scope in permissions {
                    auth.check_subject_in(&mut tx, intent.requester, scope)
                        .await?;
                }
                let original = &intent.requester_evidence.as_ref().ok_or(Error::Conflict)?.0;
                if !fresh_step(original.step_up_at.as_deref(), now) {
                    return Err(CommandError::Expired);
                }
                let preview = digest(&(op.name, &intent.target.0, &intent.params, &intent.reason))?;
                let rejecting = matches!(action, Action::Reject);
                let approval = Approval {
                    approval_id: Uuid::now_v7(),
                    approver: context.account,
                    approved_at: now,
                    preview_digest: preview,
                    decision: if rejecting {
                        Decision::Rejected
                    } else {
                        Decision::Approved
                    },
                };
                command_audit(
                    &mut tx,
                    id,
                    context.account,
                    if rejecting {
                        "console.command.rejected"
                    } else {
                        "console.command.approved"
                    },
                    json!({
                        "approval": approval, "actor": actor,
                    }),
                )
                .await?;
                if rejecting { None } else { Some(approval) }
            }
        };
        if op.minimum < signer::RiskClass::R3 || approval.is_some() {
            self.dispatch(&mut tx, &intent, op, approval, intent.id)
                .await?;
        }
        tx.commit().await?;
        Ok(id)
    }

    async fn require_drain_owner(
        &self,
        tx: &mut Tx<'_>,
        op: &catalog::GameOperation,
        target: &Target,
    ) -> Result<(), Error> {
        if op.name == "node.drain" {
            let node = target.node_id.as_deref().ok_or(Error::InvalidInput)?;
            ownership_lock(tx, true).await?;
            let agents = self.store.agents_in(&mut **tx).await?;
            drain_owner(&agents, node).ok_or(Error::Unavailable)?;
        }
        Ok(())
    }

    async fn dispatch(
        &self,
        tx: &mut Tx<'_>,
        intent: &Intent,
        op: &catalog::GameOperation,
        approval: Option<Approval>,
        id: Uuid,
    ) -> Result<(), CommandError> {
        let (keys, key_id) = self.signer.as_ref().ok_or(Error::Unavailable)?;
        let actor = intent
            .requester_evidence
            .as_ref()
            .ok_or(Error::Conflict)?
            .0
            .clone();
        let reason = intent.reason.as_ref().ok_or(Error::Conflict)?.0.clone();
        let dry_run = id != intent.id;
        let approved_by = approval.as_ref().map(|a| a.approver);
        let approvals: Vec<_> = approval.into_iter().collect();
        let wire_approvals = approvals
            .iter()
            .map(|a| {
                Ok(signer::Approval {
                    admin_id: a.approver.to_string(),
                    approved_at: stamp(a.approved_at)?,
                    approval_id: a.approval_id.to_string(),
                })
            })
            .collect::<Result<_, Error>>()?;
        self.check_live_agent(tx, op, &intent.target.0).await?;
        self.require_drain_owner(tx, op, &intent.target.0).await?;
        let Target {
            world_id,
            node_id,
            character_id,
            account_ref,
        } = intent.target.0.clone();
        let operation_id = if dry_run {
            id
        } else {
            intent
                .params
                .get("operation_id")
                .and_then(Value::as_str)
                .map(str::parse::<Uuid>)
                .transpose()
                .map_err(|_| Error::InvalidInput)?
                .unwrap_or(id)
        };
        if CHARACTER_ACTIONS.contains(&op.name) {
            ownership_lock(tx, true).await?;
            let world = world_id.as_deref().ok_or(Error::InvalidInput)?;
            let owner = self.character_agent(&mut **tx, world).await?;
            if !owner
                .as_ref()
                .is_some_and(|agent| offers_character_action(agent, op))
            {
                return Err(Error::Unavailable.into());
            }
        }
        let envelope = signer::RequestEnvelope {
            contract: "oteryn.admin-control.v1".into(),
            request_id: id,
            admin_operation_id: operation_id,
            operation: op.name.into(),
            operation_version: catalog::PHASE2_VERSION.unsigned_abs(),
            kind: signer::Kind::Command,
            target: signer::Target {
                world_id,
                node_id,
                character_id,
                account_ref,
            },
            params: canonical::Json(intent.params.clone()),
            dry_run,
            actor: actor.clone(),
            reason: Some(reason.clone()),
            approvals: wire_approvals,
            risk_class: op.minimum,
            issued_at: String::new(),
            expires_at: String::new(),
            nonce: String::new(),
            signer_key_id: String::new(),
            signature: String::new(),
        };
        let request = self
            .store
            .enqueue_phase2_in(tx, envelope, approvals.clone(), keys, key_id)
            .await?;
        if request.request_id != id {
            return Err(Error::Conflict.into());
        }
        let evidence = controls::Evidence {
            actor: controls::Actor {
                admin_id: intent.requester,
                roles: actor.roles,
                permission: actor.permission,
                mfa_at: actor.mfa_at,
                step_up_at: actor.step_up_at,
                ip_hash: actor.ip_hash,
                session_ref: actor.session_ref,
            },
            approvals: approvals
                .into_iter()
                .map(|a| {
                    Ok(controls::Approval {
                        admin_id: a.approver,
                        approved_at: stamp(a.approved_at)?,
                        approval_id: a.approval_id,
                    })
                })
                .collect::<Result<_, Error>>()?,
            reason: Some(controls::Reason {
                code: reason.code,
                text: reason.text,
                ticket_ref: reason.ticket_ref,
            }),
        };
        Store::attach_control_evidence(tx, &request, &evidence).await?;
        if dry_run {
            return Ok(());
        }
        sqlx::query(
            "UPDATE admin_control_command_intents SET approved_by=$2,dispatched=$1 WHERE id=$1",
        )
        .bind(id)
        .bind(approved_by)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }
}

const WORLD_PREVIEW: &str = "console.command.world_preview";

#[derive(serde::Deserialize)]
pub(crate) struct WorldPreview {
    pub broadcast: Option<Uuid>,
    pub restart: Option<Uuid>,
}

pub(crate) async fn world_preview<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    id: Uuid,
) -> Result<Option<WorldPreview>, Error> {
    let link: Option<Json<WorldPreview>> =
        sqlx::query_scalar("SELECT after FROM audit_log WHERE request_id=$1 AND action=$2")
            .bind(id)
            .bind(WORLD_PREVIEW)
            .fetch_optional(executor)
            .await?;
    Ok(link.map(|link| link.0))
}

pub(crate) async fn world_agent<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    world: &str,
    op: &catalog::GameOperation,
) -> Result<Option<Agent>, Error> {
    Ok(sqlx::query_as(
        "SELECT a.*, true AS connected FROM admin_control_agents a
         WHERE $1=ANY(a.served_worlds)
           AND a.last_seen_at>clock_timestamp()-interval '30 seconds'
           AND a.last_seen_at<=clock_timestamp()
           AND a.advertised_operations @> jsonb_build_array(jsonb_build_object(
               'operation',$2::text,'operation_version',$3::integer,'kind',$4::text))
           AND NOT EXISTS (SELECT 1 FROM admin_control_agents other
               WHERE other.agent_id<>a.agent_id AND other.owner_epoch>=a.owner_epoch
                 AND $1=ANY(other.served_worlds))",
    )
    .bind(world)
    .bind(op.name)
    .bind(if op.phase == 2 {
        catalog::PHASE2_VERSION
    } else {
        1
    })
    .bind(if op.phase == 2 { "command" } else { "query" })
    .fetch_optional(executor)
    .await?)
}

#[derive(PartialEq, Eq)]
pub(crate) enum AnnouncementStatus {
    Waiting,
    Succeeded,
    Refused,
    Unknown,
}

pub(crate) async fn announcement_status<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    broadcast: Uuid,
) -> Result<AnnouncementStatus, Error> {
    let receipt: Option<(Status, bool, bool)> = sqlx::query_as(
        "SELECT r.status, r.expires_at<=clock_timestamp(),
            EXISTS(SELECT 1 FROM admin_control_results receipt
                   WHERE receipt.request_id=r.request_id AND receipt.agent_id=r.agent_id
                     AND receipt.status='succeeded')
         FROM admin_control_requests r
         WHERE r.request_id=$1 AND r.operation='world.broadcast'",
    )
    .bind(broadcast)
    .fetch_optional(executor)
    .await?;
    Ok(AnnouncementStatus::from_receipt(receipt))
}

impl AnnouncementStatus {
    pub(crate) fn from_receipt(receipt: Option<(Status, bool, bool)>) -> Self {
        match receipt {
            Some((Status::Succeeded, _, true)) => Self::Succeeded,
            Some((Status::Failed | Status::Rejected | Status::Cancelled, _, _)) => Self::Refused,
            Some((Status::Succeeded | Status::Expired, _, _) | (_, true, _)) => Self::Unknown,
            _ => Self::Waiting,
        }
    }
}

pub(crate) enum Action {
    Confirm(signer::Reason),
    Approve,
    Cancel,
    Reject,
}

impl Intent {
    pub(crate) fn acknowledgement(
        &self,
        preview: Option<Uuid>,
        review: bool,
    ) -> Result<String, Error> {
        let payload = canonical::encode_wire(&(
            self.id,
            &self.operation,
            &self.target.0,
            &self.params,
            preview,
            review,
        ))
        .map_err(|_| Error::InvalidInput)?;
        Ok(format!("{:x}", Sha256::digest(payload)))
    }

    pub fn pending_for(&self, account: Uuid, risk: signer::RiskClass, now: OffsetDateTime) -> bool {
        risk == signer::RiskClass::R3
            && self.requester != account
            && self.reason.is_some()
            && self.dispatched.is_none()
            && self.rejected_by.is_none()
            && self.created_at + Duration::minutes(15) > now
            && self
                .requester_evidence
                .as_ref()
                .is_some_and(|actor| fresh_step(actor.step_up_at.as_deref(), now))
    }

    fn replayed(
        &self,
        account: Uuid,
        risk: signer::RiskClass,
        action: &Action,
    ) -> Result<bool, Error> {
        match action {
            Action::Cancel => Err(Error::NotFound),
            Action::Confirm(_) if self.requester != account => Err(Error::NotFound),
            Action::Confirm(reason) => match &self.reason {
                Some(saved) if &saved.0 != reason => Err(Error::Conflict),
                saved => Ok(saved.is_some()),
            },
            Action::Approve | Action::Reject if self.requester == account => {
                Err(Error::SelfApproval)
            }
            Action::Approve | Action::Reject
                if risk != signer::RiskClass::R3 || self.reason.is_none() =>
            {
                Err(Error::NotFound)
            }
            Action::Reject if self.approved_by.is_some() => Err(Error::Conflict),
            Action::Reject => match self.rejected_by {
                Some(rejected) if rejected != account => Err(Error::Conflict),
                rejected => Ok(rejected.is_some()),
            },
            Action::Approve if self.rejected_by.is_some() => Err(Error::Conflict),
            Action::Approve => match self.approved_by {
                Some(approved) if approved != account => Err(Error::Conflict),
                approved => Ok(approved.is_some()),
            },
        }
    }
}

pub(crate) const CHARACTER_ACTIONS: [&str; 3] =
    ["player.kick", "player.message", "player.teleport"];

pub(crate) fn offers_character_action(agent: &Agent, op: &catalog::GameOperation) -> bool {
    agent.advertised_operations.iter().any(|advertised| {
        advertised.operation == op.name
            && advertised.operation_version == catalog::PHASE2_VERSION
            && advertised.kind == Kind::Command
    })
}

pub(crate) fn drain_owner<'a>(agents: &'a [Agent], node: &str) -> Option<&'a Agent> {
    let mut owners = agents
        .iter()
        .filter(|agent| agent.served_nodes.iter().any(|id| id == node));
    let owner = owners.by_ref().max_by_key(|agent| agent.owner_epoch)?;
    if agents.iter().any(|agent| {
        agent.agent_id != owner.agent_id
            && agent.owner_epoch >= owner.owner_epoch
            && agent.served_nodes.iter().any(|id| id == node)
    }) {
        return None;
    }
    (owner.connected
        && owner.advertised_operations.iter().any(|op| {
            op.operation == "node.drain"
                && op.operation_version == catalog::PHASE2_VERSION
                && op.kind == Kind::Command
        }))
    .then_some(owner)
}

fn binding_is_live(
    bindings: &[crate::control_http::AgentBinding],
    agent: &Agent,
    now: i64,
) -> bool {
    bindings.iter().any(|binding| {
        binding.agent_id == agent.agent_id
            && binding.allows_agent_scope(agent)
            && binding.current_result_key(now).is_some()
    })
}

pub(crate) fn required_permissions(op: &catalog::GameOperation) -> Result<Vec<Permission>, Error> {
    let mut scopes = permissions(op)?.to_vec();
    if let Some(read) = match op.name {
        name if CHARACTER_ACTIONS.contains(&name) => Some(Permission::GamePlayerRead),
        "node.drain" => Some(Permission::GameNodeRead),
        "world.state.set" => Some(Permission::GameWorldRead),
        _ => None,
    } {
        scopes.push(read);
    }
    Ok(scopes)
}

pub(crate) fn permissions(op: &catalog::GameOperation) -> Result<[Permission; 2], Error> {
    Ok([
        Permission::Access,
        op.permission.parse().map_err(|_| Error::InvalidInput)?,
    ])
}

pub(crate) fn definitions() -> impl Iterator<Item = &'static catalog::GameOperation> {
    catalog::GAME_OPERATIONS.iter().filter(|op| {
        op.phase == 2
            && op.kind == signer::Kind::Command
            && result_schema::has_phase2_schemas(op.name)
    })
}

pub(crate) fn parse_params(op: &catalog::GameOperation, raw: &str) -> Result<Value, Error> {
    if raw.len() > 65_536 || !canonical::valid_object(raw.as_bytes(), 32) {
        return Err(Error::InvalidInput);
    }
    let canonical::Json(params) = serde_json::from_str(raw).map_err(|_| Error::InvalidInput)?;
    if op.name == "sanction.revoke" && params["profile"] == "ban_account" {
        return Err(Error::Disabled);
    }
    if !result_schema::valid_phase2_params(op.name, &params)
        || op.name == "player.kick"
            && params["expected_session_generation"]
                .as_str()
                .is_none_or(|generation| generation.parse::<u64>().is_err())
        || op.name.starts_with("sanction.")
            && ["effective_at_ms", "prior_decision_revision"]
                .into_iter()
                .zip(["expires_at_ms", "decision_revision"])
                .any(|(earlier, later)| {
                    params[earlier]
                        .as_u64()
                        .zip(params[later].as_u64())
                        .is_some_and(|(earlier, later)| earlier >= later)
                })
        || params.get("preview_digest").is_some_and(|v| !v.is_null())
        || params.get("operation_id").is_some_and(|v| {
            v.as_str()
                .and_then(|v| v.parse::<Uuid>().ok())
                .is_none_or(|id| id.get_version_num() != 7 || v.as_str() != Some(&id.to_string()))
        })
    {
        return Err(Error::InvalidInput);
    }
    Ok(params)
}

pub(crate) fn validate_target(
    op: &catalog::GameOperation,
    target: &Target,
    params: &Value,
) -> Result<(), Error> {
    let world = target.world_id.is_some();
    let node = target.node_id.is_some();
    let character = target.character_id.is_some();
    let account = target.account_ref.is_some();
    if op.name == "ops.alerts.ack" && !world && !node {
        // The Platform queue has no authority to choose a global command owner.
        return Err(Error::Disabled);
    }
    let valid = match op.name {
        "node.drain" => node && !character && !account,
        "ops.alerts.ack" => (world || node) && !character && !account,
        "sanction.ban.account" => world && !character && account,
        "sanction.ban.character" | "player.kick" | "player.message" | "player.teleport" => {
            world && character && !account
        }
        "sanction.mute" | "sanction.unmute" => {
            world
                && character
                && (!account
                    || params.get("account_id").and_then(Value::as_str)
                        == target.account_ref.as_deref())
                && params.get("character_id").and_then(Value::as_str)
                    == target.character_id.as_deref()
        }
        "sanction.revoke" | "sanction.notation.add" => world && (account || character),
        _ => world && !node && !character && !account,
    };
    if !valid || !target.valid() {
        return Err(Error::InvalidInput);
    }
    Ok(())
}

fn validate_reason(reason: &signer::Reason) -> Result<(), Error> {
    if reason.code.is_empty()
        || reason.code.len() > 64
        || !reason
            .code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        || reason.text.trim().is_empty()
        || reason.text.len() > 2000
        || reason.text.chars().any(char::is_control)
        || reason.ticket_ref.as_ref().is_some_and(|v| {
            v.trim().is_empty() || v.len() > 128 || v.chars().any(char::is_control)
        })
    {
        return Err(Error::InvalidInput);
    }
    Ok(())
}

async fn actor_evidence(
    tx: &mut Tx<'_>,
    context: CheckContext,
    op: &catalog::GameOperation,
) -> Result<signer::Actor, CommandError> {
    let proof = context.session_proof.ok_or(CommandError::Denied)?;
    if oteryn_identity::credentials::sudo_account(&mut **tx, &proof.session_hash).await?
        != Some(context.account)
    {
        return Err(CommandError::Sudo);
    }
    let evidence: Option<(OffsetDateTime, String, OffsetDateTime)> = sqlx::query_as(
        "SELECT t.created_at,COALESCE(s.ip::text,''),s.sudo_until - interval '15 minutes'
         FROM web_sessions s JOIN account_mfa_tokens t ON t.account_id=s.account_id
         WHERE s.id_hash=$1 AND s.account_id=$2 AND t.token_hash=$3 AND t.purpose='grant'
         AND t.created_at<=clock_timestamp() AND t.expires_at>clock_timestamp()
         AND least(s.idle_expires_at,s.absolute_expires_at)>clock_timestamp()
         AND s.sudo_until>clock_timestamp()+interval '10 minutes'
         AND s.sudo_until<=clock_timestamp()+interval '15 minutes' FOR SHARE OF s,t",
    )
    .bind(proof.session_hash.as_slice())
    .bind(context.account)
    .bind(proof.grant_hash.as_slice())
    .fetch_optional(&mut **tx)
    .await?;
    let (mfa_at, ip, password_at) = evidence.ok_or(CommandError::Sudo)?;
    let step_up_at = if op.minimum == signer::RiskClass::R3 {
        let step: Option<Json<controls::StepUp>> =
            sqlx::query_scalar("SELECT data->$2 FROM web_sessions WHERE id_hash=$1")
                .bind(proof.session_hash.as_slice())
                .bind(controls::STEP_UP_NAME)
                .fetch_one(&mut **tx)
                .await?;
        let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut **tx)
            .await?;
        step.and_then(|step| current_totp_step(step.0, context.account, now))
            .ok_or(CommandError::Sudo)?
    } else {
        password_at
    };
    let roles = sqlx::query_scalar("SELECT r.key FROM roles r JOIN account_roles a ON a.role_id=r.id WHERE a.account_id=$1 ORDER BY r.key")
        .bind(context.account).fetch_all(&mut **tx).await?;
    Ok(signer::Actor {
        admin_id: context.account.to_string(),
        roles,
        permission: op.permission.into(),
        mfa_at: stamp(mfa_at)?,
        step_up_at: Some(stamp(step_up_at)?),
        ip_hash: format!("{:x}", Sha256::digest(ip.as_bytes())),
        session_ref: format!("{:x}", Sha256::digest(proof.session_hash)),
    })
}

pub(crate) fn current_totp_step(
    proof: controls::StepUp,
    account: Uuid,
    now: OffsetDateTime,
) -> Option<OffsetDateTime> {
    let at = OffsetDateTime::from_unix_timestamp(proof.step_up_at).ok()?;
    (proof.account == account && at <= now && now - at < Duration::minutes(5)).then_some(at)
}

fn fresh_step(stamp: Option<&str>, now: OffsetDateTime) -> bool {
    stamp
        .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok())
        .is_some_and(|at| at <= now && now - at < Duration::minutes(5))
}

fn stamp(at: OffsetDateTime) -> Result<String, Error> {
    at.replace_nanosecond(0)
        .map_err(|_| Error::InvalidInput)?
        .format(&Rfc3339)
        .map_err(|_| Error::InvalidInput)
}

fn digest(value: &impl serde::Serialize) -> Result<Vec<u8>, Error> {
    Ok(Sha256::digest(canonical::encode_wire(value).map_err(|_| Error::InvalidInput)?).to_vec())
}

async fn command_audit(
    tx: &mut Tx<'_>,
    id: Uuid,
    actor: Uuid,
    action: &str,
    after: Value,
) -> Result<(), Error> {
    audit::append(
        tx,
        audit::Entry {
            context: audit::AuditContext {
                actor: Some(actor),
                request_id: id,
            },
            action,
            target: &id.to_string(),
            before: Value::Null,
            after,
        },
    )
    .await?;
    Ok(())
}

/// Recheck an approved schedule while the claim owns the RBAC and delivery fences.
pub(super) async fn qualify_scheduled_delivery(
    tx: &mut Tx<'_>,
    request: &Request,
) -> Result<bool, Error> {
    let schedule: Option<(Option<Uuid>, bool)> = sqlx::query_as(
        "SELECT (approval->>'approver')::uuid,
                COALESCE(authorization_expires_at>clock_timestamp() AND state='executed',false)
         FROM admin_control_scheduled_commands WHERE intent_id=$1",
    )
    .bind(request.request_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((approver, current)) = schedule else {
        return Ok(true);
    };
    let mut reason = "commands-schedule-authority-expired";
    if let Some(approver) = approver.filter(|approver| current && *approver != request.actor) {
        let op = definitions()
            .find(|op| op.name == request.operation)
            .ok_or(Error::NotFound)?;
        // Read account state under the role fence without acquiring account row
        // locks in reverse order. A concurrent role writer must finish after claim.
        let active: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM accounts WHERE id=ANY($1)
             AND status='active' AND email_verified_at IS NOT NULL",
        )
        .bind([request.actor, approver].as_slice())
        .fetch_one(&mut **tx)
        .await?;
        let mut permitted = active == 2;
        for account in [request.actor, approver] {
            for scope in required_permissions(op)? {
                match rbac::Authorizer::<web::PortalIdentity>::check_permission(tx, account, scope)
                    .await
                {
                    Ok(()) => (),
                    Err(rbac::Error::Denied) => permitted = false,
                    Err(error) => return Err(error.into()),
                }
            }
        }
        if permitted {
            return Ok(true);
        }
        reason = "commands-schedule-scope";
    }
    sqlx::query(
        "UPDATE admin_control_requests SET status='cancelled',agent_id=NULL,
        delivered_at=NULL,updated_at=clock_timestamp() WHERE request_id=$1",
    )
    .bind(request.request_id)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE admin_control_scheduled_commands SET state='needs-reconfirmation',issue=$2
        WHERE intent_id=$1",
    )
    .bind(request.request_id)
    .bind(reason)
    .execute(&mut **tx)
    .await?;
    command_audit(
        tx,
        request.request_id,
        request.actor,
        "console.command.schedule_blocked",
        json!({"reason":reason}),
    )
    .await?;
    Ok(false)
}

/// Called after signature, assignment and epoch verification. Only an invalid
/// success payload for this exact command is audited for later reconciliation.
pub(super) async fn refuse_invalid_result(
    tx: &mut Tx<'_>,
    request: &Request,
    result: &signer::ResultEnvelope,
    _now: OffsetDateTime,
) -> Result<bool, Error> {
    if !invalid_success(request, result) {
        return Ok(false);
    }
    let console_command: bool = sqlx::query_scalar(
        "SELECT EXISTS(
        SELECT 1 FROM admin_control_command_intents WHERE dispatched=$1)",
    )
    .bind(request.request_id)
    .fetch_one(&mut **tx)
    .await?;
    if !console_command {
        return Ok(false);
    }
    audit::append(
        tx,
        audit::Entry {
            context: audit::AuditContext {
                actor: None,
                request_id: request.request_id,
            },
            action: "console.command.result_refused",
            target: &request.request_id.to_string(),
            before: json!({"status": request.status}),
            after: json!({"agent": result.agent_id}),
        },
    )
    .await?;
    Ok(true)
}

fn invalid_success(request: &Request, result: &signer::ResultEnvelope) -> bool {
    request.kind == Kind::Command
        && !request.dry_run
        && result.status == signer::Status::Succeeded
        && result.request_id == request.request_id
        && result.admin_operation_id == request.admin_operation_id
        && !result_schema::valid_operation_result(
            &request.operation,
            request.operation_version,
            &request.params,
            &result.result.0,
        )
}

#[cfg(test)]
#[path = "commands_tests.rs"]
mod tests;
