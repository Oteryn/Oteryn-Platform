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
pub(super) mod scheduled;
pub(crate) use scheduled::Schedule;
#[path = "correction_commands.rs"]
pub(crate) mod correction;
#[path = "placement_commands.rs"]
pub(crate) mod placement;
#[path = "staff_commands.rs"]
pub(crate) mod staff;
use staff::is_staff;

async fn load_intent<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    id: Uuid,
) -> Result<Option<Intent>, sqlx::Error> {
    sqlx::query_as(
        "SELECT i.*, (SELECT actor FROM audit_log
         WHERE request_id=i.id AND action='console.command.rejected') AS rejected_by,
         EXISTS (SELECT 1 FROM audit_log
         WHERE request_id=i.id AND actor=i.requester AND action='console.command.cancelled') AS cancelled
         FROM admin_control_command_intents i WHERE i.id=$1",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

async fn immediate_preview_id<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    intent: Uuid,
) -> Result<Option<Uuid>, Error> {
    Ok(sqlx::query_scalar(
        "SELECT (after->>'preview_id')::uuid FROM audit_log
         WHERE request_id=$1 AND action='console.command.confirmed' AND after ? 'preview_id'",
    )
    .bind(intent)
    .fetch_optional(executor)
    .await?
    .flatten())
}

/// The successful Game dry run of this intent, still current and still what the actor reviewed.
async fn bound_preview(
    tx: &mut Tx<'_>,
    intent: &Intent,
    review: &Review,
) -> Result<(Uuid, scheduled::PreviewReceipt, Vec<u8>), CommandError> {
    ownership_lock(tx, true).await?;
    let preview_id = immediate_preview_id(&mut **tx, intent.id)
        .await?
        .ok_or(Error::Unavailable)?;
    let receipt = scheduled::preview_receipt(tx, preview_id)
        .await?
        .ok_or(Error::Unavailable)?;
    let preview = scheduled::preview_digest(intent, None, &receipt)?;
    review.check_digest(&digest_hex(&preview))?;
    Ok((preview_id, receipt, preview))
}

async fn preview_bound(
    tx: &mut Tx<'_>,
    context: CheckContext,
    id: Uuid,
    receipt: &scheduled::PreviewReceipt,
) -> Result<(), Error> {
    command_audit(
        tx,
        id,
        context.account,
        "console.command.preview_bound",
        json!({"agent_id": receipt.agent_id, "owner_epoch": receipt.owner_epoch.to_string()}),
    )
    .await
}

type Tx<'a> = Transaction<'a, Postgres>;

#[derive(Debug, thiserror::Error)]
pub(crate) enum CommandError {
    #[error("sudo confirmation required")]
    Sudo,
    #[error("command expired")]
    Expired,
    #[error("a newer sanction decision supersedes this command")]
    Superseded,
    #[error("the character changed after the form was shown")]
    StaleRevision,
    #[error("another correction of this character is not finished")]
    CorrectionOpen,
    #[error("the last correction of this character is not published yet")]
    Unpublished,
    #[error("staff action limit reached")]
    RateLimited,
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
    /// Withdrawn by the requester before anything but a dry run was sent.
    pub cancelled: bool,
}

const ALERT_ACK: &str = "ops.alerts.ack";
const ALERT_LIST: &str = "ops.alerts.list";
const ALERT_SOURCE: &str = "console.command.alert_source";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ReceiptOwner {
    pub agent_id: String,
    pub owner_epoch: i64,
}

impl ReceiptOwner {
    fn matches(&self, agent: &Agent) -> bool {
        self.agent_id == agent.agent_id && self.owner_epoch == agent.owner_epoch
    }
}

pub(crate) struct AlertSource {
    pub request: Uuid,
    pub owner: ReceiptOwner,
    pub expires_at: OffsetDateTime,
}

