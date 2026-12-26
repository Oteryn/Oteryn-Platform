//! Signed queries and verified, actor-scoped results over the existing control store.
use super::*;
use crate::control::{self, canonical::Json, signer};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

#[path = "monitoring_store.rs"]
mod monitoring_store;

const PHASE2_RESULT_RETENTION: time::Duration = time::Duration::minutes(15);

#[derive(Debug, Clone)]
pub struct StoredChannel {
    pool: PgPool,
    pub(super) store: control::Store,
    pub(super) signer: Option<(Arc<signer::KeyRing>, String)>,
    bindings: Vec<crate::control_http::AgentBinding>,
}
pub(super) enum SnapshotScope<'a> {
    Global,
    Ledger(Option<Uuid>),
    Player(&'a super::players::Input),
}

struct QuerySpec<'a> {
    operation: &'a str,
    permission: &'a str,
    grants: &'a [Permission],
    target: control::Target,
    params: Value,
    risk: control::RiskClass,
    admission: QueryAdmission,
}

fn query_permissions(permission: &str, grants: &[Permission]) -> Result<Vec<Permission>, Error> {
    let mut required = vec![
        Permission::Access,
        permission.parse().map_err(|_| Error::Denied)?,
    ];
    for &grant in grants {
        if !required.contains(&grant) {
            required.push(grant);
        }
    }
    Ok(required)
}

fn read_scope(agent: &control::Agent, operation: &str, target: Option<&str>, global: bool) -> bool {
    let contains = |ids: &[String], id: &str| ids.iter().any(|value| value == id);
    match operation {
        "node.get" => target.is_some_and(|id| contains(&agent.served_nodes, id)),
        "node.list" if target.is_none() => {
            !agent.served_worlds.is_empty() || !agent.served_nodes.is_empty()
        }
        _ => {
            (global || !agent.served_worlds.is_empty())
                && target.is_none_or(|id| {
                    contains(&agent.served_worlds, id) || contains(&agent.served_nodes, id)
                })
        }
    }
}

enum QueryAdmission {
    Snapshot,
    Retry(Uuid),
    Explicit,
}
/// The identity of a dossier query: who asked for which operation and input.
struct Intent<'a> {
    actor: Uuid,
    operation: &'a str,
    target: &'a control::Target,
    params: Option<&'a Value>,
}

enum RequestLookup {
    Latest,
    LatestForRetry,
    Exact(Uuid),
}

