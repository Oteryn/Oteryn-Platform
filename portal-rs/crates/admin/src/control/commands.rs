//! Durable staff intent, confirmation, approval and dispatch for ADM-01 commands.
use super::{canonical, catalog, controls, result_schema, signer, store::*};
use crate::{audit, rbac, web};
use rbac::{CheckContext, Permission};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction, types::Json};
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

type Tx<'a> = Transaction<'a, Postgres>;

#[derive(Debug, thiserror::Error)]
pub(crate) enum CommandError {
    #[error("sudo confirmation required")]
    Sudo,
    #[error("command expired")]
    Expired,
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
        let offered = |agent: &super::Agent| {
            agent.connected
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
        let op = self.operation(operation)?;
        let params = parse_params(op, raw)?;
        validate_target(op, &target, &params)?;
        let id = Uuid::now_v7();
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        rbac::authorize_mutation(&mut tx, &[], &self.authorizer(), context, &permissions(op)?)
            .await?;
        self.check_live_agent(&mut tx, op, &target).await?;
        sqlx::query(
            "INSERT INTO admin_control_command_intents (id,requester,operation,target,params)
            VALUES ($1,$2,$3,$4,$5)",
        )
        .bind(id)
        .bind(context.account)
        .bind(operation)
        .bind(Json(&target))
        .bind(&params)
        .execute(&mut *tx)
        .await?;
        command_audit(
            &mut tx,
            id,
            context.account,
            "console.command.previewed",
            json!({
                "operation": operation, "target": target, "risk": op.minimum,
                "params_digest": digest(&params)?,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(id)
    }

    pub async fn intent(&self, id: Uuid) -> Result<Intent, Error> {
        self.enabled()?;
        sqlx::query_as("SELECT * FROM admin_control_command_intents WHERE id=$1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(Error::NotFound)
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
        let op = self.operation(&saved.operation)?;
        let permissions = permissions(op)?;
        let auth = self.authorizer();
        let mut tx = self.pool.begin().await?;
        rbac::mutation_budget(&mut tx).await?;
        rbac::authorize_mutation(&mut tx, &[saved.requester], &auth, context, &permissions).await?;
        let mut intent: Intent =
            sqlx::query_as("SELECT * FROM admin_control_command_intents WHERE id=$1 FOR UPDATE")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        if intent.replayed(context.account, op.minimum, &action)? {
            tx.commit().await?;
            return Ok(id);
        }
        if let Action::Confirm(reason) = &action {
            validate_reason(reason, &intent.params)?;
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
            Action::Approve => {
                for scope in permissions {
                    auth.check_subject_in(&mut tx, intent.requester, scope)
                        .await?;
                }
                let original = &intent.requester_evidence.as_ref().ok_or(Error::Conflict)?.0;
                if !fresh_step(original.step_up_at.as_deref(), now) {
                    return Err(CommandError::Expired);
                }
                let preview = digest(&(op.name, &intent.target.0, &intent.params, &intent.reason))?;
                let approval = Approval {
                    approval_id: Uuid::now_v7(),
                    approver: context.account,
                    approved_at: now,
                    preview_digest: preview,
                    decision: Decision::Approved,
                };
                command_audit(
                    &mut tx,
                    id,
                    context.account,
                    "console.command.approved",
                    json!({
                        "approval": approval, "actor": actor,
                    }),
                )
                .await?;
                Some(approval)
            }
        };
        if op.minimum < signer::RiskClass::R3 || approval.is_some() {
            self.dispatch(&mut tx, intent, op, approval).await?;
        }
        tx.commit().await?;
        Ok(id)
    }

    async fn dispatch(
        &self,
        tx: &mut Tx<'_>,
        intent: Intent,
        op: &catalog::GameOperation,
        approval: Option<Approval>,
    ) -> Result<(), CommandError> {
        let (keys, key_id) = self.signer.as_ref().ok_or(Error::Unavailable)?;
        let actor = intent.requester_evidence.ok_or(Error::Conflict)?.0;
        let reason = intent.reason.ok_or(Error::Conflict)?.0;
        let id = intent.id;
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
        let Target {
            world_id,
            node_id,
            character_id,
            account_ref,
        } = intent.target.0;
        let operation_id = intent
            .params
            .get("operation_id")
            .and_then(Value::as_str)
            .map(str::parse::<Uuid>)
            .transpose()
            .map_err(|_| Error::InvalidInput)?
            .unwrap_or(id);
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
            params: canonical::Json(intent.params),
            dry_run: false,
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

pub(crate) enum Action {
    Confirm(signer::Reason),
    Approve,
}

impl Intent {
    fn replayed(
        &self,
        account: Uuid,
        risk: signer::RiskClass,
        action: &Action,
    ) -> Result<bool, Error> {
        match action {
            Action::Confirm(_) if self.requester != account => Err(Error::NotFound),
            Action::Confirm(reason) => match &self.reason {
                Some(saved) if &saved.0 != reason => Err(Error::Conflict),
                saved => Ok(saved.is_some()),
            },
            Action::Approve if self.requester == account => Err(Error::SelfApproval),
            Action::Approve if risk != signer::RiskClass::R3 || self.reason.is_none() => {
                Err(Error::NotFound)
            }
            Action::Approve => match self.approved_by {
                Some(approved) if approved != account => Err(Error::Conflict),
                approved => Ok(approved.is_some()),
            },
        }
    }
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

fn parse_params(op: &catalog::GameOperation, raw: &str) -> Result<Value, Error> {
    if raw.len() > 65_536 || !canonical::valid_object(raw.as_bytes(), 32) {
        return Err(Error::InvalidInput);
    }
    let canonical::Json(params) = serde_json::from_str(raw).map_err(|_| Error::InvalidInput)?;
    if !result_schema::valid_phase2_params(op.name, &params)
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

fn validate_target(
    op: &catalog::GameOperation,
    target: &Target,
    params: &Value,
) -> Result<(), Error> {
    let world = target.world_id.is_some();
    let node = target.node_id.is_some();
    let character = target.character_id.is_some();
    let account = target.account_ref.is_some();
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
                && account
                && params.get("account_id").and_then(Value::as_str) == target.account_ref.as_deref()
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

fn validate_reason(reason: &signer::Reason, params: &Value) -> Result<(), Error> {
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
        || params.get("reason_code").is_some_and(|v| {
            v.as_str() != Some(&reason.code)
                && v.as_u64()
                    .is_none_or(|code| code.to_string() != reason.code)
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
    let (mfa_at, ip, step_up_at) = evidence.ok_or(CommandError::Sudo)?;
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

/// Called after signature, assignment and epoch verification. Only an invalid
/// success payload for this exact command enters the local refusal state.
pub(super) async fn refuse_invalid_result(
    tx: &mut Tx<'_>,
    request: &Request,
    result: &signer::ResultEnvelope,
    now: OffsetDateTime,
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
    if request.status.permits(Status::Failed)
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
        sqlx::query(
            "UPDATE admin_control_requests SET status='failed',updated_at=clock_timestamp()
            WHERE request_id=$1",
        )
        .bind(request.request_id)
        .execute(&mut **tx)
        .await?;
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
                after: json!({"status": Status::Failed, "agent": result.agent_id}),
            },
        )
        .await?;
    }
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