#[derive(Clone)]
pub(crate) struct Commands {
    pub pool: PgPool,
    pub store: Store,
    pub signer: Option<(std::sync::Arc<signer::KeyRing>, String)>,
    enabled: bool,
    agent_bindings: Option<Vec<crate::control_http::AgentBinding>>,
    drain_bindings: Vec<crate::control_http::AgentBinding>,
    services: oteryn_characters::services::Settings,
    console_admission: bool,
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
            agent_bindings: None,
            console_admission: false,
            services: oteryn_characters::services::configured(),
            drain_bindings: crate::control_http::configured_bindings().unwrap_or_default(),
        }
    }

    pub(crate) fn with_agent_bindings(
        mut self,
        bindings: Vec<crate::control_http::AgentBinding>,
    ) -> Self {
        self.agent_bindings = Some(bindings);
        self
    }

    pub(crate) fn agent_bindings(&self) -> &[crate::control_http::AgentBinding] {
        self.agent_bindings.as_deref().unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn with_live_agent_requirement(self) -> Self {
        self.with_agent_bindings(crate::control_http::configured_bindings().unwrap_or_default())
    }

    pub(crate) fn with_console_admission(mut self) -> Self {
        self.console_admission = true;
        self
    }

    async fn check_live_agent(
        &self,
        tx: &mut Tx<'_>,
        op: &catalog::GameOperation,
        target: &Target,
    ) -> Result<(), CommandError> {
        if self.agent_bindings.is_some() || CHARACTER_ACTIONS.contains(&op.name) || owner_bound(op)
        {
            ownership_lock(tx, true).await?;
            let agents = self.store.current_channel_agents(&mut **tx).await?;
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
        // Browser sanctions use Support's journal, including revocation.
        self.store
            .phase2()
            .operation(name, catalog::PHASE2_VERSION)
            .filter(|op| {
                op.kind == signer::Kind::Command
                    && op.minimum <= signer::RiskClass::R3
                    && panel_operation_supported(op.name)
                    && (!self.console_admission || !op.name.starts_with("sanction."))
            })
            .ok_or(Error::Disabled)
    }

    /// Any command with a stored intent: `operation` or an allowlisted correction.
    pub(crate) fn command(&self, name: &str) -> Result<&'static catalog::GameOperation, Error> {
        self.operation(name).or_else(|error| {
            self.enabled()?;
            self.store
                .phase2()
                .dispatched(name, catalog::PHASE3_VERSION)
                .filter(|op| correction::is_correction(op))
                .ok_or(error)
        })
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
        let configured;
        let bindings = if let Some(bindings) = &self.agent_bindings {
            bindings
        } else {
            configured =
                crate::control_http::configured_bindings().map_err(|_| Error::Unavailable)?;
            &configured
        };
        Ok(
            binding_is_live(bindings, &owner, OffsetDateTime::now_utc().unix_timestamp())
                .then_some(owner),
        )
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
        if self.command(op.name).is_err() {
            return Some("commands-not-allowlisted");
        }
        if self.signer.is_none() {
            return Some("commands-signer-unavailable");
        }
        let bindings = self.agent_bindings.as_deref().or_else(|| {
            (op.name == "node.drain" || CHARACTER_ACTIONS.contains(&op.name) || owner_bound(op))
                .then_some(self.drain_bindings.as_slice())
        });
        (!Self::owner_available(op, agents, target, bindings))
            .then_some("commands-agent-unavailable")
    }

    pub(crate) fn owner_available(
        op: &catalog::GameOperation,
        agents: &[Agent],
        target: Option<&Target>,
        bindings: Option<&[crate::control_http::AgentBinding]>,
    ) -> bool {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let offered = |agent: &super::Agent| {
            agent.connected
                && bindings.is_none_or(|bindings| has_result_authority(bindings, agent, now))
                && agent.advertised_operations.iter().any(|entry| {
                    entry.operation == op.name
                        && entry.operation_version == catalog::PHASE2_VERSION
                        && entry.kind == super::Kind::Command
                })
        };
        let owner_offers = |target: &Target| {
            agents.iter().any(|agent| {
                agent.serves(target)
                    && offered(agent)
                    && bindings.as_ref().is_none_or(|bindings| {
                        bindings.iter().any(|binding| {
                            binding.agent_id == agent.agent_id
                                && binding.allows_agent_scope(agent)
                                && binding.allows_target(target)
                                && binding
                                    .current_result_key(OffsetDateTime::now_utc().unix_timestamp())
                                    .is_some()
                        })
                    })
                    && catalog::current_channel_owner(agent, agents)
            })
        };
        let global_owner =
            || catalog::global_alerts_owner(agents, op.name, Kind::Command).is_some_and(offered);
        target.map_or_else(
            || {
                agents.iter().filter(|agent| offered(agent)).any(|agent| {
                    let world = op.name != "node.drain"
                        && agent.served_worlds.iter().any(|id| {
                            owner_offers(&Target {
                                world_id: Some(id.clone()),
                                ..Default::default()
                            })
                        });
                    let node = op.name == "ops.alerts.ack"
                        && agent.served_nodes.iter().any(|id| {
                            owner_offers(&Target {
                                node_id: Some(id.clone()),
                                ..Default::default()
                            })
                        });
                    // A drain names a World and one of its nodes. Without a fixed node list
                    // the World alone decides here and the reviewed target names the node.
                    let drain = op.name == "node.drain"
                        && agent.served_worlds.iter().any(|world| {
                            let target = |node: Option<&String>| Target {
                                world_id: Some(world.clone()),
                                node_id: node.cloned(),
                                ..Default::default()
                            };
                            if agent.served_nodes.is_empty() {
                                owner_offers(&target(None))
                            } else {
                                agent
                                    .served_nodes
                                    .iter()
                                    .any(|node| owner_offers(&target(Some(node))))
                            }
                        });
                    world || node || drain
                }) || (op.name == "ops.alerts.ack" && global_owner())
            },
            |target| {
                if catalog::global_alerts(op.name, target) {
                    global_owner()
                } else {
                    (target.world_id.is_some() || target.node_id.is_some()) && owner_offers(target)
                }
            },
        )
    }

    pub fn authorizer(&self) -> rbac::Authorizer<web::PortalIdentity> {
        command_authorizer(&self.pool)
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

    pub(crate) fn alert_owner_available(
        &self,
        op: &catalog::GameOperation,
        agents: &[Agent],
        target: &Target,
        owner: &ReceiptOwner,
    ) -> bool {
        if op.name != ALERT_ACK || self.disabled_reason(op, agents, Some(target)).is_some() {
            return false;
        }
        if catalog::global_alerts(op.name, target) {
            return catalog::global_alerts_owner(agents, ALERT_LIST, Kind::Query)
                .is_some_and(|agent| owner.matches(agent))
                && catalog::global_alerts_owner(agents, op.name, Kind::Command)
                    .is_some_and(|agent| owner.matches(agent));
        }
        agents
            .iter()
            .find(|agent| owner.matches(agent))
            .is_some_and(|agent| {
                Self::owner_available(
                    op,
                    std::slice::from_ref(agent),
                    Some(target),
                    self.agent_bindings.as_deref(),
                )
            })
    }

    async fn require_alert_owner(
        &self,
        tx: &mut Tx<'_>,
        op: &catalog::GameOperation,
        target: &Target,
        owner: &ReceiptOwner,
    ) -> Result<(), CommandError> {
        ownership_lock(tx, true).await?;
        let agents = self.store.current_channel_agents(&mut **tx).await?;
        if !self.alert_owner_available(op, &agents, target, owner) {
            return Err(CommandError::Unavailable("commands-agent-unavailable"));
        }
        Ok(())
    }

    pub(crate) async fn preview_alert(
        &self,
        context: CheckContext,
        target: Target,
        alert_id: &str,
        source: AlertSource,
    ) -> Result<Uuid, CommandError> {
        let op = self.operation(ALERT_ACK)?;
        let params = parse_params(op, &json!({"alert_id": alert_id}).to_string())?;
        validate_target(op, &target, &params)?;

        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        let mut permissions = required_permissions(op)?;
        permissions.push(Permission::GameOpsRead);
        // The actor lock also serializes duplicate submissions of the same form.
        rbac::authorize_mutation(&mut tx, &[], &self.authorizer(), context, &permissions).await?;
        self.require_alert_owner(&mut tx, op, &target, &source.owner)
            .await?;
        if OffsetDateTime::now_utc() >= source.expires_at {
            return Err(CommandError::Expired);
        }
        let existing: Option<Uuid> = sqlx::query_scalar(
            "SELECT i.id FROM audit_log a
             JOIN admin_control_command_intents i ON i.id=a.request_id AND i.requester=a.actor
             WHERE a.actor=$1 AND a.action=$2 AND a.after->>'receipt'=$3
                 AND i.operation=$4 AND i.params=$5
             ORDER BY i.created_at, i.id LIMIT 1",
        )
        .bind(context.account)
        .bind(ALERT_SOURCE)
        .bind(source.request.to_string())
        .bind(op.name)
        .bind(&params)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(id) = existing {
            tx.commit().await?;
            return Ok(id);
        }

        let id = self
            .insert_preview(&mut tx, context, op, &target, &params, None)
            .await?;
        command_audit(
            &mut tx,
            id,
            context.account,
            ALERT_SOURCE,
            json!({"receipt": source.request, "owner": source.owner}),
        )
        .await?;
        tx.commit().await?;
        Ok(id)
    }

    async fn verified_world_revision(
        &self,
        context: CheckContext,
        target: &Target,
        params: &mut Value,
    ) -> Result<(), CommandError> {
        use crate::console::{Channel, Operation, StoredChannel};
        self.authorizer()
            .check(context, Permission::GameWorldRead)
            .await?;
        let world = target.world_id.as_deref().ok_or(Error::InvalidInput)?;
        let read = catalog::GAME_OPERATIONS
            .iter()
            .find(|op| op.name == Operation::World.name())
            .ok_or(Error::Disabled)?;
        let owner = world_agent(&self.pool, world, read)
            .await?
            .ok_or(Error::Unavailable)?;
        let channel =
            StoredChannel::configured(self.pool.clone()).map_err(|_| Error::Unavailable)?;
        let view = channel
            .read(
                context.account,
                &owner.agent_id,
                Operation::World,
                Some(world),
                None,
            )
            .await
            .map_err(|_| Error::Unavailable)?;
        let revision = view
            .result
            .filter(|result| !result.partial && !result.revision.trim().is_empty())
            .ok_or(Error::Conflict)?
            .revision;
        if params
            .get("expected_revision")
            .is_some_and(|supplied| supplied.as_str() != Some(&revision))
        {
            return Err(Error::Conflict.into());
        }
        params["expected_revision"] = revision.into();
        Ok(())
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
        if !generic_command(op) && self.console_admission {
            return Err(Error::InvalidInput.into());
        }
        // Staff commands need server-resolved ownership: only `preview_staff` admits them.
        if !generic_command(op)
            || is_staff(op)
            || (due_at.is_some() && op.name.starts_with("sanction."))
        {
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
        let mut params = parse_params(op, raw)?;
        validate_target(op, target, &params)?;
        if op.name == "world.state.set"
            && params["expected_revision"]
                .as_str()
                .is_none_or(|value| value.trim().is_empty())
        {
            return Err(Error::InvalidInput.into());
        }
        let world = target.world_id.as_deref().ok_or(Error::InvalidInput)?;
        if op.name == "world.state.set" && self.console_admission {
            self.verified_world_revision(context, target, &mut params)
                .await?;
        }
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
        rbac::authorize_mutation(
            tx,
            &[],
            &self.authorizer(),
            context,
            &required_permissions(op)?,
        )
        .await?;
        if let Some(operation_id) = params.get("operation_id").and_then(Value::as_str) {
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 20261207))")
                .bind(operation_id)
                .execute(&mut **tx)
                .await?;
            let original: Option<(Uuid, bool)> = sqlx::query_as(
                "SELECT id, requester=$2 AND operation=$3 AND target=$4 AND params=$5
                        AND s.due_at IS NOT DISTINCT FROM $6
                 FROM admin_control_command_intents i
                 LEFT JOIN admin_control_scheduled_commands s ON s.intent_id=i.id
                 WHERE params ? 'operation_id' AND params->>'operation_id'=$1
                 ORDER BY (dispatched IS NOT NULL) DESC, id LIMIT 1",
            )
            .bind(operation_id)
            .bind(context.account)
            .bind(op.name)
            .bind(Json(target))
            .bind(params)
            .bind(due_at)
            .fetch_optional(&mut **tx)
            .await?;
            match original {
                None => (),
                Some((existing, true)) => return Ok(existing),
                Some((_, false)) => return Err(Error::Conflict.into()),
            }
        }
        self.require_drain_owner(tx, op, target).await?;
        self.check_live_agent(tx, op, target).await?;
        self.insert_preview(tx, context, op, target, params, due_at)
            .await
    }

    async fn insert_preview(
        &self,
        tx: &mut Tx<'_>,
        context: CheckContext,
        op: &catalog::GameOperation,
        target: &Target,
        params: &Value,
        due_at: Option<OffsetDateTime>,
    ) -> Result<Uuid, CommandError> {
        let id = Uuid::now_v7();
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
                "operation": op.name, "target": target, "risk": catalog::risk(op, params),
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

    pub async fn pending(&self, viewer: Uuid, operations: &[&str]) -> Result<Vec<Intent>, Error> {
        self.enabled()?;
        Ok(sqlx::query_as(
            "SELECT i.*, NULL::uuid AS rejected_by, false AS cancelled FROM admin_control_command_intents i
             LEFT JOIN admin_control_scheduled_commands s ON s.intent_id=i.id
             WHERE i.requester<>$1 AND i.operation=ANY($2) AND i.operation<>$3 AND i.reason IS NOT NULL
             AND i.dispatched IS NULL AND i.created_at>clock_timestamp()-interval '15 minutes'
             AND NOT EXISTS (SELECT 1 FROM audit_log WHERE request_id=i.id
                             AND action='console.command.rejected')
             AND (s.intent_id IS NULL OR (s.state='pending' AND s.due_at>clock_timestamp()))
             AND EXISTS (SELECT 1 FROM admin_control_requests q WHERE q.status='succeeded'
                 AND q.expires_at>clock_timestamp() AND q.request_id=COALESCE(s.preview_id, (
                     SELECT (after->>'preview_id')::uuid FROM audit_log
                     WHERE request_id=i.id AND action='console.command.confirmed'
                 )))
             ORDER BY i.created_at, i.id LIMIT 100",
        )
        .bind(viewer)
        .bind(operations)
        .bind(catalog::RENAME)
        .fetch_all(&self.pool)
        .await?)
    }

    pub(crate) async fn reviewable(
        &self,
        intent: &Intent,
        op: &catalog::GameOperation,
        viewer: Uuid,
    ) -> Result<bool, CommandError> {
        if self.command(op.name).is_err() || staff::targets(op, &intent.target.0, viewer) {
            return Ok(false);
        }
        let now = OffsetDateTime::now_utc();
        let schedule = self.schedule(intent.id).await?;
        let ready = match &schedule {
            Some(schedule) => schedule.pending_for(intent, viewer, now),
            None => intent.pending_for(viewer, op.minimum, now),
        };
        if !ready {
            return Ok(false);
        }
        {
            let mut connection = self.pool.acquire().await?;
            let auth = self.authorizer();
            for permission in required_permissions(op)? {
                match auth
                    .check_subject_in(&mut connection, intent.requester, permission)
                    .await
                {
                    Ok(()) => (),
                    Err(rbac::Error::Denied) => return Ok(false),
                    Err(error) => return Err(error.into()),
                }
            }
        }
        match &schedule {
            Some(schedule) => self.reviewable_schedule(intent, schedule).await,
            None => Ok(self.approval_preview(intent, None).await?.is_some()),
        }
    }

    /// Approval uses the same scope as submission. Serializing under the row
    /// lock makes the winning actor and immutable intent the retry identity.
    pub async fn advance(
        &self,
        context: CheckContext,
        id: Uuid,
        action: Action,
        review: Review,
    ) -> Result<Uuid, CommandError> {
        let stage = action.verb();
        let result = self.decide(context, id, action, review).await;
        if let Err(error) = &result {
            self.audit_refused_decision(context, id, stage, error)
                .await?;
        }
        result
    }

    async fn decide(
        &self,
        context: CheckContext,
        id: Uuid,
        action: Action,
        review: Review,
    ) -> Result<Uuid, CommandError> {
        let saved = self.intent(id).await?;
        let op = if matches!(action, Action::Cancel) {
            all_definitions()
                .find(|op| op.name == saved.operation)
                .ok_or(Error::NotFound)?
        } else {
            self.command(&saved.operation)?
        };
        let permissions = required_permissions(op)?;
        let auth = self.authorizer();
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        if owner_bound(op) {
            let accounts = [saved.requester, staff::target_account(&saved.target.0)?];
            staff::authorize(self, &mut tx, context, &accounts, &permissions).await?;
        } else {
            rbac::authorize_mutation(&mut tx, &[saved.requester], &auth, context, &permissions)
                .await?;
        }
        sqlx::query("SELECT id FROM admin_control_command_intents WHERE id=$1 FOR UPDATE")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        let mut intent: Intent = load_intent(&mut *tx, id).await?.ok_or(Error::NotFound)?;
        if staff::targets(op, &intent.target.0, context.account) {
            return Err(CommandError::Denied);
        }
        if !matches!(action, Action::Cancel) {
            staff::parse_intent(op, &intent)?;
        }
        let schedule = Self::schedule_in(&mut tx, id).await?;
        if (self.console_admission || review.binding.is_some())
            && !matches!(action, Action::Cancel)
            && (requires_preview(op) || schedule.is_some())
            && review.binding.as_deref()
                != Some(
                    intent
                        .decision_token(action.verb(), schedule.as_ref())?
                        .as_str(),
                )
        {
            return Err(Error::Conflict.into());
        }
        if matches!(action, Action::Confirm(_))
            && (op.minimum >= signer::RiskClass::R3 || schedule.is_some())
        {
            intent.validate_confirmation(&review)?;
        }
        if let Some(schedule) = schedule {
            self.advance_schedule(&mut tx, context, intent, op, schedule, (action, review))
                .await?;
            tx.commit().await?;
            return Ok(id);
        }
        if intent.replayed(context.account, op.minimum, &action)? {
            tx.commit().await?;
            return Ok(id);
        }
        // Withdrawing sends nothing, so it needs neither a live agent nor a step-up.
        if matches!(action, Action::Cancel) {
            command_audit(
                &mut tx,
                id,
                context.account,
                "console.command.cancelled",
                json!({"operation": op.name}),
            )
            .await?;
            tx.commit().await?;
            return Ok(id);
        }
        // Previously stored generic intents must not bypass the mapped world
        // observation or the Platform ownership rule when they are advanced.
        staff::parse_intent(op, &intent)?;
        let world_link = world_preview(&mut *tx, id).await?;
        if !generic_command(op) && world_link.is_none() {
            return Err(Error::Conflict.into());
        }
        if let Some(link) = world_link {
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
        } else if op.name == "world.state.set" {
            return Err(Error::InvalidInput.into());
        }
        self.check_live_agent(&mut tx, op, &intent.target.0).await?;
        if let Action::Confirm(reason) = &action {
            validate_reason(op, reason, &intent.params)?;
        }
        let actor = actor_evidence(self, id, &mut tx, context, op).await?;
        let now: OffsetDateTime =
            sqlx::query_scalar("SELECT date_trunc('second', clock_timestamp())")
                .fetch_one(&mut *tx)
                .await?;
        if intent.created_at + Duration::minutes(15) <= now {
            return Err(CommandError::Expired);
        }
        self.require_drain_owner(&mut tx, op, &intent.target.0)
            .await?;
        self.check_live_agent(&mut tx, op, &intent.target.0).await?;
        if !matches!(action, Action::Reject) {
            if is_staff(op) {
                let confirming = matches!(action, Action::Confirm(_));
                self.require_staff_intent(&mut tx, &mut intent, now, confirming)
                    .await?;
            } else if correction::is_correction(op) {
                self.require_correction(&mut tx, op, &intent.target.0, &intent.params)
                    .await?;
            }
        }
        let mut reviewed_owner = None;
        let approval = match action {
            Action::Confirm(reason) => {
                let preview_id = requires_preview(op).then(Uuid::now_v7);
                sqlx::query("UPDATE admin_control_command_intents SET reason=$2,requester_evidence=$3,params=$4 WHERE id=$1")
                    .bind(id).bind(Json(&reason)).bind(Json(&actor)).bind(&intent.params).execute(&mut *tx).await?;
                command_audit(
                    &mut tx,
                    id,
                    context.account,
                    "console.command.confirmed",
                    json!({
                        "reason": reason, "actor": actor, "preview_id": preview_id,
                    }),
                )
                .await?;
                intent.reason = Some(Json(reason));
                intent.requester_evidence = Some(Json(actor));
                if let Some(preview_id) = preview_id {
                    self.dispatch(&mut tx, &intent, op, None, preview_id)
                        .await?;
                }
                None
            }
            Action::Cancel => return Err(Error::NotFound.into()),
            Action::Execute => {
                if !single_operator(op.name) {
                    return Err(Error::NotFound.into());
                }
                let (preview_id, receipt, preview) =
                    bound_preview(&mut tx, &intent, &review).await?;
                preview_bound(&mut tx, context, id, &receipt).await?;
                // The step-up of this action goes on the wire. The one given for
                // the dry run stays in the confirmation audit.
                sqlx::query(
                    "UPDATE admin_control_command_intents SET requester_evidence=$2 WHERE id=$1",
                )
                .bind(id)
                .bind(Json(&actor))
                .execute(&mut *tx)
                .await?;
                command_audit(
                    &mut tx,
                    id,
                    context.account,
                    "console.command.executed",
                    json!({
                        "actor": actor, "reason": intent.reason, "preview_id": preview_id,
                        "preview_digest": digest_hex(&preview),
                    }),
                )
                .await?;
                intent.requester_evidence = Some(Json(actor));
                intent.params["preview_digest"] = receipt.preview["digest"].clone();
                reviewed_owner = Some((receipt.agent_id, receipt.owner_epoch));
                None
            }
            Action::Approve | Action::Reject => {
                for scope in permissions {
                    auth.check_subject_in(&mut tx, intent.requester, scope)
                        .await?;
                }
                let original = &intent.requester_evidence.as_ref().ok_or(Error::Conflict)?.0;
                if !fresh_step(original.step_up_at.as_deref(), now) {
                    return Err(CommandError::Expired);
                }
                let rejecting = matches!(action, Action::Reject);
                let (_, receipt, preview) = bound_preview(&mut tx, &intent, &review).await?;
                if !rejecting {
                    preview_bound(&mut tx, context, id, &receipt).await?;
                }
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
                if rejecting {
                    None
                } else {
                    // The staff profile carries the digest only when executing R4.
                    if !is_staff(op) || catalog::risk(op, &intent.params) == signer::RiskClass::R4 {
                        intent.params["preview_digest"] = receipt.preview["digest"].clone();
                    }
                    reviewed_owner = Some((receipt.agent_id, receipt.owner_epoch));
                    Some(approval)
                }
            }
        };
        // Only the bound preview of an approval or of a single operator sets the owner.
        if !requires_preview(op) || reviewed_owner.is_some() {
            self.dispatch(&mut tx, &intent, op, approval, intent.id)
                .await?;
            if let Some((agent, epoch)) = reviewed_owner {
                command_audit(
                    &mut tx,
                    id,
                    context.account,
                    "console.command.preview_dispatched",
                    json!({"agent_id": agent, "owner_epoch": epoch.to_string()}),
                )
                .await?;
            }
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
            ownership_lock(tx, true).await?;
            let agents = self.store.agents_in(&mut **tx).await?;
            if drain_owner(&agents, target).is_none()
                || self.disabled_reason(op, &agents, Some(target)).is_some()
            {
                return Err(Error::Unavailable);
            }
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
        if !dry_run
            && requires_second_person(op)
            && approval
                .as_ref()
                .is_none_or(|a| a.approver == intent.requester)
        {
            return Err(Error::SelfApproval.into());
        }
        if op.name == "world.state.set"
            && intent.params["expected_revision"]
                .as_str()
                .is_none_or(|rev| rev.trim().is_empty())
        {
            return Err(Error::Conflict.into());
        }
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
        validate_target(op, &intent.target.0, &intent.params)?;
        if is_staff(op) && !dry_run {
            self.record_staff_dispatch(tx, intent, op, approved_by)
                .await?;
        }
        if correction::is_correction(op) && !dry_run {
            self.record_correction_dispatch(tx, intent, op, approved_by)
                .await?;
        }
        self.require_drain_owner(tx, op, &intent.target.0).await?;
        self.check_live_agent(tx, op, &intent.target.0).await?;
        let alert_owner: Option<Json<ReceiptOwner>> = if op.name == ALERT_ACK {
            sqlx::query_scalar(
                "SELECT after->'owner' FROM audit_log
                 WHERE request_id=$1 AND actor=$2 AND action=$3",
            )
            .bind(intent.id)
            .bind(intent.requester)
            .bind(ALERT_SOURCE)
            .fetch_optional(&mut **tx)
            .await?
        } else {
            None
        };
        if let Some(Json(owner)) = &alert_owner {
            self.authorizer()
                .check_subject_in(tx, intent.requester, Permission::GameOpsRead)
                .await?;
            self.require_alert_owner(tx, op, &intent.target.0, owner)
                .await?;
        }
        let Target {
            world_id,
            node_id,
            character_id,
            account_ref,
        } = intent.target.0.clone();
        let operation_id = if dry_run {
            id
        } else {
            let key = if op.name == catalog::PLACEMENT {
                "transfer_operation_id"
            } else {
                "operation_id"
            };
            intent
                .params
                .get(key)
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
            risk_class: catalog::risk(op, &intent.params),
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
        if let Some(Json(owner)) = alert_owner
            && !catalog::global_alerts(op.name, &intent.target.0)
        {
            Store::bind_phase2_route(tx, &request, &owner.agent_id, owner.owner_epoch).await?;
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
    /// The requester of a single-operator command sends it after its Game preview.
    Execute,
    Cancel,
    Reject,
}

#[derive(Default)]
pub(crate) struct Review {
    pub target: Option<String>,
    pub digest: Option<String>,
    pub binding: Option<String>,
}

fn digest_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl Review {
    fn check_digest(&self, expected: &str) -> Result<(), Error> {
        if self.digest.as_deref() != Some(expected) {
            return Err(Error::Conflict);
        }
        Ok(())
    }
}

impl Action {
    fn verb(&self) -> &'static str {
        match self {
            Self::Confirm(_) => "confirm",
            Self::Approve => "approve",
            Self::Execute => "execute",
            Self::Reject => "reject",
            Self::Cancel => "cancel",
        }
    }
}

impl Intent {
    pub fn confirmation_target(&self) -> String {
        let target = &self.target.0;
        [
            &target.character_id,
            &target.node_id,
            &target.account_ref,
            &target.world_id,
        ]
        .into_iter()
        .find_map(|value| value.clone())
        .unwrap_or_else(|| self.id.to_string())
    }

    pub fn confirmation_digest(&self) -> Result<String, Error> {
        Ok(digest_hex(&digest(&(
            self.id,
            &self.operation,
            &self.target.0,
            self.reviewed_params(false),
        ))?))
    }

    /// What a decision is bound to. A sanction revision and end exist only once the
    /// requester confirmed, so the confirmation itself never depends on them.
    fn reviewed_params(&self, review: bool) -> std::borrow::Cow<'_, Value> {
        let staff = catalog::StaffOperation::lookup(&self.operation).is_some();
        if review || !staff {
            return std::borrow::Cow::Borrowed(&self.params);
        }
        std::borrow::Cow::Owned(staff::requested_params(&self.params))
    }

    fn validate_confirmation(&self, review: &Review) -> Result<(), Error> {
        review.check_digest(&self.confirmation_digest()?)?;
        if review.target.as_deref() != Some(&self.confirmation_target()) {
            return Err(Error::Conflict);
        }
        Ok(())
    }

    pub(crate) fn acknowledgement(
        &self,
        preview: Option<Uuid>,
        review: bool,
    ) -> Result<String, Error> {
        let payload = canonical::encode_wire(&(
            self.id,
            &self.operation,
            &self.target.0,
            self.reviewed_params(review),
            preview,
            review,
        ))
        .map_err(|_| Error::InvalidInput)?;
        Ok(hex::encode(Sha256::digest(payload)))
    }

    pub(crate) fn decision_token(
        &self,
        verb: &str,
        schedule: Option<&Schedule>,
    ) -> Result<String, Error> {
        let review = verb != "confirm";
        let data = (
            self.id,
            verb,
            &self.operation,
            &self.target.0,
            self.reviewed_params(review),
            review.then_some(&self.reason),
            schedule.map(|s| (s.due_at, if review { s.preview_id } else { None })),
        );
        Ok(hex::encode(Sha256::digest(
            canonical::encode_wire(&data).map_err(|_| Error::InvalidInput)?,
        )))
    }

    pub fn pending_for(&self, account: Uuid, risk: signer::RiskClass, now: OffsetDateTime) -> bool {
        !single_operator(&self.operation)
            && (risk >= signer::RiskClass::R3 || self.operation == "node.drain")
            && self.ready_for_review(account, now)
    }

    pub(crate) fn ready_for_review(&self, account: Uuid, now: OffsetDateTime) -> bool {
        self.requester != account
            && self.reason.is_some()
            && self.dispatched.is_none()
            && self.rejected_by.is_none()
            && !self.cancelled
            && self.created_at + Duration::minutes(15) > now
            && self.has_fresh_step(now)
    }

    /// Previewed by this account and still waiting for its confirmation.
    pub(crate) fn confirmable(&self, account: Uuid, now: OffsetDateTime) -> bool {
        self.requester == account
            && self.reason.is_none()
            && !self.closed()
            && self.created_at + Duration::minutes(15) > now
    }

    /// Withdrawn or rejected before it was sent: no further decision.
    fn closed(&self) -> bool {
        self.cancelled || self.rejected_by.is_some()
    }

    /// Confirmed by this account and waiting for the same account to send it.
    pub(crate) fn ready_to_execute(&self, account: Uuid, now: OffsetDateTime) -> bool {
        self.reason.is_some() && self.withdrawable(account, now)
    }

    pub(crate) fn withdrawable(&self, account: Uuid, now: OffsetDateTime) -> bool {
        single_operator(&self.operation)
            && self.requester == account
            && self.dispatched.is_none()
            && !self.closed()
            && self.created_at + Duration::minutes(15) > now
    }

    fn has_fresh_step(&self, now: OffsetDateTime) -> bool {
        self.requester_evidence
            .as_ref()
            .is_some_and(|actor| fresh_step(actor.step_up_at.as_deref(), now))
    }

    fn replayed(
        &self,
        account: Uuid,
        risk: signer::RiskClass,
        action: &Action,
    ) -> Result<bool, Error> {
        let single = single_operator(&self.operation);
        match action {
            Action::Execute | Action::Cancel if !single || self.requester != account => {
                Err(Error::NotFound)
            }
            Action::Approve | Action::Reject if single => Err(Error::NotFound),
            // Only the earlier two-person flow could reject a rename; that stays final.
            Action::Execute | Action::Cancel if self.rejected_by.is_some() => Err(Error::Conflict),
            Action::Cancel if self.dispatched.is_some() => Err(Error::Conflict),
            Action::Cancel => Ok(self.cancelled),
            Action::Confirm(_) if self.requester != account => Err(Error::NotFound),
            Action::Confirm(_) | Action::Execute if self.cancelled => Err(Error::Conflict),
            Action::Execute if self.reason.is_none() => Err(Error::Conflict),
            Action::Execute => Ok(self.dispatched.is_some()),
            Action::Confirm(reason) => match &self.reason {
                Some(saved) if &saved.0 != reason => Err(Error::Conflict),
                saved => Ok(saved.is_some()),
            },
            Action::Approve | Action::Reject if self.requester == account => {
                Err(Error::SelfApproval)
            }
            Action::Approve | Action::Reject
                if (risk < signer::RiskClass::R3 && self.operation != "node.drain")
                    || self.reason.is_none() =>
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

pub(crate) fn has_result_authority(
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

/// A drain closes the whole World's admission, so its target names the World and the node.
pub(crate) fn drain_owner<'a>(agents: &'a [Agent], target: &Target) -> Option<&'a Agent> {
    if target.world_id.is_none() || target.node_id.is_none() {
        return None;
    }
    let owner = agents
        .iter()
        .filter(|agent| agent.serves(target))
        .max_by_key(|agent| agent.owner_epoch)?;
    (catalog::current_channel_owner(owner, agents)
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

pub(crate) fn permissions(op: &catalog::GameOperation) -> Result<[Permission; 2], Error> {
    Ok([
        Permission::Access,
        op.permission.parse().map_err(|_| Error::InvalidInput)?,
    ])
}

/// This command needs the verified world revision collected by the world wizard.
pub(crate) fn generic_command(op: &catalog::GameOperation) -> bool {
    op.name != "world.state.set"
}

pub(super) fn command_authorizer(pool: &PgPool) -> rbac::Authorizer<web::PortalIdentity> {
    rbac::Authorizer::new(pool.clone(), web::PortalIdentity::configured(pool.clone()))
        .with_game_flags(rbac::GamePermissionFlags {
            enabled: true,
            deploy: false,
        })
}

/// Needs a Game dry run, a TOTP step-up and a decision bound to what was reviewed.
pub(crate) fn requires_preview(op: &catalog::GameOperation) -> bool {
    op.minimum >= signer::RiskClass::R3 || op.name == "node.drain"
}

/// Needs a second person on top of [`requires_preview`].
pub(crate) fn requires_second_person(op: &catalog::GameOperation) -> bool {
    requires_preview(op) && !single_operator(op.name)
}

/// gpo-7: a staff rename "requires a successful Game dry run before execution
/// and uses one requester". Every other previewed command needs two people.
pub(crate) fn single_operator(operation: &str) -> bool {
    operation == catalog::RENAME
}

pub(crate) fn panel_operation_supported(name: &str) -> bool {
    name != "sanction.ban.account"
}

pub(crate) fn required_permissions(op: &catalog::GameOperation) -> Result<Vec<Permission>, Error> {
    let mut scopes = permissions(op)?.to_vec();
    match op.name {
        "world.state.set" => scopes.push(Permission::GameWorldRead),
        "node.drain" => scopes.push(Permission::GameNodeRead),
        name if CHARACTER_ACTIONS.contains(&name) || owner_bound(op) => {
            scopes.push(Permission::GamePlayerRead);
        }
        _ => (),
    }
    // Lifting shows and names an existing sanction.
    if op.name == catalog::StaffOperation::Unban.name() {
        scopes.push(Permission::GameSanctionRead);
    }
    Ok(scopes)
}

#[test]
fn adm2_world_state_requires_read_and_config_grants() -> Result<(), Error> {
    let op = definitions()
        .find(|op| op.name == "world.state.set")
        .ok_or(Error::NotFound)?;
    assert_eq!(
        required_permissions(op)?,
        [
            Permission::Access,
            Permission::GameWorldConfig,
            Permission::GameWorldRead
        ]
    );
    Ok(())
}

pub(crate) fn definitions() -> impl Iterator<Item = &'static catalog::GameOperation> {
    catalog::GAME_OPERATIONS.iter().filter(|op| {
        op.phase == 2
            && op.kind == signer::Kind::Command
            && result_schema::has_phase2_schemas(op.name)
    })
}

/// Every operation a stored browser intent can hold. The generic, typed and
/// scheduled forms use `definitions`; staff commands have their own forms.
pub(crate) fn all_definitions() -> impl Iterator<Item = &'static catalog::GameOperation> {
    definitions().chain(catalog::STAFF_OPERATIONS).chain(
        catalog::CORRECTIONS
            .iter()
            .filter_map(|name| catalog::correction_operation(name)),
    )
}

/// Commands on one character whose current owner Platform must prove. They name
/// the account, and their reason names the case.
pub(crate) fn owner_bound(op: &catalog::GameOperation) -> bool {
    is_staff(op) || correction::is_correction(op)
}

pub(crate) fn parse_params(op: &catalog::GameOperation, raw: &str) -> Result<Value, Error> {
    if raw.len() > 65_536 || !canonical::valid_object(raw.as_bytes(), 32) {
        return Err(Error::InvalidInput);
    }
    let canonical::Json(params) = serde_json::from_str(raw).map_err(|_| Error::InvalidInput)?;
    // The pinned schema also admits `namelock`, a phase-3 sanction.
    if op.name == "sanction.revoke"
        && (params["profile"] == "ban_account" || params["profile"] == "namelock")
    {
        return Err(Error::Disabled);
    }
    if !result_schema::valid_phase2_params(op.name, &params)
        || (op.name == "player.kick" && !valid_session_generation(&params))
        || !valid_sanction_revisions_and_expiry(&params)
        || params.get("preview_digest").is_some_and(|v| !v.is_null())
        || (op.name == "player.kick"
            && params
                .get("expected_session_generation")
                .is_some_and(|generation| {
                    generation
                        .as_str()
                        .and_then(|raw| raw.parse::<u64>().ok())
                        .is_none()
                }))
        || (op.name == "sanction.revoke" && params["profile"] == "ban_account")
        || params["effective_at_ms"]
            .as_u64()
            .zip(params["expires_at_ms"].as_u64())
            .is_some_and(|(effective, expires)| effective >= expires)
        || params["prior_decision_revision"]
            .as_u64()
            .zip(params["decision_revision"].as_u64())
            .is_some_and(|(prior, next)| prior >= next)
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

fn valid_session_generation(params: &Value) -> bool {
    params["expected_session_generation"]
        .as_str()
        .and_then(|value| value.parse::<u64>().ok())
        .is_some_and(|generation| generation > 0)
}

fn valid_sanction_revisions_and_expiry(params: &Value) -> bool {
    let ordered = |before: &str, after: &str| {
        params[before]
            .as_u64()
            .zip(params[after].as_u64())
            .is_none_or(|(before, after)| before < after)
    };
    ordered("effective_at_ms", "expires_at_ms")
        && ordered("prior_decision_revision", "decision_revision")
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
    let valid = match op.name {
        "node.drain" => world && node && !character && !account,
        "ops.alerts.ack" => !character && !account,
        "sanction.ban.account" => world && !character && account,
        "sanction.ban.character" | "player.kick" | "player.message" | "player.teleport" => {
            world && character && !account
        }
        "sanction.mute" | "sanction.unmute" => {
            world
                && character
                && target
                    .account_ref
                    .as_deref()
                    .is_none_or(|id| params.get("account_id").and_then(Value::as_str) == Some(id))
                && params.get("character_id").and_then(Value::as_str)
                    == target.character_id.as_deref()
        }
        "sanction.revoke" => world && character && !account && params["profile"] == "ban_character",
        "sanction.notation.add" => world && (account || character),
        // ACCOUNT scope has no character and stays with Platform sanctions.
        _ if owner_bound(op) => world && !node && character && account,
        _ => world && !node && !character && !account,
    };
    if !valid || !target.valid() {
        return Err(Error::InvalidInput);
    }
    Ok(())
}

fn validate_reason(
    op: &catalog::GameOperation,
    reason: &signer::Reason,
    params: &Value,
) -> Result<(), Error> {
    if reason.code.is_empty()
        || reason.code.len() > 64
        || !reason
            .code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        || reason.text.trim().is_empty()
        || reason.text.len() > 2000
        || reason.text.chars().any(char::is_control)
        || (owner_bound(op) && reason.ticket_ref.is_none())
        || reason.ticket_ref.as_ref().is_some_and(|v| {
            v.trim().is_empty() || v.len() > 128 || v.chars().any(char::is_control)
        })
        || (!matches!(op.name, "sanction.mute" | "sanction.unmute")
            && params.get("reason_code").is_some_and(|v| {
                v.as_str() != Some(&reason.code)
                    && v.as_u64()
                        .is_none_or(|code| code.to_string() != reason.code)
            }))
    {
        return Err(Error::InvalidInput);
    }
    Ok(())
}

pub(crate) fn session_ref(session_hash: &[u8]) -> String {
    hex::encode(Sha256::digest(session_hash))
}

pub(crate) async fn recent_totp(
    connection: &mut sqlx::PgConnection,
    account: Uuid,
    session_hash: &[u8],
    intent: Option<Uuid>,
) -> Result<Option<OffsetDateTime>, sqlx::Error> {
    let at: Option<OffsetDateTime> = sqlx::query_scalar(
        "SELECT created_at FROM audit_log
         WHERE actor=$1 AND action='console.command.totp_verified' AND target=$2
           AND ($3::uuid IS NULL OR request_id=$3)
           AND created_at>clock_timestamp()-interval '5 minutes'
           AND created_at<=clock_timestamp()
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(account)
    .bind(session_ref(session_hash))
    .bind(intent)
    .fetch_optional(connection)
    .await?;
    let now = OffsetDateTime::now_utc();
    Ok(at.filter(|at| {
        current_totp_step(
            controls::StepUp {
                account,
                step_up_at: at.unix_timestamp(),
            },
            account,
            now,
        )
        .is_some()
    }))
}

pub(super) async fn actor_evidence(
    commands: &Commands,
    id: Uuid,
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
    let totp_time = if requires_preview(op) {
        let bound = command_totp(&mut **tx, context, id).await?;
        let audited = recent_totp(
            tx,
            context.account,
            &proof.session_hash,
            commands.console_admission.then_some(id),
        )
        .await?;
        Some(bound.or(audited).ok_or(CommandError::Sudo)?)
    } else {
        None
    };
    let evidence: Option<(OffsetDateTime, String, Option<OffsetDateTime>)> = sqlx::query_as(
        "SELECT t.created_at,COALESCE(s.ip::text,''),s.sudo_until - interval '15 minutes'
         FROM web_sessions s JOIN account_mfa_tokens t ON t.account_id=s.account_id
         WHERE s.id_hash=$1 AND s.account_id=$2 AND t.token_hash=$3 AND t.purpose='grant'
         AND t.created_at<=clock_timestamp() AND t.expires_at>clock_timestamp()
         AND least(s.idle_expires_at,s.absolute_expires_at)>clock_timestamp()
         AND (s.sudo_until>clock_timestamp()+interval '10 minutes'
         AND s.sudo_until<=clock_timestamp()+interval '15 minutes') FOR SHARE OF s,t",
    )
    .bind(proof.session_hash.as_slice())
    .bind(context.account)
    .bind(proof.grant_hash.as_slice())
    .fetch_optional(&mut **tx)
    .await?;
    let (mfa_at, ip, sudo_at) = evidence.ok_or(CommandError::Sudo)?;
    let step_up_at = match totp_time {
        Some(at) => at,
        None => sudo_at.ok_or(CommandError::Sudo)?,
    };
    let roles = sqlx::query_scalar("SELECT r.key FROM roles r JOIN account_roles a ON a.role_id=r.id WHERE a.account_id=$1 ORDER BY r.key")
        .bind(context.account).fetch_all(&mut **tx).await?;
    Ok(signer::Actor {
        admin_id: context.account.to_string(),
        roles,
        permission: op.permission.into(),
        mfa_at: stamp(mfa_at)?,
        step_up_at: Some(stamp(step_up_at)?),
        ip_hash: hex::encode(Sha256::digest(ip.as_bytes())),
        session_ref: session_ref(&proof.session_hash),
    })
}

pub(crate) async fn command_totp<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    context: CheckContext,
    id: Uuid,
) -> Result<Option<OffsetDateTime>, sqlx::Error> {
    let Some(proof) = context.session_proof else {
        return Ok(None);
    };
    let row: Option<(Option<Json<controls::BoundStepUp>>, OffsetDateTime)> = sqlx::query_as(
        "SELECT data->$2,clock_timestamp() FROM web_sessions WHERE id_hash=$1 AND account_id=$3",
    )
    .bind(proof.session_hash.as_slice())
    .bind(controls::BOUND_STEP_UP_NAME)
    .bind(context.account)
    .fetch_optional(executor)
    .await?;
    Ok(row.and_then(|(bound, now)| {
        let bound = bound?.0;
        let grant_hash: [u8; 32] = Sha256::digest(bound.grant.as_bytes()).into();
        if bound.request_id != id || grant_hash != proof.grant_hash {
            return None;
        }
        validated_totp(Some(bound.step), context.account, now)
    }))
}

fn validated_totp(
    step: Option<controls::StepUp>,
    account: Uuid,
    now: OffsetDateTime,
) -> Option<OffsetDateTime> {
    let step = step.filter(|step| step.account == account)?;
    current_totp_step(step, account, now)
}

#[test]
fn adm2_world_totp_requires_fresh_evidence_for_the_session_account() {
    let now = OffsetDateTime::now_utc();
    let account = Uuid::now_v7();
    let mut step = controls::StepUp {
        account,
        step_up_at: now.unix_timestamp(),
    };
    assert!(validated_totp(None, account, now).is_none());
    assert!(validated_totp(Some(step), account, now).is_some());
    assert!(validated_totp(Some(step), Uuid::now_v7(), now).is_none());
    step.step_up_at -= 300;
    assert!(validated_totp(Some(step), account, now).is_none());
}

pub(crate) fn current_totp_step(
    proof: controls::StepUp,
    account: Uuid,
    now: OffsetDateTime,
) -> Option<OffsetDateTime> {
    let at = OffsetDateTime::from_unix_timestamp(proof.step_up_at).ok()?;
    (proof.account == account && at <= now && now - at < Duration::minutes(5)).then_some(at)
}

pub(super) fn fresh_step(stamp: Option<&str>, now: OffsetDateTime) -> bool {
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

/// Audit a qualified but invalid success without changing the command state.
pub(super) async fn refuse_invalid_result(
    tx: &mut Tx<'_>,
    request: &Request,
    result: &signer::ResultEnvelope,
    payload: &Value,
    now: OffsetDateTime,
) -> Result<bool, Error> {
    if !result_schema::valid_operation_frame(request, result, payload, now)
        || !invalid_success(request, result)
    {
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
    let refused: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audit_log WHERE request_id=$1
         AND action='console.command.result_refused' AND after->>'agent'=$2)",
    )
    .bind(request.request_id)
    .bind(&result.agent_id)
    .fetch_one(&mut **tx)
    .await?;
    if refused {
        return Ok(true);
    }
    if request.operation == "node.drain"
        || request.status.permits(Status::Failed)
        || (request.status == Status::Expired
            && request.delivered_at.is_some()
            && result
                .completed_at
                .as_deref()
                .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok())
                .is_some_and(|at| {
                    at <= now
                        && at < request.expires_at
                        && result_schema::completed_after_issuance(request, at)
                })
            && !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM admin_control_results
                WHERE request_id=$1 AND status='expired')",
            )
            .bind(request.request_id)
            .fetch_one(&mut **tx)
            .await?)
    {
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
                after: json!({"status": request.status, "agent": result.agent_id}),
            },
        )
        .await?;
        return Ok(true);
    }
    Ok(false)
}

fn invalid_success(request: &Request, result: &signer::ResultEnvelope) -> bool {
    request.kind == Kind::Command
        && !request.dry_run
        && result.status == signer::Status::Succeeded
        && result.error.is_none()
        && result.progress.is_none()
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
pub(super) mod tests;

#[cfg(test)]
#[test]
fn adm2_world_success_matches_requested_effect() {
    assert!(result_schema::valid_operation_result(
        "world.motd.set",
        1,
        &json!({"text": ""}),
        &json!({"text": ""}),
    ));
    assert!(!result_schema::valid_operation_result(
        "world.motd.set",
        1,
        &json!({"text": ""}),
        &json!({"text": "old"}),
    ));
    assert!(!result_schema::valid_operation_result(
        "world.state.set",
        1,
        &json!({"state": "closed"}),
        &json!({"state": "open", "previous_state": "open", "sessions_kicked": 0}),
    ));
}

#[test]
fn adm2_world_shared_commands_preserve_pinned_input_boundaries()
-> Result<(), Box<dyn std::error::Error>> {
    for (name, vector) in [
        (
            "sanction.mute",
            include_str!("fixtures/admin-control-v1/vectors/phase-2/sanction.mute-valid.json"),
        ),
        (
            "sanction.unmute",
            include_str!("fixtures/admin-control-v1/vectors/phase-2/sanction.unmute-valid.json"),
        ),
    ] {
        let vector: Value = serde_json::from_str(vector)?;
        let op = definitions()
            .find(|op| op.name == name)
            .ok_or(Error::NotFound)?;
        let params = parse_params(op, &vector["request"]["params"].to_string())?;
        let target = serde_json::from_value(vector["request"]["target"].clone())?;
        let reason = serde_json::from_value(vector["request"]["reason"].clone())?;
        validate_target(op, &target, &params)?;
        validate_reason(op, &reason, &params)?;
    }
    let op = definitions()
        .find(|op| op.name == "player.kick")
        .ok_or(Error::NotFound)?;
    assert!(
        parse_params(
            op,
            r#"{"expected_session_generation":"18446744073709551615"}"#
        )
        .is_ok()
    );
    assert!(
        parse_params(
            op,
            r#"{"expected_session_generation":"18446744073709551616"}"#
        )
        .is_err()
    );
    let op = definitions()
        .find(|op| op.name == "sanction.revoke")
        .ok_or(Error::NotFound)?;
    let vector: Value = serde_json::from_str(include_str!(
        "fixtures/admin-control-v1/vectors/phase-2/sanction.revoke-valid.json"
    ))?;
    assert!(matches!(
        parse_params(op, &vector["request"]["params"].to_string()),
        Err(Error::Disabled)
    ));
    Ok(())
}

#[test]
fn adm2_world_shared_result_validation_rejects_different_analytics_filters()
-> Result<(), serde_json::Error> {
    let mut vector: Value = serde_json::from_str(include_str!(
        "fixtures/admin-control-v1/vectors/phase-2/analytics.query.top_wealth-valid.json"
    ))?;
    assert!(result_schema::valid_operation_result(
        "analytics.query",
        1,
        &vector["request"]["params"],
        &vector["result"]
    ));
    vector["result"]["filters"]["params"]["limit"] = json!(11);
    assert!(!result_schema::valid_operation_result(
        "analytics.query",
        1,
        &vector["request"]["params"],
        &vector["result"]
    ));
    Ok(())
}