impl StoredChannel {
    pub(super) fn commands(&self, enabled: bool) -> control::commands::Commands {
        control::commands::Commands::new(
            self.pool.clone(),
            self.store.clone(),
            self.signer.clone(),
            enabled,
        )
        .with_agent_bindings(self.bindings.clone())
        .with_console_admission()
    }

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
        let mut store = control::Store::new(pool.clone(), config);
        if config.enabled {
            store = store
                .with_phase2_allowlist(control::Phase2Allowlist::from_env()?)
                .with_catalog_reads(control::catalog::catalog_reads_enabled());
        }
        Ok(Self {
            store,
            pool,
            signer,
            bindings,
        })
    }
    pub(super) fn phase2_enabled(&self, operation: &str) -> bool {
        self.store.phase2_query(operation, 1).is_some()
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
        let global = control::catalog::global_read(operation);
        if global && target.is_some() {
            return Err(Error::Read(GameReadError::InvalidTarget));
        }
        let mut readers = self.readers(agent, operation).await?;
        readers.retain(|owner| read_scope(owner, operation, target, global));
        self.sole_reader(readers)
    }

    /// The agent that reads one node, named alone or together with its World.
    pub(super) async fn node_owner(
        &self,
        agent: Option<&str>,
        target: &control::Target,
    ) -> Result<control::Agent, Error> {
        if target.node_id.is_none() {
            return Err(Error::Unavailable);
        }
        let mut readers = self.readers(agent, Operation::Node.name()).await?;
        readers.retain(|owner| owner.serves(target));
        self.sole_reader(readers)
    }

    /// Connected agents that offer the read, before their scope is checked.
    async fn readers(
        &self,
        agent: Option<&str>,
        operation: &str,
    ) -> Result<Vec<control::Agent>, Error> {
        let catalog_read = control::catalog::AGENT_CATALOG_READS.contains(&operation);
        if catalog_read && !self.store.catalog_reads() {
            return Err(Error::Unavailable);
        }
        let mut agents = self.store.agents().await.map_err(|_| Error::Unavailable)?;
        agents.retain(|a| {
            a.connected
                && agent.is_none_or(|id| a.agent_id == id)
                && a.advertised_operations.iter().any(|op| {
                    op.operation == operation
                        && op.operation_version == 1
                        && op.kind == control::Kind::Query
                })
        });
        Ok(agents)
    }

    /// Two agents that could both answer are as ambiguous as none.
    fn sole_reader(&self, readers: Vec<control::Agent>) -> Result<control::Agent, Error> {
        let [owner]: [control::Agent; 1] = readers.try_into().map_err(|_| Error::Unavailable)?;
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
            (
                Operation::Database
                | Operation::Migrations
                | Operation::Agents
                | Operation::AnalyticsCatalog,
                None,
            ) => {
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
            Operation::Worlds | Operation::Nodes | Operation::Migrations | Operation::Agents => {
                json!({"limit":100})
            }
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
        self.admit_query(actor, session, agent, query)
            .await
            .map(|(id, _)| id)
    }

    async fn admit_query(
        &self,
        actor: CheckContext,
        session: &BrowserSession,
        agent: &control::Agent,
        query: QuerySpec<'_>,
    ) -> Result<(Uuid, Option<signer::ResultEnvelope>), Error> {
        if actor.account.is_nil() || !actor.require_staff_mfa || !actor.mfa_verified {
            return Err(Error::Denied);
        }
        let QuerySpec {
            operation,
            permission,
            grants,
            mut target,
            params,
            risk,
            admission,
        } = query;
        let version = control::result_schema::request_version(operation, &params);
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
        let negotiated_search = operation == "player.search" && control::dispatch::enabled();
        if negotiated_search {
            control::store::ownership_lock(&mut tx, true)
                .await
                .map_err(|_| Error::Unavailable)?;
            control::dispatch::ingress_lock(&mut tx, true).await?;
            if let Some(worlds) = control::dispatch::player_search_worlds(
                &mut *tx,
                Some((&agent.agent_id, agent.owner_epoch)),
            )
            .await?
                && !target
                    .world_id
                    .as_ref()
                    .is_some_and(|world| worlds.contains(world))
            {
                return Err(Error::Read(GameReadError::InvalidTarget));
            }
        }
        let auth = rbac::Authorizer::new(
            self.pool.clone(),
            web::PortalIdentity::configured(self.pool.clone()),
        )
        .with_game_flags(rbac::GamePermissionFlags {
            enabled: true,
            deploy: false,
        });
        let required = query_permissions(permission, grants)?;
        rbac::authorize_mutation(&mut tx, &[actor.account], &auth, actor, &required)
            .await
            .map_err(|error| match error {
                rbac::Error::Storage(_) => Error::Unavailable,
                _ => Error::Denied,
            })?;
        if !negotiated_search {
            control::store::ownership_lock(&mut tx, true)
                .await
                .map_err(|_| Error::Unavailable)?;
        }
        control::dispatch::bind_node_world(
            &mut tx,
            target.node_id.as_deref(),
            &mut target.world_id,
        )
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
        let phase2 = self.store.phase2_query(operation, version).is_some();
        let unscoped_alerts =
            operation == "ops.alerts.list" && target.world_id.is_none() && target.node_id.is_none();
        if unscoped_alerts {
            let agents = self
                .store
                .current_channel_agents(&mut *tx)
                .await
                .map_err(|_| Error::Unavailable)?;
            let mut eligible = agents
                .iter()
                .filter(|agent| self.phase2_agent_ready(agent, operation, version));
            if eligible.next().is_none_or(|current| {
                current.agent_id != agent.agent_id || current.owner_epoch != agent.owner_epoch
            }) || eligible.next().is_some()
            {
                return Err(Error::Unavailable);
            }
        }
        let agent_bound_search = operation == "player.search" && target.world_id.is_none();
        let owns: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM admin_control_agents a
                 WHERE a.agent_id=$1 AND a.owner_epoch=$2
                   AND a.last_seen_at>clock_timestamp()-interval '30 seconds'
                   AND a.last_seen_at<=clock_timestamp()
                   AND ($3::text IS NULL OR $3=ANY(a.served_worlds))
                   AND ($4::text IS NULL OR $4=ANY(a.served_nodes)
                        OR (cardinality(a.served_nodes)=0 AND $3::text IS NOT NULL))
                   AND a.advertised_operations @> $5
                   AND NOT EXISTS (
                       SELECT 1 FROM admin_control_agents b
                       WHERE b.agent_id<>a.agent_id AND b.owner_epoch>=a.owner_epoch
                         AND ($3=ANY(b.served_worlds) OR $4=ANY(b.served_nodes)
                              OR ($6 AND a.served_worlds && b.served_worlds)
                              OR ($7 AND (a.served_worlds && b.served_worlds OR a.served_nodes && b.served_nodes)))
                   )
             )",
        )
        .bind(&agent.agent_id)
        .bind(agent.owner_epoch)
        .bind(&target.world_id)
        .bind(&target.node_id)
        .bind(json!([{"operation":operation,"operation_version":version,"kind":"query"}]))
        .bind(agent_bound_search)
        .bind(phase2 || control::catalog::AGENT_CATALOG_READS.contains(&operation))
        .fetch_one(&mut *tx)
        .await?;
        if !owns || !self.has_result_authority(agent) {
            return Err(Error::Unavailable);
        }
        for &permission in &required {
            auth.check_in(&mut tx, actor, permission)
                .await
                .map_err(|_| Error::Denied)?;
        }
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
            // Recheck the request the dossier offered, under the admission locks.
            let intent = Intent {
                actor: actor.account,
                operation,
                target: &target,
                params: Some(&params),
            };
            let latest = self
                .admitted_request_in(&mut tx, agent, intent, RequestLookup::LatestForRetry)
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
                 AND r.kind='query' AND r.operation_version=$10 AND NOT r.dry_run
                 AND r.issued_at<=clock_timestamp() AND r.expires_at>clock_timestamp()
                 AND (
                     (r.status='queued' AND (NOT $7::bool OR admitted.target=$5)
                         AND (NOT $8::bool OR admitted.after->>'owner_epoch'=$6::bigint::text))
                     OR ((r.status IN ('delivered','accepted','in_progress') OR (r.status='succeeded' AND $9::bool)) AND r.agent_id=$5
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
        .bind(control::catalog::global_read(operation) || agent_bound_search || unscoped_alerts)
        .bind(agent_bound_search || unscoped_alerts || control::catalog::AGENT_CATALOG_READS.contains(&operation))
        .bind(matches!(admission, QueryAdmission::Snapshot))
        .bind(version)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(request) = existing {
            if request.status != control::Status::Succeeded {
                tx.commit().await?;
                return Ok((request.request_id, None));
            }
            if let Some(result) = self.verified_result_in(&mut tx, agent, &request).await? {
                tx.commit().await?;
                return Ok((request.request_id, Some(result)));
            }
        }
        let roles = sqlx::query_scalar("SELECT r.key FROM roles r JOIN account_roles a ON a.role_id=r.id WHERE a.account_id=$1 ORDER BY r.key").bind(actor.account).fetch_all(&mut *tx).await?;
        let mut envelope = signer::RequestEnvelope {
            contract: "oteryn.admin-control.v1".into(),
            request_id,
            admin_operation_id: request_id,
            operation: operation.into(),
            operation_version: version.unsigned_abs(),
            kind: signer::Kind::Query,
            target: signer::Target {
                world_id: target.world_id.clone(),
                node_id: target.node_id.clone(),
                character_id: target.character_id.clone(),
                account_ref: target.account_ref.clone(),
            },
            params: Json(params.clone()),
            dry_run: false,
            actor: signer::Actor {
                admin_id: actor.account.to_string(),
                roles,
                permission: permission.into(),
                mfa_at: mfa_at.format(&Rfc3339).map_err(|_| Error::Unavailable)?,
                step_up_at: None,
                ip_hash: hex::encode(Sha256::digest(ip.as_bytes())),
                session_ref: hex::encode(Sha256::digest(&session_hash)),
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
        let phase2 = self.store.phase2_query(operation, version).is_some();
        if !phase2 {
            ring.sign(&mut envelope, key_id, now.unix_timestamp())
                .map_err(|_| Error::Unavailable)?;
        }
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_control_requests WHERE actor=$1 AND kind='query' AND status IN ('queued','delivered','accepted','in_progress') AND expires_at>clock_timestamp()")
            .bind(actor.account).fetch_one(&mut *tx).await?;
        if count >= 4 {
            return Err(Error::Unavailable);
        }
        if phase2 {
            self.store
                .enqueue_phase2_in(&mut tx, envelope, vec![], ring, key_id)
                .await
                .map_err(|_| Error::Unavailable)?;
        } else {
            self.store
                .enqueue_in(
                    &mut tx,
                    &control::NewRequest {
                        request_id,
                        admin_operation_id: request_id,
                        operation: operation.into(),
                        operation_version: version,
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
        }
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
        for &permission in &required {
            auth.check_in(&mut tx, actor, permission)
                .await
                .map_err(|_| Error::Denied)?;
        }
        tx.commit().await?;
        Ok((request_id, None))
    }
    async fn authorized_request(
        &self,
        actor: Uuid,
        agent: &control::Agent,
        operation: &str,
        target: &control::Target,
        params: Option<&Value>,
        request_id: Option<Uuid>,
    ) -> Result<Option<control::Request>, Error> {
        let mut connection = self.pool.acquire().await?;
        let intent = Intent {
            actor,
            operation,
            target,
            params,
        };
        let lookup = request_id.map_or(RequestLookup::Latest, RequestLookup::Exact);
        self.admitted_request_in(&mut connection, agent, intent, lookup)
            .await
    }

    /// The latest admitted request the dossier offers for this intent. A retry
    /// admission locks the same row it was offered.
    async fn admitted_request_in(
        &self,
        connection: &mut sqlx::PgConnection,
        agent: &control::Agent,
        intent: Intent<'_>,
        lookup: RequestLookup,
    ) -> Result<Option<control::Request>, Error> {
        let Intent {
            actor,
            operation,
            target,
            params,
        } = intent;
        let (request_id, for_retry) = match lookup {
            RequestLookup::Latest => (None, false),
            RequestLookup::LatestForRetry => (None, true),
            RequestLookup::Exact(id) => (Some(id), false),
        };
        let mut lookup = target.clone();
        if lookup.node_id.is_some() && control::dispatch::enabled() {
            match control::dispatch::bind_node_world(
                &mut *connection,
                lookup.node_id.as_deref(),
                &mut lookup.world_id,
            )
            .await
            {
                // A previously admitted node-only query can predate provisioning.
                Ok(()) => {}
                Err(control::Error::DispatchForbidden) if target.world_id.is_none() => {}
                Err(_) => return Err(Error::Unavailable),
            }
        }
        let legacy_target = (lookup != *target).then_some(sqlx::types::Json(target));
        let owns: bool = sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM admin_control_agents WHERE agent_id<>$1 AND owner_epoch>=$2 AND ($3::text=ANY(served_worlds) OR $4::text=ANY(served_nodes)))")
            .bind(&agent.agent_id).bind(agent.owner_epoch).bind(&lookup.world_id).bind(&lookup.node_id).fetch_one(&mut *connection).await?;
        if !owns {
            return Err(Error::Unavailable);
        }
        // Admission follows the intent across owners. A receipt also proves its own delivery below.
        // Signed issuance timestamps have whole-second precision.
        // The only SQL interpolation is the static row-lock clause for retry admission.
        let row_lock = if for_retry { " FOR UPDATE OF r" } else { "" };
        let request = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT r.* FROM admin_control_requests r
             JOIN audit_log a ON a.request_id=r.request_id AND a.actor=r.actor
                 AND a.action='console.query.admitted'
             JOIN admin_control_agents g ON g.agent_id=$6 AND g.owner_epoch=$7
                 AND g.last_seen_at>clock_timestamp()-interval '30 seconds'
                 AND g.last_seen_at<=clock_timestamp()
                 AND (r.target->>'world_id' IS NULL OR r.target->>'world_id'=ANY(g.served_worlds))
                 AND (r.target->>'node_id' IS NULL OR r.target->>'node_id'=ANY(g.served_nodes)
                      OR (cardinality(g.served_nodes)=0 AND r.target->>'world_id' IS NOT NULL))
             WHERE r.actor=$1 AND r.operation=$2 AND r.target IN ($3,$9)
                 AND (r.params=$4 OR ($4::jsonb IS NULL AND $5::uuid IS NOT NULL))
                 AND ($5::uuid IS NULL OR r.request_id=$5) AND r.issued_at<=clock_timestamp()
                 AND (NOT $10 OR (r.kind='query' AND r.operation_version=1 AND NOT r.dry_run))
                 AND (r.operation NOT IN ('player.search','ops.alerts.list','admin.agent.list','analytics.catalog')
                      OR r.target->>'node_id' IS NOT NULL OR r.target->>'world_id' IS NOT NULL
                      OR (a.target=g.agent_id AND a.after->>'owner_epoch'=g.owner_epoch::text))
                 AND NOT EXISTS (SELECT 1 FROM admin_control_agents other
                     WHERE other.agent_id<>g.agent_id AND other.owner_epoch>=g.owner_epoch
                         AND (r.target->>'world_id'=ANY(other.served_worlds)
                             OR r.target->>'node_id'=ANY(other.served_nodes)
                             OR ($8 AND (g.served_worlds && other.served_worlds OR g.served_nodes && other.served_nodes))
                             OR (r.operation='player.search' AND r.target->>'world_id' IS NULL
                                 AND g.served_worlds && other.served_worlds)))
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
        .bind(sqlx::types::Json(&lookup))
        .bind(params)
        .bind(request_id)
        .bind(&agent.agent_id)
        .bind(agent.owner_epoch)
        .bind(self.phase2_enabled(operation) || control::catalog::AGENT_CATALOG_READS.contains(&operation))
        .bind(legacy_target)
        .bind(for_retry)
        .fetch_optional(&mut *connection)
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
        let phase2 = self
            .store
            .phase2_query(&request.operation, request.operation_version)
            .is_some();
        // Answered phase-2 queries can still be displayed after the dispatch
        // deadline. A successful receipt must have completed before it.
        let display_until = if phase2
            && matches!(
                request.status,
                control::Status::Succeeded | control::Status::Rejected | control::Status::Failed
            ) {
            request.expires_at + PHASE2_RESULT_RETENTION
        } else {
            request.expires_at
        };
        if display_until <= now || request.agent_id.as_deref() != Some(&agent.agent_id) {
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
        let Some(binding) = self
            .agent_binding(agent)
            .filter(|binding| binding.allows_target(&request.target.0))
        else {
            return Ok(None);
        };
        let Some((key, validity)) = control::dispatch::query_result_key(
            &mut *connection,
            request.request_id,
            agent,
            now.unix_timestamp(),
            binding.current_result_key(now.unix_timestamp()),
        )
        .await
        .map_err(|_| Error::Unavailable)?
        else {
            return Ok(None);
        };
        if result.agent_id != agent.agent_id
            || control::Status::from(result.status) != request.status
            || signer::verify_result(&result, &key, validity, now.unix_timestamp()).is_err()
        {
            return Ok(None);
        }
        let valid = if phase2 {
            self.store
                .valid_phase2_query_receipt(&mut *connection, request, &result, &row.payload, now)
                .await
                .map_err(|_| Error::Unavailable)?
        } else {
            control::result_schema::valid_receipt(request, &result, &row.payload, now)
                && bounded_json(&result.result.0, 0)
        };
        if !valid {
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
                 AND ($5::text IS NULL OR $5=ANY(a.served_nodes)
                      OR (cardinality(a.served_nodes)=0 AND $4::text IS NOT NULL))
                 AND NOT EXISTS (SELECT 1 FROM admin_control_agents b
                     WHERE b.agent_id<>a.agent_id AND b.owner_epoch>=a.owner_epoch
                         AND ($4=ANY(b.served_worlds) OR $5=ANY(b.served_nodes)
                             OR ($6 AND a.served_worlds && b.served_worlds)
                             OR ($7 AND (a.served_worlds && b.served_worlds OR a.served_nodes && b.served_nodes))))",
        )
        .bind(request.request_id)
        .bind(&agent.agent_id)
        .bind(agent.owner_epoch)
        .bind(&request.target.world_id)
        .bind(&request.target.node_id)
        .bind(request.operation == "player.search" && request.target.world_id.is_none())
        .bind(phase2)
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

    /// `None` means no usable result. A query that Game has not answered yet is
    /// reported as [`Error::Waiting`], so a page can tell the two apart.
    pub(super) async fn snapshot(
        &self,
        actor: CheckContext,
        admission: SnapshotAdmission<'_>,
        operation: &str,
        permission: &str,
        scope: SnapshotScope<'_>,
        mut params: Value,
    ) -> Result<Option<(Uuid, String, Value)>, Error> {
        let (input, page_source) = match scope {
            SnapshotScope::Global => (None, None),
            SnapshotScope::Ledger(source) => (None, source),
            SnapshotScope::Player(input) => (Some(input), input.page_source(operation)),
        };
        let world = input.and_then(|input| input.world.as_deref());
        let scoped_search = operation == "player.search" && control::dispatch::enabled();
        let agent = self.owner(None, operation, None).await?;
        let target = if control::catalog::GLOBAL_READS.contains(&operation)
            || (operation == "player.search"
                && (!scoped_search || world.is_none())
                && agent.served_worlds.len() > 1)
        {
            control::Target::default()
        } else {
            let world = match world {
                Some(id) if agent.served_worlds.iter().any(|served| served == id) => id.to_owned(),
                Some(_) => return Err(Error::Read(GameReadError::InvalidTarget)),
                None => Self::single_world(&agent)?,
            };
            control::Target {
                world_id: Some(world),
                character_id: input.and_then(|input| input.character.clone()),
                ..Default::default()
            }
        };
        if let Some(source) = page_source {
            // The browser supplies a request ID. Only a verified result for this
            // actor, operation and target can supply the cursor for the next read.
            let prior = self
                .authorized_request(
                    actor.account,
                    &agent,
                    operation,
                    &target,
                    None,
                    Some(source),
                )
                .await?
                .filter(|request| request.status == control::Status::Succeeded)
                .ok_or(Error::Read(GameReadError::InvalidTarget))?;
            if operation == "admin.ledger.query"
                && ["admin_id", "operation", "character_id", "world_id"]
                    .iter()
                    .any(|key| prior.params[key] != params[key])
            {
                return Err(Error::Read(GameReadError::InvalidTarget));
            }
            let result = self
                .verified_result(&agent, Some(&prior))
                .await?
                .ok_or(Error::Read(GameReadError::InvalidTarget))?;
            let cursor = result.result.0["next_cursor"]
                .as_str()
                .ok_or(Error::Read(GameReadError::InvalidTarget))?;
            // The cursor belongs to the original query, including its time window.
            params = prior.params;
            params
                .as_object_mut()
                .ok_or(Error::Unavailable)?
                .insert("cursor".into(), json!(cursor));
        }
        let request = self
            .authorized_request(
                actor.account,
                &agent,
                operation,
                &target,
                Some(&params),
                None,
            )
            .await?;
        let project = |request_id, result: signer::ResultEnvelope| {
            if operation == "player.search"
                && !result.result.0["players"].as_array().is_some_and(|rows| {
                    rows.iter().all(|row| {
                        row["world_id"].as_str().is_some_and(|world| {
                            (!scoped_search
                                || target.world_id.as_deref().is_none_or(|id| id == world))
                                && agent.served_worlds.iter().any(|served| served == world)
                        })
                    })
                })
            {
                return Err(Error::Read(GameReadError::InvalidTarget));
            }
            let mut value = result.result.0;
            if operation == "admin.ledger.query"
                && value["next_cursor"].is_string()
                && value["next_cursor"] == params["cursor"]
            {
                value["next_cursor"] = Value::Null;
            }
            Ok(Some((
                request_id,
                result.completed_at.ok_or(Error::Unavailable)?,
                value,
            )))
        };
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
                    return project(request.request_id, result);
                }
                if input.is_some_and(|input| input.character.is_some()) {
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
                        // Accepted work never expires locally. Past its window an
                        // answer is no longer expected, so stop promising one.
                        return if request.expires_at > OffsetDateTime::now_utc() {
                            Err(Error::Waiting)
                        } else {
                            Ok(None)
                        };
                    }
                }
            }
        }
        let refused = admission.retry.is_none()
            && request.as_ref().is_some_and(|request| {
                matches!(
                    request.status,
                    control::Status::Rejected | control::Status::Failed
                )
            });
        let pending = request.as_ref().is_some_and(|request| {
            request.expires_at > OffsetDateTime::now_utc()
                && matches!(
                    request.status,
                    control::Status::Queued
                        | control::Status::Delivered
                        | control::Status::Accepted
                        | control::Status::InProgress
                )
        });
        if let Some(session) = admission.session {
            let (id, completed) = self
                .admit_query(
                    actor,
                    session,
                    &agent,
                    QuerySpec {
                        operation,
                        permission,
                        grants: &[],
                        target: target.clone(),
                        params: params.clone(),
                        risk: control::RiskClass::R1,
                        admission: admission
                            .retry
                            .map_or(QueryAdmission::Snapshot, QueryAdmission::Retry),
                    },
                )
                .await?;
            if let Some(result) = completed {
                return project(id, result);
            }
            if !refused {
                return Err(Error::Waiting);
            }
        }
        if pending {
            return Err(Error::Waiting);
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
impl StoredChannel {
    /// The latest answer about one node, named alone or together with its World.
    pub(super) async fn read_node(
        &self,
        actor: Uuid,
        agent: &str,
        target: &control::Target,
    ) -> Result<AgentView, Error> {
        let owner = self.node_owner(Some(agent), target).await?;
        self.read_scoped(
            actor,
            owner,
            Operation::Node,
            target,
            target.node_id.as_deref(),
            None,
        )
        .await
    }

    async fn read_scoped(
        &self,
        actor: Uuid,
        owner: control::Agent,
        operation: Operation,
        scope: &control::Target,
        target: Option<&str>,
        request: Option<Uuid>,
    ) -> Result<AgentView, Error> {
        let params = Self::ops_params(operation);
        let mut selected = self
            .authorized_request(
                actor,
                &owner,
                operation.name(),
                scope,
                Some(&params),
                request,
            )
            .await?;
        if selected.is_none()
            && matches!(
                operation,
                Operation::Worlds | Operation::Nodes | Operation::Migrations
            )
        {
            // Reads admitted before the list limit was explicit used empty parameters.
            selected = self
                .authorized_request(
                    actor,
                    &owner,
                    operation.name(),
                    scope,
                    Some(&json!({})),
                    request,
                )
                .await?;
        }
        let missing_selection = request.is_some() && selected.is_none();
        let (verified, read_error) = match self.verified_result(&owner, selected.as_ref()).await {
            Ok(result) => (result, None),
            Err(Error::Read(error)) => (None, Some(error)),
            Err(error) => return Err(error),
        };
        let default_status = if missing_selection {
            QueryStatus::Unavailable
        } else {
            QueryStatus::Pending
        };
        let status = selected.as_ref().map_or(default_status, |request| {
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
            last_contact: owner.last_seen_at.into(),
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
            let observed_at = result
                .completed_at
                .as_deref()
                .and_then(|value| OffsetDateTime::parse(value, &Rfc3339).ok())
                .ok_or(Error::Unavailable)?;
            view.status = QueryStatus::Succeeded;
            view.result = Some(CachedResult {
                owner_epoch: view.owner_epoch,
                request_id: request.request_id,
                actor,
                agent: owner.agent_id.clone(),
                operation,
                target: target.map(str::to_owned),
                observed_at: observed_at.into(),
                partial: super::projection::partial(operation, &result.result.0),
                revision: result.effective_revision.unwrap_or_default(),
                records,
            });
        }
        Ok(view)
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
        self.read_scoped(actor, owner, operation, &scope, target, request)
            .await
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
                grants: &[],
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
}

#[path = "live_worlds.rs"]
pub(super) mod live_worlds;

#[test]
fn adm3_node_admission_requires_both_route_permissions() -> Result<(), Error> {
    let permissions = query_permissions("game.ops.read", &super::node_telemetry::GRANTS)?;
    assert!(permissions.contains(&Permission::Access));
    assert!(permissions.contains(&Permission::GameOpsRead));
    assert!(permissions.contains(&Permission::GameNodeRead));
    Ok(())
}
