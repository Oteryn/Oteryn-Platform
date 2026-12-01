//! Signed queries and verified, actor-scoped results over the existing control store.
use super::*;
use crate::control::{self, canonical::Json, signer};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

#[derive(Debug, Clone)]
pub struct StoredChannel {
    pool: PgPool,
    store: control::Store,
    signer: Option<(Arc<signer::KeyRing>, String)>,
    bindings: Vec<crate::control_http::AgentBinding>,
}
struct QuerySpec<'a> {
    operation: &'a str,
    permission: &'a str,
    target: control::Target,
    params: Value,
    risk: control::RiskClass,
    admission: QueryAdmission,
}

enum QueryAdmission {
    Snapshot,
    Retry(Uuid),
    Explicit,
}

enum RequestLookup {
    Latest,
    LatestForRetry,
    Exact(Uuid),
}

impl StoredChannel {
    pub fn configured(pool: PgPool) -> Result<Self, Box<dyn std::error::Error>> {
        let config = control::Config::from_env();
        let bindings = if config.enabled {
            crate::control_http::configured_bindings()?
        } else {
            vec![]
        };
        let signer = if config.enabled {
            if let Some(path) = std::env::var_os("PORTAL_ADMIN_CONTROL_SIGNER_KEY_FILE") {
                let id = std::env::var("PORTAL_ADMIN_CONTROL_SIGNER_KEY_ID")?;
                let validity = signer::Validity {
                    not_before: std::env::var("PORTAL_ADMIN_CONTROL_SIGNER_NOT_BEFORE")?.parse()?,
                    not_after: std::env::var("PORTAL_ADMIN_CONTROL_SIGNER_NOT_AFTER")?.parse()?,
                };
                let mut ring = signer::KeyRing::new(true);
                ring.add(signer::AdminKey::from_file(
                    std::path::Path::new(&path),
                    id.clone(),
                    validity,
                )?)?;
                Some((Arc::new(ring), id))
            } else {
                None
            }
        } else {
            None
        };
        Ok(Self {
            store: control::Store::new(pool.clone(), config),
            pool,
            signer,
            bindings,
        })
    }
    pub(super) fn agent_binding(
        &self,
        agent: &control::Agent,
    ) -> Option<&crate::control_http::AgentBinding> {
        self.bindings
            .iter()
            .find(|binding| binding.agent_id == agent.agent_id && binding.allows_agent_scope(agent))
    }

    pub(super) fn has_result_authority(&self, agent: &control::Agent) -> bool {
        self.agent_binding(agent)
            .and_then(|binding| {
                binding.current_result_key(OffsetDateTime::now_utc().unix_timestamp())
            })
            .is_some()
    }

    async fn owner(
        &self,
        agent: Option<&str>,
        operation: &str,
        target: Option<&str>,
    ) -> Result<control::Agent, Error> {
        let global = control::catalog::GLOBAL_READS.contains(&operation);
        if global && target.is_some() {
            return Err(Error::Read(GameReadError::InvalidTarget));
        }
        let mut candidates = self
            .store
            .agents()
            .await
            .map_err(|_| Error::Unavailable)?
            .into_iter()
            .filter(|a| {
                a.connected
                    && (global || !a.served_worlds.is_empty())
                    && agent.is_none_or(|id| a.agent_id == id)
                    && a.advertised_operations.iter().any(|op| {
                        op.operation == operation
                            && op.operation_version == 1
                            && op.kind == control::Kind::Query
                    })
                    && target.is_none_or(|id| {
                        a.served_worlds
                            .iter()
                            .chain(&a.served_nodes)
                            .any(|v| v == id)
                    })
            });
        let owner = candidates.next().ok_or(Error::Unavailable)?;
        if candidates.next().is_some() {
            return Err(Error::Unavailable);
        }
        if !self.has_result_authority(&owner) {
            return Err(Error::Unavailable);
        }
        Ok(owner)
    }
    fn target(
        agent: &control::Agent,
        target: Option<&str>,
        character: Option<&str>,
    ) -> Result<control::Target, Error> {
        let (world_id, node_id) = if let Some(id) = target {
            if agent.served_worlds.iter().any(|v| v == id) {
                (Some(id.to_owned()), None)
            } else if agent.served_nodes.iter().any(|v| v == id) {
                (None, Some(id.to_owned()))
            } else {
                return Err(Error::Unavailable);
            }
        } else if agent.served_nodes.len() == 1 {
            (None, agent.served_nodes.first().cloned())
        } else if agent.served_worlds.len() == 1 {
            (agent.served_worlds.first().cloned(), None)
        } else {
            return Err(Error::Unavailable);
        };
        Ok(control::Target {
            world_id,
            node_id,
            character_id: character.map(str::to_owned),
            account_ref: None,
        })
    }
    fn ops_target(
        owner: &control::Agent,
        operation: Operation,
        target: Option<&str>,
    ) -> Result<control::Target, Error> {
        let (world_id, node_id) = match (operation, target) {
            (Operation::Database | Operation::Migrations, None) => {
                return Ok(control::Target::default());
            }
            (Operation::World, Some(id)) if owner.served_worlds.iter().any(|world| world == id) => {
                (Some(id.to_owned()), None)
            }
            (Operation::Worlds, None) => (Some(Self::single_world(owner)?), None),
            (Operation::Node, Some(id)) if owner.served_nodes.iter().any(|node| node == id) => {
                (None, Some(id.to_owned()))
            }
            (Operation::World | Operation::Node, _) => return Err(Error::Unavailable),
            _ => return Self::target(owner, target, None),
        };
        Ok(control::Target {
            world_id,
            node_id,
            character_id: None,
            account_ref: None,
        })
    }
    fn single_world(agent: &control::Agent) -> Result<String, Error> {
        match agent.served_worlds.as_slice() {
            [world] => Ok(world.clone()),
            _ => Err(Error::Unavailable),
        }
    }
    fn ops_params(operation: Operation) -> Value {
        match operation {
            Operation::Worlds | Operation::Nodes | Operation::Migrations => json!({"limit":100}),
            _ => json!({}),
        }
    }
    async fn submit_query(
        &self,
        actor: CheckContext,
        session: &BrowserSession,
        agent: &control::Agent,
        query: QuerySpec<'_>,
    ) -> Result<Uuid, Error> {
        if actor.account.is_nil() || !actor.require_staff_mfa || !actor.mfa_verified {
            return Err(Error::Denied);
        }
        let QuerySpec {
            operation,
            permission,
            target,
            params,
            risk,
            admission,
        } = query;
        if !control::catalog::valid_read_target(operation, &target) {
            return Err(Error::Read(GameReadError::InvalidTarget));
        }
        let (ring, key_id) = self.signer.as_ref().ok_or(Error::Unavailable)?;
        let session_hash = session.identity_hash().await.ok_or(Error::Denied)?;
        let now = OffsetDateTime::now_utc()
            .replace_nanosecond(0)
            .map_err(|_| Error::Unavailable)?;
        let expires = now + time::Duration::seconds(60);
        let request_id = Uuid::now_v7();
        let stamp = now.format(&Rfc3339).map_err(|_| Error::Unavailable)?;
        let mut tx = self.pool.begin().await?;
        crate::rbac::mutation_budget(&mut tx).await?;
        let auth = rbac::Authorizer::new(
            self.pool.clone(),
            web::PortalIdentity::configured(self.pool.clone()),
        )
        .with_game_flags(rbac::GamePermissionFlags {
            enabled: true,
            deploy: false,
        });
        rbac::authorize_mutation(
            &mut tx,
            &[actor.account],
            &auth,
            actor,
            &[
                Permission::Access,
                permission.parse().map_err(|_| Error::Denied)?,
            ],
        )
        .await
        .map_err(|error| match error {
            rbac::Error::Storage(_) => Error::Unavailable,
            _ => Error::Denied,
        })?;
        control::store::ownership_lock(&mut tx, true)
            .await
            .map_err(|_| Error::Unavailable)?;
        if !matches!(admission, QueryAdmission::Explicit)
            && !self
                .store
                .sole_live_query_agent(&mut tx, operation)
                .await
                .map_err(|_| Error::Unavailable)?
                .is_some_and(|current| {
                    current.agent_id == agent.agent_id && current.owner_epoch == agent.owner_epoch
                })
        {
            return Err(Error::Unavailable);
        }
        let owns: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM admin_control_agents a WHERE a.agent_id=$1 AND a.owner_epoch=$2 AND a.last_seen_at>clock_timestamp()-interval '30 seconds' AND a.last_seen_at<=clock_timestamp() AND ($3::text IS NULL OR $3=ANY(a.served_worlds)) AND ($4::text IS NULL OR $4=ANY(a.served_nodes)) AND a.advertised_operations @> $5 AND NOT EXISTS(SELECT 1 FROM admin_control_agents b WHERE b.agent_id<>a.agent_id AND b.owner_epoch>=a.owner_epoch AND ($3=ANY(b.served_worlds) OR $4=ANY(b.served_nodes))))")
            .bind(&agent.agent_id).bind(agent.owner_epoch).bind(&target.world_id).bind(&target.node_id)
            .bind(json!([{"operation":operation,"operation_version":1,"kind":"query"}])).fetch_one(&mut *tx).await?;
        if !owns || !self.has_result_authority(agent) {
            return Err(Error::Unavailable);
        }
        auth.check_in(&mut tx, actor, Permission::Access)
            .await
            .map_err(|_| Error::Denied)?;
        auth.check_in(
            &mut tx,
            actor,
            permission.parse().map_err(|_| Error::Denied)?,
        )
        .await
        .map_err(|_| Error::Denied)?;
        let grant = session
            .get_in(
                &mut tx,
                oteryn_web::session::SessionKey::<String>::new(
                    oteryn_identity::mfa::SESSION_GRANT_KEY,
                ),
            )
            .await?
            .ok_or(Error::Denied)?;
        let evidence: Option<(OffsetDateTime, String)> = sqlx::query_as("SELECT t.created_at,COALESCE(s.ip::text,'') FROM account_mfa_tokens t JOIN web_sessions s ON s.account_id=t.account_id WHERE t.token_hash=$1 AND t.account_id=$2 AND t.purpose='grant' AND t.created_at<=clock_timestamp() AND t.expires_at>clock_timestamp() AND s.id_hash=$3 AND s.idle_expires_at>clock_timestamp() AND s.absolute_expires_at>clock_timestamp() FOR SHARE OF t,s")
            .bind(Sha256::digest(grant.as_bytes()).to_vec()).bind(actor.account).bind(&session_hash).fetch_optional(&mut *tx).await?;
        let (mfa_at, ip) = evidence.ok_or(Error::Denied)?;
        if let QueryAdmission::Retry(retry) = admission {
            // Recheck the request offered by the dossier under the admission locks.
            let latest = Self::select_admitted_request(
                &mut *tx,
                actor.account,
                agent,
                operation,
                &target,
                &params,
                RequestLookup::LatestForRetry,
            )
            .await?;
            let latest = latest
                .filter(|request| request.request_id == retry)
                .ok_or(Error::RetryConflict)?;
            if Self::dossier_retry_status(&mut *tx, agent, &latest)
                .await?
                .is_none()
            {
                return Err(Error::RetryConflict);
            }
        }
        // While this caller was waiting for the admission locks, Game may
        // have finished the existing query. Reuse the verified snapshot on
        // automatic reads; an explicit refresh can still request new data.
        let existing: Option<control::Request> = sqlx::query_as(
            "SELECT r.* FROM admin_control_requests r
             JOIN audit_log admitted ON admitted.request_id=r.request_id AND admitted.actor=r.actor
                 AND admitted.action='console.query.admitted'
             WHERE r.actor=$1 AND r.operation=$2 AND r.target=$3 AND r.params=$4
                 AND r.kind='query' AND r.operation_version=1 AND NOT r.dry_run
                 AND r.issued_at<=clock_timestamp() AND r.expires_at>clock_timestamp()
                 AND (
                     (r.status='queued' AND (NOT $7::bool OR admitted.target=$5))
                     OR ((r.status IN ('delivered','accepted','in_progress')
                          OR (r.status='succeeded' AND $8::bool)) AND r.agent_id=$5
                         AND EXISTS (SELECT 1 FROM audit_log delivery
                             WHERE delivery.request_id=r.request_id
                                 AND delivery.action='admin.control.transition'
                                 AND delivery.after->>'status'='delivered'
                                 AND delivery.after->>'owner_epoch'=$6::bigint::text))
                 )
             ORDER BY (r.status='succeeded'),r.issued_at DESC,r.created_at DESC,r.request_id DESC LIMIT 1",
        )
        .bind(actor.account)
        .bind(operation)
        .bind(sqlx::types::Json(&target))
        .bind(&params)
        .bind(&agent.agent_id)
        .bind(agent.owner_epoch)
        .bind(control::catalog::GLOBAL_READS.contains(&operation))
        .bind(matches!(admission, QueryAdmission::Snapshot))
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(request) = existing
            && (request.status != control::Status::Succeeded
                || self
                    .verified_result_in(&mut tx, agent, &request)
                    .await?
                    .is_some())
        {
            tx.commit().await?;
            return Ok(request.request_id);
        }
        let roles = sqlx::query_scalar("SELECT r.key FROM roles r JOIN account_roles a ON a.role_id=r.id WHERE a.account_id=$1 ORDER BY r.key").bind(actor.account).fetch_all(&mut *tx).await?;
        let mut envelope = signer::RequestEnvelope {
            contract: "oteryn.admin-control.v1".into(),
            request_id,
            admin_operation_id: request_id,
            operation: operation.into(),
            operation_version: 1,
            kind: signer::Kind::Query,
            target: signer::Target {
                world_id: target.world_id.clone(),
                node_id: target.node_id.clone(),
                character_id: target.character_id.clone(),
                account_ref: None,
            },
            params: Json(params.clone()),
            dry_run: false,
            actor: signer::Actor {
                admin_id: actor.account.to_string(),
                roles,
                permission: permission.into(),
                mfa_at: mfa_at.format(&Rfc3339).map_err(|_| Error::Unavailable)?,
                step_up_at: None,
                ip_hash: format!("{:x}", Sha256::digest(ip.as_bytes())),
                session_ref: format!("{:x}", Sha256::digest(&session_hash)),
            },
            reason: None,
            approvals: vec![],
            risk_class: if risk == control::RiskClass::R0 {
                signer::RiskClass::R0
            } else {
                signer::RiskClass::R1
            },
            issued_at: stamp,
            expires_at: expires.format(&Rfc3339).map_err(|_| Error::Unavailable)?,
            nonce: URL_SAFE_NO_PAD.encode(request_id.as_bytes()),
            signer_key_id: key_id.clone(),
            signature: String::new(),
        };
        ring.sign(&mut envelope, key_id, now.unix_timestamp())
            .map_err(|_| Error::Unavailable)?;
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_control_requests WHERE actor=$1 AND kind='query' AND status IN ('queued','delivered','accepted','in_progress') AND expires_at>clock_timestamp()")
            .bind(actor.account).fetch_one(&mut *tx).await?;
        if count >= 4 {
            return Err(Error::Unavailable);
        }
        self.store
            .enqueue_in(
                &mut tx,
                &control::NewRequest {
                    request_id,
                    admin_operation_id: request_id,
                    operation: operation.into(),
                    operation_version: 1,
                    kind: control::Kind::Query,
                    target,
                    params,
                    params_digest: signer::params_digest(&envelope.params)
                        .map_err(|_| Error::Unavailable)?
                        .to_vec(),
                    dry_run: false,
                    risk_class: risk,
                    actor: actor.account,
                    reason: json!({}),
                    approvals: vec![],
                    issued_at: now,
                    expires_at: expires,
                    nonce: request_id.as_bytes().to_vec(),
                    signer_key_id: key_id.clone(),
                    canonical_envelope: signer::adm_x1_signing_bytes(&envelope)
                        .map_err(|_| Error::Unavailable)?,
                    signature: URL_SAFE_NO_PAD
                        .decode(&envelope.signature)
                        .map_err(|_| Error::Unavailable)?,
                },
            )
            .await
            .map_err(|_| Error::Unavailable)?;
        crate::audit::append(
            &mut tx,
            crate::audit::Entry {
                context: crate::audit::AuditContext {
                    actor: Some(actor.account),
                    request_id,
                },
                action: "console.query.admitted",
                target: &agent.agent_id,
                before: json!(null),
                after: json!({"owner_epoch":agent.owner_epoch}),
            },
        )
        .await
        .map_err(|_| Error::Unavailable)?;
        auth.check_in(&mut tx, actor, Permission::Access)
            .await
            .map_err(|_| Error::Denied)?;
        auth.check_in(
            &mut tx,
            actor,
            permission.parse().map_err(|_| Error::Denied)?,
        )
        .await
        .map_err(|_| Error::Denied)?;
        tx.commit().await?;
        Ok(request_id)
    }
    async fn authorized_request(
        &self,
        actor: Uuid,
        agent: &control::Agent,
        operation: &str,
        target: &control::Target,
        params: &Value,
        request_id: Option<Uuid>,
    ) -> Result<Option<control::Request>, Error> {
        let owns: bool = sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM admin_control_agents WHERE agent_id<>$1 AND owner_epoch>=$2 AND ($3::text=ANY(served_worlds) OR $4::text=ANY(served_nodes)))")
            .bind(&agent.agent_id).bind(agent.owner_epoch).bind(&target.world_id).bind(&target.node_id).fetch_one(&self.pool).await?;
        if !owns {
            return Err(Error::Unavailable);
        }
        Self::select_admitted_request(
            &self.pool,
            actor,
            agent,
            operation,
            target,
            params,
            request_id.map_or(RequestLookup::Latest, RequestLookup::Exact),
        )
        .await
    }

    async fn select_admitted_request<'e>(
        executor: impl sqlx::PgExecutor<'e>,
        actor: Uuid,
        agent: &control::Agent,
        operation: &str,
        target: &control::Target,
        params: &Value,
        lookup: RequestLookup,
    ) -> Result<Option<control::Request>, Error> {
        let (request_id, row_lock) = match lookup {
            RequestLookup::Latest => (None, ""),
            RequestLookup::LatestForRetry => (None, " FOR UPDATE OF r"),
            RequestLookup::Exact(id) => (Some(id), ""),
        };
        // Admission follows the intent across owners. A receipt also proves its own delivery below.
        // Signed issuance timestamps have whole-second precision.
        // The only SQL interpolation is the static row-lock clause for retry admission.
        let request = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT r.* FROM admin_control_requests r
             JOIN audit_log a ON a.request_id=r.request_id AND a.actor=r.actor
                 AND a.action='console.query.admitted'
             JOIN admin_control_agents g ON g.agent_id=$6 AND g.owner_epoch=$7
                 AND g.last_seen_at>clock_timestamp()-interval '30 seconds'
                 AND g.last_seen_at<=clock_timestamp()
                 AND (r.target->>'world_id' IS NULL OR r.target->>'world_id'=ANY(g.served_worlds))
                 AND (r.target->>'node_id' IS NULL OR r.target->>'node_id'=ANY(g.served_nodes))
             WHERE r.actor=$1 AND r.operation=$2 AND r.target=$3 AND r.params=$4
                 AND r.kind='query' AND r.operation_version=1 AND NOT r.dry_run
                 AND ($5::uuid IS NULL OR r.request_id=$5) AND r.issued_at<=clock_timestamp()
                 AND NOT EXISTS (SELECT 1 FROM admin_control_agents other
                     WHERE other.agent_id<>g.agent_id AND other.owner_epoch>=g.owner_epoch
                         AND (r.target->>'world_id'=ANY(other.served_worlds)
                             OR r.target->>'node_id'=ANY(other.served_nodes)))
                 AND ($5::uuid IS NOT NULL OR r.status NOT IN ('succeeded','failed','rejected') OR
                     (r.agent_id=g.agent_id AND COALESCE(
                     (SELECT t.after->>'owner_epoch' FROM audit_log t
                      WHERE t.request_id=r.request_id AND t.action='admin.control.transition'
                          AND t.after->>'status'=r.status LIMIT 1),
                     CASE WHEN a.target=g.agent_id THEN a.after->>'owner_epoch'
                          ELSE g.owner_epoch::text END) = g.owner_epoch::text))
             ORDER BY r.issued_at DESC, r.created_at DESC, r.request_id DESC LIMIT 1{row_lock}",
        )))
        .bind(actor)
        .bind(operation)
        .bind(sqlx::types::Json(target))
        .bind(params)
        .bind(request_id)
        .bind(&agent.agent_id)
        .bind(agent.owner_epoch)
        .fetch_optional(executor)
        .await?;
        Ok(request)
    }
    async fn verified_result(
        &self,
        agent: &control::Agent,
        request: Option<&control::Request>,
    ) -> Result<Option<signer::ResultEnvelope>, Error> {
        let Some(request) = request else {
            return Ok(None);
        };
        let mut connection = self.pool.acquire().await?;
        self.verified_result_in(&mut connection, agent, request)
            .await
    }

    async fn verified_result_in(
        &self,
        connection: &mut sqlx::PgConnection,
        agent: &control::Agent,
        request: &control::Request,
    ) -> Result<Option<signer::ResultEnvelope>, Error> {
        let now = OffsetDateTime::now_utc();
        if request.expires_at <= now || request.agent_id.as_deref() != Some(&agent.agent_id) {
            return Ok(None);
        }
        let rows = self
            .store
            .results_in(&mut *connection, request.request_id, 1)
            .await
            .map_err(|_| Error::Unavailable)?;
        let Some(row) = rows
            .first()
            .filter(|row| row.status == request.status && row.agent_id == agent.agent_id)
        else {
            return Ok(None);
        };
        let Ok(result) = serde_json::from_value::<signer::ResultEnvelope>(row.payload.clone())
        else {
            return Ok(None);
        };
        let Some((key, validity)) = self
            .agent_binding(agent)
            .filter(|binding| binding.allows_target(&request.target.0))
            .and_then(|binding| binding.current_result_key(now.unix_timestamp()))
        else {
            return Ok(None);
        };
        if result.agent_id != agent.agent_id
            || control::Status::from(result.status) != request.status
            || signer::verify_result(&result, &key, validity, now.unix_timestamp()).is_err()
            || !control::result_schema::valid_receipt(request, &result, &row.payload, now)
            || !bounded_json(&result.result.0, 0)
        {
            return Ok(None);
        }
        let current_delivery: bool = sqlx::query_scalar(
            "SELECT count(*) = 1 AND bool_and(t.after->>'owner_epoch'=$3::bigint::text)
             FROM audit_log t
             JOIN admin_control_agents a ON a.agent_id=$2 AND a.owner_epoch=$3
             WHERE t.request_id=$1 AND t.action='admin.control.transition'
                 AND t.after->>'status'='delivered' AND t.after ? 'owner_epoch'
                 AND a.last_seen_at>clock_timestamp()-interval '30 seconds'
                 AND a.last_seen_at<=clock_timestamp()
                 AND ($4::text IS NULL OR $4=ANY(a.served_worlds))
                 AND ($5::text IS NULL OR $5=ANY(a.served_nodes))
                 AND NOT EXISTS (SELECT 1 FROM admin_control_agents b
                     WHERE b.agent_id<>a.agent_id AND b.owner_epoch>=a.owner_epoch
                         AND ($4=ANY(b.served_worlds) OR $5=ANY(b.served_nodes)))",
        )
        .bind(request.request_id)
        .bind(&agent.agent_id)
        .bind(agent.owner_epoch)
        .bind(&request.target.world_id)
        .bind(&request.target.node_id)
        .fetch_one(connection)
        .await?;
        if !current_delivery {
            return Ok(None);
        }
        if matches!(
            result.status,
            signer::Status::Failed | signer::Status::Rejected
        ) {
            return match result.error.as_ref().map(|error| error.code.as_str()) {
                Some("ADM_INVALID_PARAMS") => Err(Error::Read(GameReadError::InvalidTarget)),
                Some("ADM_PRECONDITION_FAILED")
                    if matches!(
                        request.operation.as_str(),
                        "player.character.get" | "player.inventory.get"
                    ) =>
                {
                    Err(Error::Read(GameReadError::CharacterOnline))
                }
                _ => Ok(Some(result)),
            };
        }
        Ok(Some(result))
    }
    // The caller selected the owner for this target. Admission holds the
    // ownership fence and the request row lock while checking the delivery.
    async fn dossier_retry_status<'e>(
        executor: impl sqlx::PgExecutor<'e>,
        agent: &control::Agent,
        request: &control::Request,
    ) -> Result<Option<QueryStatus>, Error> {
        use control::Status;
        Ok(match request.status {
            Status::Rejected => Some(QueryStatus::Rejected),
            Status::Failed => Some(QueryStatus::Failed),
            Status::Cancelled => Some(QueryStatus::Cancelled),
            Status::Expired => Some(QueryStatus::Expired),
            Status::Queued | Status::Delivered
                if request.expires_at <= OffsetDateTime::now_utc() =>
            {
                Some(QueryStatus::Expired)
            }
            Status::Accepted | Status::InProgress => {
                let current = request.agent_id.as_deref() == Some(&agent.agent_id)
                    && sqlx::query_scalar(
                        "SELECT count(*) = 1 AND count(*) FILTER (WHERE after->>'owner_epoch'=$2::bigint::text) = 1
                         FROM audit_log WHERE request_id=$1 AND action='admin.control.transition'
                             AND after->>'status'='delivered' AND after ? 'owner_epoch'",
                    )
                    .bind(request.request_id)
                    .bind(agent.owner_epoch)
                    .fetch_one(executor)
                    .await?;
                (!current).then_some(QueryStatus::Superseded)
            }
            _ => None,
        })
    }

    pub(super) async fn snapshot(
        &self,
        actor: CheckContext,
        admission: SnapshotAdmission<'_>,
        operation: &str,
        permission: &str,
        character: Option<&str>,
        params: Value,
    ) -> Result<Option<(Uuid, String, Value)>, Error> {
        let agent = self.owner(None, operation, None).await?;
        let target = if control::catalog::GLOBAL_READS.contains(&operation) {
            control::Target::default()
        } else {
            let world = match admission.world {
                Some(world) if agent.served_worlds.iter().any(|id| id == world) => world.to_owned(),
                Some(_) => return Err(Error::Read(GameReadError::InvalidTarget)),
                None => Self::single_world(&agent)?,
            };
            control::Target {
                world_id: Some(world),
                character_id: character.map(str::to_owned),
                ..Default::default()
            }
        };
        let request = self
            .authorized_request(actor.account, &agent, operation, &target, &params, None)
            .await?;
        if let Some(retry) = admission.retry {
            let previous = request
                .as_ref()
                .filter(|request| request.request_id == retry)
                .ok_or(Error::RetryConflict)?;
            if Self::dossier_retry_status(&self.pool, &agent, previous)
                .await?
                .is_none()
            {
                return Err(Error::RetryConflict);
            }
        } else {
            let result = self.verified_result(&agent, request.as_ref()).await?;
            if let Some(request) = &request {
                if let Some(result) = result
                    && result.status == signer::Status::Succeeded
                {
                    return Ok(Some((
                        request.request_id,
                        result.completed_at.unwrap_or_default(),
                        result.result.0,
                    )));
                }
                if character.is_some() {
                    if let Some(status) =
                        Self::dossier_retry_status(&self.pool, &agent, request).await?
                    {
                        let world = target.world_id.clone().ok_or(Error::Unavailable)?;
                        return Err(Error::Retryable(request.request_id, status, world));
                    }
                    if matches!(
                        request.status,
                        control::Status::Accepted | control::Status::InProgress
                    ) {
                        return Ok(None);
                    }
                }
            }
        }
        if let Some(session) = admission.session {
            self.submit_query(
                actor,
                session,
                &agent,
                QuerySpec {
                    operation,
                    permission,
                    target,
                    params,
                    risk: control::RiskClass::R1,
                    admission: admission
                        .retry
                        .map_or(QueryAdmission::Snapshot, QueryAdmission::Retry),
                },
            )
            .await?;
        }
        Ok(None)
    }
}
fn bounded_json(value: &Value, depth: usize) -> bool {
    if depth > 12 {
        return false;
    }
    match value {
        Value::String(s) => s.len() <= 512 && !s.chars().any(char::is_control),
        Value::Array(a) => a.len() <= 100 && a.iter().all(|v| bounded_json(v, depth + 1)),
        Value::Object(o) => {
            o.len() <= 64
                && o.iter()
                    .all(|(k, v)| k.len() <= 80 && bounded_json(v, depth + 1))
        }
        _ => true,
    }
}
impl Channel for StoredChannel {
    async fn read(
        &self,
        actor: Uuid,
        agent: &str,
        operation: Operation,
        target: Option<&str>,
        request: Option<Uuid>,
    ) -> Result<AgentView, Error> {
        let owner = self.owner(Some(agent), operation.name(), target).await?;
        let scope = Self::ops_target(&owner, operation, target)?;
        let selected = self
            .authorized_request(
                actor,
                &owner,
                operation.name(),
                &scope,
                &Self::ops_params(operation),
                request,
            )
            .await?;
        let (verified, read_error) = match self.verified_result(&owner, selected.as_ref()).await {
            Ok(result) => (result, None),
            Err(Error::Read(error)) => (None, Some(error)),
            Err(error) => return Err(error),
        };
        let status = selected.as_ref().map_or(QueryStatus::Pending, |request| {
            use control::Status;
            match request.status {
                Status::Queued | Status::Delivered | Status::Expired
                    if request.expires_at <= OffsetDateTime::now_utc() =>
                {
                    QueryStatus::Expired
                }
                Status::Queued | Status::Delivered => QueryStatus::Pending,
                Status::Accepted if request.expires_at <= OffsetDateTime::now_utc() => {
                    QueryStatus::Pending
                }
                Status::InProgress if request.expires_at <= OffsetDateTime::now_utc() => {
                    QueryStatus::InProgress
                }
                _ if verified.is_none() => QueryStatus::Unavailable,
                Status::Accepted => QueryStatus::Pending,
                Status::InProgress => QueryStatus::InProgress,
                Status::Succeeded => QueryStatus::Succeeded,
                Status::Failed => QueryStatus::Failed,
                Status::Rejected => QueryStatus::Rejected,
                Status::Expired => QueryStatus::Expired,
                Status::Cancelled => QueryStatus::Cancelled,
            }
        });
        let mut view = AgentView {
            owner_epoch: owner.owner_epoch as u64,
            last_contact: SystemTime::UNIX_EPOCH
                + Duration::from_secs(owner.last_seen_at.unix_timestamp().max(0) as u64),
            current_owner: true,
            operations: vec![(operation, 1)],
            result: None,
            status: read_error.map_or(status, QueryStatus::ReadError),
        };
        if let Some((request, result)) = selected.zip(verified)
            && result.status == signer::Status::Succeeded
        {
            let records = super::projection::records(operation, &result.result.0)
                .map_err(|_| Error::Unavailable)?;
            view.status = QueryStatus::Succeeded;
            view.result = Some(CachedResult {
                owner_epoch: view.owner_epoch,
                request_id: request.request_id,
                actor,
                agent: agent.into(),
                operation,
                target: target.map(str::to_owned),
                observed_at: SystemTime::UNIX_EPOCH
                    + Duration::from_secs(request.issued_at.unix_timestamp().max(0) as u64),
                revision: result.effective_revision.unwrap_or_default(),
                records,
            });
        }
        Ok(view)
    }
    async fn enqueue(
        &self,
        context: CheckContext,
        session: &BrowserSession,
        agent: &str,
        operation: Operation,
        target: Option<&str>,
    ) -> Result<Uuid, Error> {
        let owner = self.owner(Some(agent), operation.name(), target).await?;
        let scope = Self::ops_target(&owner, operation, target)?;
        self.submit_query(
            context,
            session,
            &owner,
            QuerySpec {
                operation: operation.name(),
                permission: operation.permission(),
                target: scope,
                params: Self::ops_params(operation),
                risk: control::RiskClass::R0,
                admission: QueryAdmission::Explicit,
            },
        )
        .await
    }
}

#[cfg(test)]
#[path = "stored_tests.rs"]
mod tests;

pub(super) struct SnapshotAdmission<'a> {
    pub session: Option<&'a BrowserSession>,
    pub retry: Option<Uuid>,
    pub world: Option<&'a str>,
}
