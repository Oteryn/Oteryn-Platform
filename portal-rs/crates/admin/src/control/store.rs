use super::{catalog, dispatch, result_schema, signer};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Row, types::time::OffsetDateTime};
use time::{Duration, format_description::well_known::Rfc3339};
use uuid::Uuid;

/// Only the signed HTTP ingress and verified historical recovery call this,
/// after accepting the corresponding terminal result in the same transaction.
pub(super) async fn project_namelock(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    request: &Request,
    status: Status,
    result: &Value,
    ledger: Option<&str>,
) -> Result<(), Error> {
    use oteryn_characters::services::namelock;
    if request.dry_run
        || request.kind != Kind::Command
        || status != Status::Succeeded
        || ledger.is_none_or(|id| id.trim().is_empty())
    {
        return Ok(());
    }
    let failed = |error| match error {
        oteryn_characters::commands::Error::Conflict => Error::Conflict,
        _ => Error::Unavailable,
    };
    let id = |raw: Option<&str>| {
        raw.and_then(|value| Uuid::parse_str(value).ok())
            .ok_or(Error::InvalidInput)
    };
    if request.operation == catalog::RENAME {
        // A result that does not qualify is refused elsewhere; it renames nothing here.
        if !result_schema::valid_operation_result(
            &request.operation,
            request.operation_version,
            &request.params,
            result,
        ) {
            return Ok(());
        }
        let name = result["name"].as_str().ok_or(Error::InvalidInput)?;
        let character = id(request.target.character_id.as_deref())?;
        return namelock::renamed(tx, character, name).await.map_err(failed);
    }
    let (stream, revision, state, expiry) = match request.operation.as_str() {
        "staff.namelock" => (
            "sanction_id",
            "sanction_revision",
            "active",
            request.params["expires_at"].as_str(),
        ),
        "sanction.revoke"
            if result["profile"] == "namelock" && result["sanction_state"] == "revoked" =>
        {
            ("sanction_stream_id", "decision_revision", "lifted", None)
        }
        _ => return Ok(()),
    };
    if !result_schema::valid_operation_result(
        &request.operation,
        request.operation_version,
        &request.params,
        result,
    ) {
        return Err(Error::InvalidInput);
    }
    namelock::apply(
        tx,
        namelock::Decision {
            character: id(request.target.character_id.as_deref())?,
            stream: id(result[stream].as_str())?,
            revision: result[revision].as_i64().ok_or(Error::InvalidInput)?,
            state,
            reason: request.reason["code"].as_str().ok_or(Error::InvalidInput)?,
            expires_at: expiry,
        },
    )
    .await
    .map_err(failed)
}

/// Results recorded before the lock projection existed never reached it. An
/// authenticated replay of the same evidence projects the retained success.
pub(super) async fn project_retained_namelock(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    request: &Request,
) -> Result<(), Error> {
    if !matches!(
        request.operation.as_str(),
        "staff.namelock" | "sanction.revoke"
    ) {
        return Ok(());
    }
    let retained: Option<(Value, Option<String>)> = sqlx::query_as(
        "SELECT payload,game_ledger_id FROM admin_control_results
         WHERE request_id=$1 AND status='succeeded' ORDER BY received_at DESC LIMIT 1",
    )
    .bind(request.request_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((payload, ledger)) = retained else {
        return Ok(());
    };
    match project_namelock(
        tx,
        request,
        Status::Succeeded,
        &payload["result"],
        ledger.as_deref(),
    )
    .await
    {
        // A retained result that does not qualify is still valid history.
        Err(Error::InvalidInput) => Ok(()),
        result => result,
    }
}

macro_rules! text_enum {
    ($name:ident { $($variant:ident => $wire:literal),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
        #[sqlx(type_name = "text")]
        pub enum $name {
            $(#[serde(rename = $wire)] #[sqlx(rename = $wire)] $variant),+
        }
        impl $name {
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $wire),+ }
            }
        }
    };
}
text_enum!(Kind { Command => "command", Query => "query" });
text_enum!(RiskClass { R0 => "R0", R1 => "R1", R2 => "R2", R3 => "R3", R4 => "R4" });
text_enum!(Status {
    Queued => "queued", Delivered => "delivered", Accepted => "accepted",
    InProgress => "in_progress", Succeeded => "succeeded", Failed => "failed",
    Rejected => "rejected", Expired => "expired", Cancelled => "cancelled"
});
text_enum!(Decision { Approved => "approved", Rejected => "rejected" });

impl From<super::signer::Status> for Status {
    fn from(status: super::signer::Status) -> Self {
        use super::signer::Status as Wire;
        match status {
            Wire::Accepted => Self::Accepted,
            Wire::InProgress => Self::InProgress,
            Wire::Succeeded => Self::Succeeded,
            Wire::Failed => Self::Failed,
            Wire::Rejected => Self::Rejected,
            Wire::Expired => Self::Expired,
            Wire::Cancelled => Self::Cancelled,
        }
    }
}

impl Status {
    /// Short operations may return a final result directly after delivery.
    /// Only progress may repeat. `record_result` separately reconciles final
    /// evidence after a local delivery timeout; agent terminal states stay final.
    pub const fn permits(self, next: Self) -> bool {
        matches!(
            (self, next),
            (
                Self::Delivered,
                Self::Accepted
                    | Self::Succeeded
                    | Self::Failed
                    | Self::Rejected
                    | Self::Expired
                    | Self::Cancelled
            ) | (
                Self::Accepted | Self::InProgress,
                Self::InProgress | Self::Succeeded | Self::Failed | Self::Cancelled
            )
        )
    }
}

pub(super) const MAX_ADVERTISED_OPERATIONS: usize = 1024;

/// This flag is off unless explicitly enabled. Unknown environment values deny.
#[derive(Debug, Clone, Copy, Default)]
pub struct Config {
    pub enabled: bool,
}
impl Config {
    pub fn from_env() -> Self {
        Self {
            enabled: std::env::var("PORTAL_ADMIN_CONTROL_ENABLED").as_deref() == Ok("true"),
        }
    }
}

/// Explicit opt-in for pinned phase-2 and phase-3 operation names. A phase-3
/// entry lets hello register the agent's advertisement; `operation` returns
/// phase-2 operations alone, and `dispatched` adds the typed corrections.
/// `activity` also admits version 2 of an allowlisted `analytics.query`.
#[derive(Debug, Clone, Default)]
pub struct Phase2Allowlist {
    operations: Vec<String>,
    activity: bool,
}

impl Phase2Allowlist {
    pub fn new(operations: Vec<String>) -> Result<Self, Error> {
        if operations.iter().any(|name| {
            (super::catalog::phase2_operation(name).is_none()
                && super::catalog::phase3_operation(name).is_none())
                || !super::result_schema::has_phase2_schemas(name)
        }) {
            return Err(Error::InvalidInput);
        }
        Ok(Self {
            operations,
            activity: false,
        })
    }

    #[must_use]
    pub fn with_activity(mut self, enabled: bool) -> Self {
        self.activity = enabled;
        self
    }

    pub(crate) fn activity(&self) -> bool {
        self.activity
    }

    /// The wire versions that a signed phase-2 request may carry.
    fn versions(&self) -> Vec<i32> {
        let mut versions = vec![super::catalog::PHASE2_VERSION];
        if self.activity {
            versions.push(super::catalog::ACTIVITY_VERSION);
        }
        versions
    }

    pub fn from_env() -> Result<Self, Error> {
        let allowlist = match std::env::var("PORTAL_ADMIN_CONTROL_PHASE2_OPERATIONS") {
            Ok(raw) => Self::new(serde_json::from_str(&raw).map_err(|_| Error::InvalidInput)?)?,
            Err(std::env::VarError::NotPresent) => Self::default(),
            Err(std::env::VarError::NotUnicode(_)) => return Err(Error::InvalidInput),
        };
        Ok(allowlist.with_activity(super::catalog::analytics_overview_enabled()))
    }

    pub(crate) fn operation(
        &self,
        name: &str,
        version: i32,
    ) -> Option<&'static super::catalog::GameOperation> {
        let served = version == super::catalog::PHASE2_VERSION
            || (self.activity
                && name == "analytics.query"
                && version == super::catalog::ACTIVITY_VERSION);
        if served && self.operations.iter().any(|op| op == name) {
            super::catalog::phase2_operation(name)
        } else {
            None
        }
    }

    /// What may be signed and sent: phase 2 and the typed corrections.
    pub(crate) fn dispatched(
        &self,
        name: &str,
        version: i32,
    ) -> Option<&'static super::catalog::GameOperation> {
        self.operation(name, version).or_else(|| {
            self.phase3_operation(name, version)
                .filter(|op| super::catalog::correction_operation(op.name).is_some())
        })
    }

    pub(crate) fn phase3_operation(
        &self,
        name: &str,
        version: i32,
    ) -> Option<&'static super::catalog::GameOperation> {
        if version == super::catalog::PHASE3_VERSION && self.operations.iter().any(|op| op == name)
        {
            super::catalog::phase3_operation(name)
        } else {
            None
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("admin control is disabled")]
    Disabled,
    #[error("invalid admin control input")]
    InvalidInput,
    #[error("admin operation idempotency conflict")]
    Conflict,
    #[error("admin control request not found")]
    NotFound,
    #[error("agent unavailable, superseded or ownership ambiguous")]
    Unavailable,
    #[error("negotiated delivery authority unavailable")]
    DispatchForbidden,
    #[error("negotiated result signer is untrusted")]
    ResultSignerUntrusted,
    #[error("admin control transition refused")]
    IllegalTransition,
    #[error("requester cannot approve their own request")]
    SelfApproval,
    #[error("admin control audit unavailable")]
    Audit(#[from] crate::rbac::Error),
    #[error("admin control storage unavailable")]
    Storage(#[from] sqlx::Error),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub world_id: Option<String>,
    pub node_id: Option<String>,
    pub character_id: Option<String>,
    pub account_ref: Option<String>,
}
impl Target {
    pub(super) fn valid(&self) -> bool {
        [
            &self.world_id,
            &self.node_id,
            &self.character_id,
            &self.account_ref,
        ]
        .into_iter()
        .flatten()
        .all(|value| bounded(value, 256))
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdvertisedOperation {
    pub operation: String,
    pub operation_version: i32,
    pub kind: Kind,
}
#[derive(Debug, Clone)]
pub struct AgentHello {
    pub agent_id: String,
    pub build: String,
    pub catalog_digest: Vec<u8>,
    pub advertised_operations: Vec<AdvertisedOperation>,
    pub served_worlds: Vec<String>,
    pub served_nodes: Vec<String>,
    pub owner_epoch: i64,
}
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Agent {
    pub agent_id: String,
    pub build: String,
    pub catalog_digest: Vec<u8>,
    pub advertised_operations: sqlx::types::Json<Vec<AdvertisedOperation>>,
    pub served_worlds: Vec<String>,
    pub served_nodes: Vec<String>,
    pub owner_epoch: i64,
    pub last_seen_at: OffsetDateTime,
    pub connected: bool,
}

impl Agent {
    /// Whether this agent answers for every World and node the target names. An agent that
    /// lists no nodes serves the live nodes of its Worlds, so it takes a node only together
    /// with one of those Worlds; the Game refuses a node that World does not have.
    pub(crate) fn serves(&self, target: &Target) -> bool {
        target
            .world_id
            .as_ref()
            .is_none_or(|id| self.served_worlds.contains(id))
            && target.node_id.as_ref().is_none_or(|id| {
                self.served_nodes.contains(id)
                    || (self.served_nodes.is_empty() && target.world_id.is_some())
            })
    }
}

/// Configured result authority and scope for the ratified agent channel.
pub(crate) struct ChannelDelivery<'a> {
    pub worlds: &'a [String],
    pub nodes: &'a [String],
    pub validity: super::signer::Validity,
}

/// A signed, schema-checked request supplied by the trusted signing layer.
/// Digests and canonical bytes are preserved verbatim, never recomputed from JSONB.
#[derive(Debug, Clone)]
pub struct NewRequest {
    pub request_id: Uuid,
    pub admin_operation_id: Uuid,
    pub operation: String,
    pub operation_version: i32,
    pub kind: Kind,
    pub target: Target,
    pub params: Value,
    pub params_digest: Vec<u8>,
    pub dry_run: bool,
    pub risk_class: RiskClass,
    pub actor: Uuid,
    pub reason: Value,
    pub approvals: Vec<Approval>,
    pub issued_at: OffsetDateTime,
    pub expires_at: OffsetDateTime,
    pub nonce: Vec<u8>,
    pub signer_key_id: String,
    pub canonical_envelope: Vec<u8>,
    pub signature: Vec<u8>,
}
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    pub approval_id: Uuid,
    pub approver: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    pub approved_at: OffsetDateTime,
    pub preview_digest: Vec<u8>,
    pub decision: Decision,
}
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Request {
    pub request_id: Uuid,
    pub admin_operation_id: Uuid,
    pub operation: String,
    pub operation_version: i32,
    pub kind: Kind,
    pub target: sqlx::types::Json<Target>,
    pub params: Value,
    pub params_digest: Vec<u8>,
    pub dry_run: bool,
    pub risk_class: RiskClass,
    pub actor: Uuid,
    pub reason: Value,
    pub approvals: Value,
    pub issued_at: OffsetDateTime,
    pub expires_at: OffsetDateTime,
    pub nonce: Vec<u8>,
    pub signer_key_id: String,
    pub canonical_envelope: Vec<u8>,
    pub signature: Vec<u8>,
    pub status: Status,
    pub agent_id: Option<String>,
    pub delivered_at: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}
#[derive(Debug, Clone)]
pub struct NewResult {
    pub request_id: Uuid,
    pub agent_id: String,
    pub status: Status,
    pub game_ledger_id: Option<String>,
    pub error_code: Option<String>,
    /// Full verified result envelope, including progress or preview where present.
    pub payload: Value,
}
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ResultRow {
    pub result_id: Uuid,
    pub request_id: Uuid,
    pub agent_id: String,
    pub status: Status,
    pub game_ledger_id: Option<String>,
    pub error_code: Option<String>,
    pub payload: Value,
    pub received_at: OffsetDateTime,
}
#[derive(Debug, Default)]
pub struct Filter {
    pub actor: Option<Uuid>,
    pub operation: Option<String>,
    pub status: Option<Status>,
    pub before: Option<(OffsetDateTime, Uuid)>,
}

#[derive(Debug, Clone)]
pub struct Store {
    pool: PgPool,
    config: Config,
    phase2: Phase2Allowlist,
    catalog_reads: bool,
}
impl Store {
    pub fn new(pool: PgPool, config: Config) -> Self {
        Self {
            pool,
            config,
            phase2: Phase2Allowlist::default(),
            catalog_reads: false,
        }
    }

    pub fn with_phase2_allowlist(mut self, phase2: Phase2Allowlist) -> Self {
        self.phase2 = phase2;
        self
    }

    pub(crate) fn with_catalog_reads(mut self, enabled: bool) -> Self {
        self.catalog_reads = enabled;
        self
    }

    pub(crate) fn catalog_reads(&self) -> bool {
        self.catalog_reads
    }

    pub(crate) fn phase2(&self) -> &Phase2Allowlist {
        &self.phase2
    }
    pub(crate) fn enabled(&self) -> Result<(), Error> {
        if self.config.enabled {
            Ok(())
        } else {
            Err(Error::Disabled)
        }
    }

    /// Only a transport-authenticated hello may call this method. Epoch rollback
    /// and same-epoch scope changes are refused; competing owners deny at claim.
    fn validate_registration(&self, hello: &AgentHello) -> Result<(), Error> {
        self.enabled()?;
        if !bounded(&hello.agent_id, 128)
            || !bounded(&hello.build, 256)
            || hello.catalog_digest.len() != 32
            || hello.owner_epoch <= 0
            || hello.advertised_operations.len() > MAX_ADVERTISED_OPERATIONS
            || hello.served_worlds.len() + hello.served_nodes.len() > 1024
            || !hello
                .served_worlds
                .iter()
                .chain(&hello.served_nodes)
                .all(|s| bounded(s, 256))
            || !hello
                .advertised_operations
                .iter()
                .all(|op| bounded(&op.operation, 128) && op.operation_version > 0)
            || hello
                .advertised_operations
                .iter()
                .enumerate()
                .any(|(i, op)| {
                    hello.advertised_operations[..i].iter().any(|other| {
                        other.operation == op.operation
                            && other.operation_version == op.operation_version
                    })
                })
        {
            return Err(Error::InvalidInput);
        }
        Ok(())
    }

    pub async fn register_agent(&self, hello: &AgentHello) -> Result<(), Error> {
        self.validate_registration(hello)?;
        let mut tx = self.pool.begin().await?;
        crate::rbac::mutation_budget(&mut tx).await?;
        self.register_agent_in(&mut tx, hello).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn register_agent_in(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        hello: &AgentHello,
    ) -> Result<(), Error> {
        self.validate_registration(hello)?;
        ownership_lock(tx, false).await?;
        let changed = sqlx::query(
            "INSERT INTO admin_control_agents (agent_id, build, catalog_digest, advertised_operations,
                served_worlds, served_nodes, owner_epoch, last_seen_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7,clock_timestamp())
             ON CONFLICT (agent_id) DO UPDATE SET build=EXCLUDED.build,
                catalog_digest=EXCLUDED.catalog_digest, advertised_operations=EXCLUDED.advertised_operations,
                served_worlds=EXCLUDED.served_worlds, served_nodes=EXCLUDED.served_nodes,
                owner_epoch=EXCLUDED.owner_epoch, last_seen_at=clock_timestamp(), updated_at=clock_timestamp()
             WHERE EXCLUDED.owner_epoch > admin_control_agents.owner_epoch OR
                (EXCLUDED.owner_epoch = admin_control_agents.owner_epoch
                 AND EXCLUDED.served_worlds = admin_control_agents.served_worlds
                 AND EXCLUDED.served_nodes = admin_control_agents.served_nodes)",
        ).bind(&hello.agent_id).bind(&hello.build).bind(&hello.catalog_digest)
            .bind(sqlx::types::Json(&hello.advertised_operations)).bind(&hello.served_worlds)
            .bind(&hello.served_nodes).bind(hello.owner_epoch).execute(&mut **tx).await?.rows_affected();
        if changed == 0 {
            return Err(Error::Unavailable);
        }
        Ok(())
    }

    /// The epoch comes from the authenticated agent session, not browser input.
    pub async fn heartbeat(&self, agent: &str, epoch: i64) -> Result<(), Error> {
        self.enabled()?;
        if !bounded(agent, 128) || epoch <= 0 {
            return Err(Error::InvalidInput);
        }
        let mut tx = self.pool.begin().await?;
        crate::rbac::mutation_budget(&mut tx).await?;
        ownership_lock(&mut tx, false).await?;
        let changed = sqlx::query(
            "UPDATE admin_control_agents SET last_seen_at=clock_timestamp(), updated_at=clock_timestamp()
            WHERE agent_id=$1 AND owner_epoch=$2",
        )
        .bind(agent)
        .bind(epoch)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        if changed == 0 {
            return Err(Error::Unavailable);
        }
        Ok(())
    }

    /// Sign and enqueue an authorized phase-2 intent. The caller supplies the
    /// authenticated actor and policy evidence. Delivery still checks the
    /// current agent registration, scope, and existing high-risk evidence gate.
    pub async fn enqueue_phase2(
        &self,
        envelope: signer::RequestEnvelope,
        approvals: Vec<Approval>,
        keys: &signer::KeyRing,
        key_id: &str,
    ) -> Result<Request, Error> {
        let version = self.validate_phase2_intent(&envelope, &approvals)?;
        let mut tx = self.pool.begin().await?;
        crate::rbac::mutation_budget(&mut tx).await?;
        let request = self
            .sign_phase2_in(&mut tx, envelope, approvals, keys, key_id, version)
            .await?;
        tx.commit().await?;
        Ok(request)
    }

    /// Enqueue inside the caller's admission transaction and mutation budget.
    pub(crate) async fn enqueue_phase2_in(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        envelope: signer::RequestEnvelope,
        approvals: Vec<Approval>,
        keys: &signer::KeyRing,
        key_id: &str,
    ) -> Result<Request, Error> {
        let version = self.validate_phase2_intent(&envelope, &approvals)?;
        self.sign_phase2_in(tx, envelope, approvals, keys, key_id, version)
            .await
    }

    pub(crate) fn phase2_query(
        &self,
        name: &str,
        version: i32,
    ) -> Option<&'static catalog::GameOperation> {
        self.enabled().ok()?;
        self.phase2
            .operation(name, version)
            .filter(|op| op.kind == signer::Kind::Query)
    }

    pub(crate) fn valid_phase2_query(&self, name: &str, version: i32, params: &Value) -> bool {
        self.phase2_query(name, version).is_some()
            && result_schema::valid_versioned_params(name, version, params)
    }

    pub(crate) async fn valid_phase2_query_receipt(
        &self,
        connection: &mut sqlx::PgConnection,
        request: &Request,
        result: &signer::ResultEnvelope,
        payload: &Value,
        now: OffsetDateTime,
    ) -> Result<bool, Error> {
        Ok(request.kind == Kind::Query
            && !request.dry_run
            && self.valid_phase2_query(
                &request.operation,
                request.operation_version,
                &request.params,
            )
            && result_schema::valid_operation_receipt(request, result, payload, now)
            && phase2_signed(connection, request.request_id).await?)
    }

    fn validate_phase2_intent(
        &self,
        envelope: &signer::RequestEnvelope,
        approvals: &[Approval],
    ) -> Result<i32, Error> {
        self.enabled()?;
        let version = i32::try_from(envelope.operation_version).map_err(|_| Error::InvalidInput)?;
        let operation = self
            .phase2
            .dispatched(&envelope.operation, version)
            .ok_or(Error::Disabled)?;
        let form = result_schema::query_form(operation.name, &envelope.params.0);
        let minimum = form
            .and_then(catalog::analytics_query)
            .map_or(operation.minimum, |query| query.minimum);
        if envelope.kind != operation.kind
            || envelope.risk_class < minimum
            || envelope.actor.permission != operation.permission
            || !result_schema::valid_versioned_params(operation.name, version, &envelope.params.0)
            || (envelope.kind == signer::Kind::Query && envelope.dry_run)
            || (envelope.kind == signer::Kind::Command && envelope.reason.is_none())
            || envelope.approvals.len() != approvals.len()
            || !envelope
                .approvals
                .iter()
                .zip(approvals)
                .all(|(wire, stored)| {
                    wire.approval_id == stored.approval_id.to_string()
                        && wire.admin_id == stored.approver.to_string()
                        && OffsetDateTime::parse(&wire.approved_at, &Rfc3339).ok()
                            == Some(stored.approved_at)
                        && stored.decision == Decision::Approved
                })
        {
            return Err(Error::InvalidInput);
        }

        Ok(version)
    }

    async fn sign_phase2_in(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        mut envelope: signer::RequestEnvelope,
        approvals: Vec<Approval>,
        keys: &signer::KeyRing,
        key_id: &str,
        version: i32,
    ) -> Result<Request, Error> {
        dispatch::bind_node_world(
            tx,
            envelope.target.node_id.as_deref(),
            &mut envelope.target.world_id,
        )
        .await?;
        let now: OffsetDateTime =
            sqlx::query_scalar("SELECT date_trunc('second', clock_timestamp())")
                .fetch_one(&mut **tx)
                .await?;
        if !fresh_phase2_authorization(envelope.risk_class, &envelope.actor, &approvals, now) {
            return Err(Error::InvalidInput);
        }
        let expires_at = now + Duration::seconds(60);
        envelope.issued_at = now.format(&Rfc3339).map_err(|_| Error::InvalidInput)?;
        envelope.expires_at = expires_at
            .format(&Rfc3339)
            .map_err(|_| Error::InvalidInput)?;
        // The staff profile fixes the exact risk, preview and expiry of each request.
        if catalog::StaffOperation::lookup(&envelope.operation).is_some() {
            catalog::validate_staff_request(&envelope).map_err(|_| Error::InvalidInput)?;
        }
        let nonce = envelope.request_id.as_bytes().to_vec();
        envelope.nonce = URL_SAFE_NO_PAD.encode(&nonce);
        keys.sign(&mut envelope, key_id, now.unix_timestamp())
            .map_err(|_| Error::InvalidInput)?;
        let input = NewRequest {
            params_digest: signer::params_digest(&envelope.params)
                .map_err(|_| Error::InvalidInput)?
                .to_vec(),
            canonical_envelope: signer::adm_x1_signing_bytes(&envelope)
                .map_err(|_| Error::InvalidInput)?,
            signature: URL_SAFE_NO_PAD
                .decode(&envelope.signature)
                .map_err(|_| Error::InvalidInput)?,
            request_id: envelope.request_id,
            admin_operation_id: envelope.admin_operation_id,
            operation: envelope.operation,
            operation_version: version,
            kind: match envelope.kind {
                signer::Kind::Query => Kind::Query,
                signer::Kind::Command => Kind::Command,
            },
            target: Target {
                world_id: envelope.target.world_id,
                node_id: envelope.target.node_id,
                character_id: envelope.target.character_id,
                account_ref: envelope.target.account_ref,
            },
            params: envelope.params.0,
            dry_run: envelope.dry_run,
            risk_class: match envelope.risk_class {
                signer::RiskClass::R0 => RiskClass::R0,
                signer::RiskClass::R1 => RiskClass::R1,
                signer::RiskClass::R2 => RiskClass::R2,
                signer::RiskClass::R3 => RiskClass::R3,
                signer::RiskClass::R4 => RiskClass::R4,
            },
            actor: envelope
                .actor
                .admin_id
                .parse()
                .map_err(|_| Error::InvalidInput)?,
            reason: envelope
                .reason
                .map(serde_json::to_value)
                .transpose()
                .map_err(|_| Error::InvalidInput)?
                .unwrap_or_else(|| serde_json::json!({})),
            approvals,
            issued_at: now,
            expires_at,
            nonce,
            signer_key_id: envelope.signer_key_id,
        };
        let owner = if catalog::global_alerts(&input.operation, &input.target) {
            ownership_lock(tx, true).await?;
            let agents = self.current_channel_agents(&mut **tx).await?;
            Some(
                catalog::global_alerts_owner(&agents, &input.operation, input.kind)
                    .ok_or(Error::Unavailable)?
                    .clone(),
            )
        } else {
            None
        };
        let request = self.insert_request(tx, &input, true).await?;
        if let Some(owner) = owner
            && request.request_id == input.request_id
        {
            Self::bind_phase2_route(tx, &request, &owner.agent_id, owner.owner_epoch).await?;
        }
        Ok(request)
    }

    pub(crate) async fn bind_phase2_route(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        request: &Request,
        agent: &str,
        epoch: i64,
    ) -> Result<(), Error> {
        sqlx::query(
            "INSERT INTO audit_log(actor,action,target,before,after,request_id)
             SELECT $1,'admin.control.phase2.routed',$2,'null',$3,$4
             WHERE NOT EXISTS (SELECT 1 FROM audit_log WHERE request_id=$4
                               AND action='admin.control.phase2.routed')",
        )
        .bind(request.actor)
        .bind(agent)
        .bind(serde_json::json!({"owner_epoch": epoch.to_string()}))
        .bind(request.request_id)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    pub async fn enqueue(&self, input: &NewRequest) -> Result<Request, Error> {
        self.enabled()?;
        validate_request(input)?;
        let mut tx = self.pool.begin().await?;
        crate::rbac::mutation_budget(&mut tx).await?;
        let request = self.enqueue_in(&mut tx, input).await?;
        tx.commit().await?;
        Ok(request)
    }
    pub async fn enqueue_in(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        input: &NewRequest,
    ) -> Result<Request, Error> {
        self.enabled()?;
        self.insert_request(tx, input, false).await
    }

    async fn insert_request(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        input: &NewRequest,
        phase2: bool,
    ) -> Result<Request, Error> {
        validate_request(input)?;
        if dispatch::enabled() {
            let envelope = dispatch::signed_request(&input.canonical_envelope, &input.signature)?;
            dispatch::exact_bytes(&envelope)?;
            if envelope["request_id"] != input.request_id.to_string()
                || envelope["admin_operation_id"] != input.admin_operation_id.to_string()
                || !dispatch::canonical_uuid_v7(&input.request_id.to_string())
                || !dispatch::canonical_uuid_v7(&input.admin_operation_id.to_string())
                || input
                    .target
                    .world_id
                    .as_deref()
                    .is_some_and(|id| !dispatch::canonical_uuid_v7(id))
            {
                return Err(Error::InvalidInput);
            }
            let mut world = input.target.world_id.clone();
            dispatch::bind_node_world(tx, input.target.node_id.as_deref(), &mut world).await?;
            if world != input.target.world_id {
                return Err(Error::InvalidInput);
            }
        }
        dispatch::check_logical_identity(tx, input.request_id, input.admin_operation_id).await?;
        let inserted: Option<Request> = sqlx::query_as(
            "INSERT INTO admin_control_requests (request_id, admin_operation_id, operation, operation_version,
                kind, target, params, params_digest, dry_run, risk_class, actor, reason, approvals,
                issued_at, expires_at, nonce, signer_key_id, canonical_envelope, signature)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19)
             ON CONFLICT DO NOTHING RETURNING *",
        ).bind(input.request_id).bind(input.admin_operation_id).bind(&input.operation)
            .bind(input.operation_version).bind(input.kind).bind(sqlx::types::Json(&input.target))
            .bind(&input.params).bind(&input.params_digest).bind(input.dry_run).bind(input.risk_class)
            .bind(input.actor).bind(&input.reason).bind(sqlx::types::Json(&input.approvals))
            .bind(input.issued_at).bind(input.expires_at).bind(&input.nonce).bind(&input.signer_key_id)
            .bind(&input.canonical_envelope).bind(&input.signature).fetch_optional(&mut **tx).await?;
        let request = if let Some(request) = inserted {
            for approval in &input.approvals {
                sqlx::query("INSERT INTO admin_approvals (approval_id,request_id,approver,approved_at,preview_digest,decision)
                    VALUES ($1,$2,$3,$4,$5,$6)")
                    .bind(approval.approval_id).bind(input.request_id).bind(approval.approver)
                    .bind(approval.approved_at).bind(&approval.preview_digest).bind(approval.decision)
                    .execute(&mut **tx).await?;
            }
            audit(
                tx,
                input.request_id,
                Some(input.actor),
                None,
                Status::Queued,
                None,
            )
            .await?;
            // Record admission atomically with the signed request. The channel
            // requires this event before it can deliver a phase-2 operation.
            if phase2 {
                sqlx::query(
                    "INSERT INTO audit_log (actor,action,target,before,after,request_id)
                    VALUES ($1,'admin.control.phase2.signed',$2,'null','null',$3)",
                )
                .bind(input.actor)
                .bind(input.request_id.to_string())
                .bind(input.request_id)
                .execute(&mut **tx)
                .await?;
            }
            request
        } else {
            let existing: Request =
                sqlx::query_as("SELECT * FROM admin_control_requests WHERE admin_operation_id=$1")
                    .bind(input.admin_operation_id)
                    .fetch_optional(&mut **tx)
                    .await?
                    .ok_or(Error::Conflict)?;
            if (phase2 && !phase2_signed(tx, existing.request_id).await?)
                || existing.params_digest != input.params_digest
                || existing.params != input.params
                || existing.operation != input.operation
                || existing.operation_version != input.operation_version
                || existing.kind != input.kind
                || existing.target.0 != input.target
                || existing.actor != input.actor
                || existing.dry_run != input.dry_run
                || existing.risk_class != input.risk_class
                || normalized_reason(&existing.reason) != normalized_reason(&input.reason)
                || existing.approvals
                    != serde_json::to_value(&input.approvals).map_err(|_| Error::InvalidInput)?
            {
                return Err(Error::Conflict);
            }
            existing
        };
        Ok(request)
    }

    /// Request locks serialize evidence attachment against delivery and expiry.
    pub(crate) async fn lock_control_request(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        id: Uuid,
        preview: bool,
    ) -> Result<Request, Error> {
        let request: Request =
            sqlx::query_as("SELECT * FROM admin_control_requests WHERE request_id=$1 FOR UPDATE")
                .bind(id)
                .fetch_optional(&mut **tx)
                .await?
                .ok_or(Error::NotFound)?;
        let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut **tx)
            .await?;
        if request.issued_at > now
            || request.expires_at <= now
            || request.status
                != if preview {
                    Status::Succeeded
                } else {
                    Status::Queued
                }
        {
            return Err(Error::IllegalTransition);
        }
        Ok(request)
    }

    pub(crate) async fn attach_control_evidence(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        request: &Request,
        evidence: &super::controls::Evidence,
    ) -> Result<(), Error> {
        let replay: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM audit_log WHERE request_id=$1 AND action='admin.control.evidence.attached')")
            .bind(request.request_id).fetch_one(&mut **tx).await?;
        if replay {
            return Err(Error::IllegalTransition);
        }
        crate::audit::AdminControlAuditWriter { enabled: true }
            .append(
                tx,
                crate::audit::AdminControlAudit {
                    context: crate::audit::AuditContext {
                        actor: Some(request.actor),
                        request_id: request.request_id,
                    },
                    admin_operation_id: request.admin_operation_id,
                    operation: request.operation.clone(),
                    risk_class: match request.risk_class {
                        RiskClass::R0 => crate::audit::RiskClass::R0,
                        RiskClass::R1 => crate::audit::RiskClass::R1,
                        RiskClass::R2 => crate::audit::RiskClass::R2,
                        RiskClass::R3 => crate::audit::RiskClass::R3,
                        RiskClass::R4 => crate::audit::RiskClass::R4,
                    },
                    target: serde_json::to_value(&request.target)
                        .map_err(|_| Error::InvalidInput)?,
                    reason: evidence
                        .reason
                        .as_ref()
                        .map(serde_json::to_value)
                        .transpose()
                        .map_err(|_| Error::InvalidInput)?,
                    approvals: serde_json::to_value(&evidence.approvals)
                        .map_err(|_| Error::InvalidInput)?,
                    ip: None,
                    user_agent: None,
                    correlation_id: request.request_id,
                    outcome: crate::audit::AuditOutcome::Accepted,
                    game_ledger_id: None,
                },
            )
            .await?;
        crate::audit::append(
            tx,
            crate::audit::Entry {
                context: crate::audit::AuditContext {
                    actor: Some(request.actor),
                    request_id: request.request_id,
                },
                action: "admin.control.evidence.attached",
                target: &request.request_id.to_string(),
                before: Value::Null,
                after: serde_json::to_value(evidence).map_err(|_| Error::InvalidInput)?,
            },
        )
        .await?;
        Ok(())
    }

    /// Claims at most 32 once. Locks are held through delivery and audit commit;
    /// another channel skips locked rows, with no lease or silent re-enqueue.
    pub async fn claim_pending(
        &self,
        agent: &str,
        epoch: i64,
        limit: u32,
    ) -> Result<Vec<Request>, Error> {
        Ok(self
            .claim_pending_in_scope(agent, epoch, limit, None, None)
            .await?
            .0)
    }

    pub(crate) async fn claim_channel(
        &self,
        agent: &str,
        epoch: i64,
        limit: u32,
        scope: ChannelDelivery<'_>,
    ) -> Result<Vec<Request>, Error> {
        Ok(self
            .claim_pending_in_scope(agent, epoch, limit, Some(scope), None)
            .await?
            .0)
    }

    pub(super) async fn claim_dispatch_channel(
        &self,
        agent: &str,
        epoch: i64,
        limit: u32,
        scope: ChannelDelivery<'_>,
        registry: &dispatch::Registry,
        offered: bool,
    ) -> Result<(Vec<Request>, Vec<Vec<u8>>), Error> {
        self.claim_pending_in_scope(agent, epoch, limit, Some(scope), Some((registry, offered)))
            .await
    }

    async fn claim_pending_in_scope(
        &self,
        agent: &str,
        epoch: i64,
        limit: u32,
        scope: Option<ChannelDelivery<'_>>,
        negotiation: Option<(&dispatch::Registry, bool)>,
    ) -> Result<(Vec<Request>, Vec<Vec<u8>>), Error> {
        self.enabled()?;
        if !bounded(agent, 128) || epoch <= 0 || !(1..=32).contains(&limit) {
            return Err(Error::InvalidInput);
        }
        let mut tx = self.pool.begin().await?;
        crate::rbac::mutation_budget(&mut tx).await?;
        // Session and RBAC writers must be fenced before a scheduled account is locked.
        ownership_lock(&mut tx, true).await?;
        if scope.is_some() {
            dispatch::ingress_lock(&mut tx, true).await?;
        }
        let (eligible_schedules, blocked_schedules) = if scope.is_some() {
            super::commands::scheduled::authorize_delivery(&mut tx, &self.pool, agent, epoch, limit)
                .await?
        } else {
            (vec![], vec![])
        };
        if scope.is_some()
            && self.phase2.operations.iter().any(|name| {
                catalog::dispatched_operation(name)
                    .is_some_and(|op| op.kind == signer::Kind::Command)
            })
        {
            // Keep scheduled grant rechecks serialized with delivery.
            // Immediate commands use the grants verified at admission.
            crate::rbac::lock_mutation_for_read(&mut tx).await?;
        }
        let dispatch_state = if let Some((registry, offered)) = negotiation {
            let session = dispatch::session(&mut tx, registry, agent, epoch, offered).await?;
            if session.is_some() {
                dispatch::lock_identities(&mut tx).await?;
            }
            session.map(|session| session.admission)
        } else {
            if scope.is_some() {
                dispatch::check_bare_admission(&mut tx).await?;
            }
            None
        };
        let available: Option<String> = sqlx::query_scalar(
            "SELECT agent_id FROM admin_control_agents
            WHERE agent_id=$1 AND owner_epoch=$2 AND last_seen_at > clock_timestamp()-interval '30 seconds'
            AND last_seen_at <= clock_timestamp() FOR SHARE",
        )
        .bind(agent)
        .bind(epoch)
        .fetch_optional(&mut *tx)
        .await?;
        if available.is_none() {
            return Err(Error::Unavailable);
        }
        for (id, reason) in blocked_schedules {
            super::commands::scheduled::block_delivery(&mut tx, id, reason).await?;
        }
        let mut reads = catalog::REGISTERED_READS.to_vec();
        let mut global_reads = catalog::GLOBAL_READS.to_vec();
        if self.catalog_reads {
            reads.extend(catalog::AGENT_CATALOG_READS);
            global_reads.extend(catalog::AGENT_CATALOG_READS);
        }
        let select = "SELECT r.* FROM admin_control_requests r, admin_control_agents a
                WHERE a.agent_id=$1 AND a.owner_epoch=$2 AND r.status='queued'
                AND r.issued_at <= clock_timestamp() AND r.expires_at > clock_timestamp()
                AND ($6::text[] IS NULL OR (
                    a.served_worlds <@ $7::text[] AND a.served_nodes <@ $8::text[]
                    AND ($14::text IS NOT NULL OR (floor(extract(epoch FROM clock_timestamp())) >= $9::bigint
                    AND floor(extract(epoch FROM clock_timestamp())) < $10::bigint))))
                AND CASE WHEN EXISTS (
                    SELECT 1 FROM audit_log signed WHERE signed.request_id=r.request_id
                    AND signed.action='admin.control.phase2.signed'
                ) THEN $6 IS NOT NULL AND r.operation_version=ANY($12) AND r.operation=ANY($11)
                    AND (r.operation_version=1 OR r.operation='analytics.query')
                  ELSE ($6::text[] IS NULL OR (r.kind='query' AND r.operation_version=1
                        AND NOT r.dry_run AND r.operation=ANY($6)))
                  END
                AND (NOT EXISTS (
                    SELECT 1 FROM admin_control_scheduled_commands s WHERE s.intent_id=r.request_id
                ) OR EXISTS (
                    SELECT 1 FROM admin_control_scheduled_commands s
                    WHERE s.intent_id=r.request_id AND s.intent_id=ANY($13)
                      AND s.state='executed' AND s.approval_expires_at>clock_timestamp()))
                AND ((r.risk_class NOT IN ('R3','R4') AND r.operation<>'node.drain') OR r.dry_run OR NOT EXISTS (
                    SELECT 1 FROM admin_control_command_intents i WHERE i.id=r.request_id
                ) OR r.request_id=ANY($13) OR EXISTS (
                    SELECT 1 FROM audit_log checked WHERE checked.request_id=r.request_id
                    AND checked.action='console.command.preview_dispatched'
                    AND checked.after->>'agent_id'=a.agent_id
                    AND checked.after->>'owner_epoch'=a.owner_epoch::text))
                AND NOT (r.operation LIKE 'sanction.%' AND EXISTS (
                    SELECT 1 FROM admin_control_command_intents i WHERE i.dispatched=r.request_id
                ))
                AND (r.risk_class NOT IN ('R3','R4') OR EXISTS (SELECT 1 FROM audit_log e
                    WHERE e.request_id=r.request_id AND e.action='admin.control.evidence.attached'))
                AND (r.operation NOT IN ('admin.agent.list','analytics.catalog') OR (
                    r.operation=ANY($4) AND EXISTS (
                        SELECT 1 FROM audit_log admission
                        WHERE admission.request_id=r.request_id AND admission.actor=r.actor
                          AND admission.action='console.query.admitted' AND admission.target=a.agent_id
                          AND admission.after->>'owner_epoch'=a.owner_epoch::text)))
                AND a.advertised_operations @> jsonb_build_array(jsonb_build_object(
                    'operation',r.operation,'operation_version',r.operation_version,'kind',r.kind))
                AND (
                    (r.kind='query' AND (r.operation=ANY($4) OR (
                         r.operation='player.search' AND cardinality(a.served_worlds)>0
                         AND EXISTS (SELECT 1 FROM audit_log admission
                             WHERE admission.request_id=r.request_id AND admission.actor=r.actor
                             AND admission.action='console.query.admitted' AND admission.target=a.agent_id
                             AND admission.after->>'owner_epoch'=a.owner_epoch::text)))
                     AND r.target->>'world_id' IS NULL AND r.target->>'node_id' IS NULL
                     AND r.target->>'character_id' IS NULL AND r.target->>'account_ref' IS NULL
                     AND NOT EXISTS (SELECT 1 FROM audit_log admission
                         WHERE admission.request_id=r.request_id AND admission.actor=r.actor
                         AND admission.action='console.query.admitted' AND admission.target<>a.agent_id))
                    OR (
                        NOT (r.kind='query' AND r.operation=ANY($4))
                        AND (r.kind<>'query' OR r.operation IN ('node.get', 'node.list') OR NOT (r.operation=ANY($5))
                             OR cardinality(a.served_worlds)>0)
                        AND (r.target->>'world_id' IS NOT NULL OR r.target->>'node_id' IS NOT NULL)
                    )
                    OR (
                        r.operation IN ('ops.alerts.ack','ops.alerts.list')
                        AND r.target->>'world_id' IS NULL AND r.target->>'node_id' IS NULL
                        AND r.target->>'character_id' IS NULL AND r.target->>'account_ref' IS NULL
                        AND EXISTS (SELECT 1 FROM audit_log routed WHERE routed.request_id=r.request_id
                            AND routed.actor=r.actor AND routed.target=a.agent_id
                            AND routed.after->>'owner_epoch'=a.owner_epoch::text
                            AND (routed.action='admin.control.phase2.routed'
                                OR (r.operation='ops.alerts.list' AND routed.action='console.query.admitted')))
                        AND ($14 IS NOT NULL OR NOT EXISTS (SELECT 1 FROM admin_control_agents other
                            WHERE other.agent_id<>a.agent_id
                              AND other.last_seen_at BETWEEN clock_timestamp()-interval '30 seconds' AND clock_timestamp()
                              AND other.advertised_operations @> jsonb_build_array(jsonb_build_object(
                                'operation',r.operation,'operation_version',r.operation_version,'kind',r.kind))
                              AND NOT EXISTS (SELECT 1 FROM admin_control_agents newer
                                WHERE newer.agent_id<>other.agent_id AND newer.owner_epoch>=other.owner_epoch
                                  AND (newer.served_worlds && other.served_worlds
                                    OR newer.served_nodes && other.served_nodes))))
                    )
                )
                AND (r.operation<>'ops.alerts.ack' OR NOT EXISTS (
                    SELECT 1 FROM audit_log routed WHERE routed.request_id=r.request_id
                      AND routed.action='admin.control.phase2.routed'
                      AND (routed.target<>a.agent_id OR routed.after->>'owner_epoch'<>a.owner_epoch::text)
                ))
                AND ((r.target->>'world_id') IS NULL OR r.target->>'world_id'=ANY(a.served_worlds))
                AND ((r.target->>'node_id') IS NULL OR r.target->>'node_id'=ANY(a.served_nodes)
                    OR (cardinality(a.served_nodes)=0 AND r.target->>'world_id' IS NOT NULL))
                AND ($14 IS NOT NULL OR NOT EXISTS (SELECT 1 FROM admin_control_agents other
                    WHERE other.agent_id<>a.agent_id AND other.owner_epoch>=a.owner_epoch
                    AND (r.target->>'world_id'=ANY(other.served_worlds)
                         OR r.target->>'node_id'=ANY(other.served_nodes)
                         OR ($6 IS NOT NULL AND
                             (a.served_worlds && other.served_worlds OR a.served_nodes && other.served_nodes))
                         OR (r.operation='player.search' AND r.target->>'world_id' IS NULL
                             AND a.served_worlds && other.served_worlds))))
                AND ($14 IS NULL OR EXISTS (
                    SELECT 1 FROM admin_control_route_owners owner
                    WHERE owner.environment=$14 AND owner.agent_id=$1 AND owner.owner_epoch=$2
                      AND (
                        (owner.route='world/' || (r.target->>'world_id')
                         AND (r.target->>'node_id' IS NULL OR EXISTS (
                            SELECT 1 FROM admin_control_node_worlds n
                            WHERE n.environment=$14 AND n.node_id=r.target->>'node_id'
                              AND n.world_id::text=r.target->>'world_id')))
                        OR (owner.route='global'
                            AND (r.operation=ANY($4) OR r.operation IN ('ops.alerts.ack','ops.alerts.list'))
                            AND r.target->>'world_id' IS NULL AND r.target->>'node_id' IS NULL
                            AND r.target->>'character_id' IS NULL AND r.target->>'account_ref' IS NULL)
                      )
                ))";
        let order = "ORDER BY r.issued_at,r.request_id LIMIT $3";
        let discovered = format!(
            "{select} AND ($15::timestamptz IS NULL OR (r.issued_at,r.request_id)>($15,$16::uuid))
             {order}"
        );
        let request_filter = if dispatch_state.is_some() {
            "AND r.request_id=$15"
        } else {
            ""
        };
        let locked = format!("{select} {request_filter} {order} FOR UPDATE OF r SKIP LOCKED");
        let select_page = |statement| {
            sqlx::query_as::<_, Request>(sqlx::AssertSqlSafe(statement))
                .bind(agent)
                .bind(epoch)
                .bind(i64::from(limit))
                .bind(&global_reads)
                .bind(&reads)
                .bind(scope.as_ref().map(|_| reads.as_slice()))
                .bind(scope.as_ref().map(|scope| scope.worlds))
                .bind(scope.as_ref().map(|scope| scope.nodes))
                .bind(scope.as_ref().map(|scope| scope.validity.not_before))
                .bind(scope.as_ref().map(|scope| scope.validity.not_after))
                .bind(&self.phase2.operations)
                .bind(self.phase2.versions())
                .bind(&eligible_schedules)
                .bind(dispatch_state.as_ref().map(|state| &state.environment))
        };
        let requests = if dispatch_state.is_some() {
            // Discover candidates without row locks. Bare issuance and negotiated
            // delivery both take the request advisory lock before the row lock.
            let mut claimed = Vec::new();
            let mut cursor = None;
            let mut previous_id = None;
            while claimed.len() < limit as usize {
                let candidates = select_page(discovered.as_str())
                    .bind(cursor)
                    .bind(previous_id)
                    .fetch_all(&mut *tx)
                    .await?;
                let Some(last) = candidates.last() else {
                    break;
                };
                cursor = Some(last.issued_at);
                previous_id = Some(last.request_id);
                let last_page = candidates.len() < limit as usize;
                for candidate in candidates {
                    if !dispatch::try_lock_request(&mut tx, candidate.request_id).await? {
                        continue;
                    }
                    // Recheck eligibility in the row-locking query after acquiring the advisory lock.
                    let request = select_page(locked.as_str())
                        .bind(candidate.request_id)
                        .fetch_optional(&mut *tx)
                        .await?;
                    if let Some(request) = request {
                        claimed.push(request);
                        if claimed.len() == limit as usize {
                            break;
                        }
                    }
                }
                if last_page {
                    break;
                }
            }
            claimed
        } else {
            select_page(locked.as_str()).fetch_all(&mut *tx).await?
        };
        let mut eligible = Vec::with_capacity(requests.len());
        let mut pending = std::collections::HashMap::new();
        let mut response_bytes = 2;
        for request in requests {
            if !scheduled_delivery_authorized(&mut tx, &request).await? {
                sqlx::query("UPDATE admin_control_requests SET status='cancelled',updated_at=clock_timestamp() WHERE request_id=$1")
                    .bind(request.request_id).execute(&mut *tx).await?;
                sqlx::query("UPDATE admin_control_scheduled_commands
                    SET state='needs-reconfirmation',issue='commands-schedule-scope' WHERE intent_id=$1")
                    .bind(request.request_id).execute(&mut *tx).await?;
                audit(
                    &mut tx,
                    request.request_id,
                    None,
                    Some(Status::Queued),
                    Status::Cancelled,
                    None,
                )
                .await?;
                continue;
            }
            if let Some(state) = &dispatch_state {
                let item =
                    dispatch::PendingDispatch::prepare(&mut tx, state, &request, agent, epoch)
                        .await?;
                let size = item.item.len() + usize::from(!pending.is_empty());
                if response_bytes + size > 1024 * 1024 {
                    break;
                }
                response_bytes += size;
                pending.insert(request.request_id, item);
            }
            eligible.push(request.request_id);
        }
        let delivered: Vec<Request> = sqlx::query_as(
            "WITH delivered AS (
                UPDATE admin_control_requests SET status='delivered',agent_id=$2,
                    delivered_at=clock_timestamp(),updated_at=clock_timestamp()
                WHERE request_id=ANY($1) AND expires_at>clock_timestamp()
                  AND NOT EXISTS (SELECT 1 FROM admin_control_scheduled_commands s
                      WHERE s.intent_id=admin_control_requests.request_id
                        AND s.approval_expires_at<=clock_timestamp())
                  AND ($3::bigint IS NULL OR floor(extract(epoch FROM clock_timestamp()))<$3)
                RETURNING *
             )
             SELECT * FROM delivered ORDER BY issued_at,request_id",
        )
        .bind(&eligible)
        .bind(agent)
        .bind(
            scope
                .as_ref()
                .filter(|_| dispatch_state.is_none())
                .map(|scope| scope.validity.not_after),
        )
        .fetch_all(&mut *tx)
        .await?;
        // The delivery epoch binds later results to this delivery session.
        let mut items = Vec::new();
        for request in &delivered {
            let delivered_event_id = audit(
                &mut tx,
                request.request_id,
                None,
                Some(Status::Queued),
                Status::Delivered,
                Some(epoch),
            )
            .await?;
            if let Some(state) = &dispatch_state {
                let item = pending
                    .remove(&request.request_id)
                    .ok_or(Error::DispatchForbidden)?;
                items.push(
                    item.insert(&mut tx, state, request, agent, epoch, delivered_event_id)
                        .await?,
                );
            }
        }
        if let (Some((registry, true)), Some(_)) = (negotiation, &dispatch_state) {
            dispatch::session(&mut tx, registry, agent, epoch, true).await?;
        }
        tx.commit().await?;
        Ok((delivered, items))
    }

    fn validate_result(&self, input: &NewResult, epoch: i64) -> Result<(), Error> {
        self.enabled()?;
        if input.request_id.is_nil()
            || !bounded(&input.agent_id, 128)
            || epoch <= 0
            || !input.payload.is_object()
            || input.payload.to_string().len() > 1048576
            || input
                .game_ledger_id
                .as_ref()
                .is_some_and(|id| !bounded(id, 256))
            || input
                .error_code
                .as_ref()
                .is_some_and(|code| !valid_error(code))
            || matches!(input.status, Status::Queued | Status::Delivered)
        {
            return Err(Error::InvalidInput);
        }
        Ok(())
    }

    pub async fn record_result(&self, input: &NewResult, epoch: i64) -> Result<ResultRow, Error> {
        self.validate_result(input, epoch)?;
        let mut tx = self.pool.begin().await?;
        crate::rbac::mutation_budget(&mut tx).await?;
        let result = self.record_result_in(&mut tx, input, epoch).await?;
        tx.commit().await?;
        Ok(result)
    }

    pub(crate) async fn record_result_in(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        input: &NewResult,
        epoch: i64,
    ) -> Result<ResultRow, Error> {
        self.record_result_in_mode(tx, input, epoch, false).await
    }

    pub(super) async fn record_result_in_mode(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        input: &NewResult,
        epoch: i64,
        negotiated: bool,
    ) -> Result<ResultRow, Error> {
        self.validate_result(input, epoch)?;
        ownership_lock(tx, true).await?;
        let request: Request =
            sqlx::query_as("SELECT * FROM admin_control_requests WHERE request_id=$1 FOR UPDATE")
                .bind(input.request_id)
                .fetch_optional(&mut **tx)
                .await?
                .ok_or(Error::NotFound)?;
        if request.agent_id.as_deref() != Some(&input.agent_id) {
            return Err(Error::Unavailable);
        }
        let owns: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM admin_control_agents a
            WHERE a.agent_id=$1 AND a.owner_epoch=$2
            AND ($3::text IS NULL OR $3=ANY(a.served_worlds))
            AND ($4::text IS NULL OR $4=ANY(a.served_nodes)
                OR (cardinality(a.served_nodes)=0 AND $3::text IS NOT NULL))
            AND ($5 OR NOT EXISTS (SELECT 1 FROM admin_control_agents other WHERE other.agent_id<>a.agent_id
                AND other.owner_epoch>=a.owner_epoch
                AND ($3::text=ANY(other.served_worlds) OR $4::text=ANY(other.served_nodes)))))")
            .bind(&input.agent_id).bind(epoch).bind(&request.target.world_id).bind(&request.target.node_id)
            .bind(negotiated)
            .fetch_one(&mut **tx).await?;
        if !owns {
            return Err(Error::Unavailable);
        }
        let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut **tx)
            .await?;
        let retry = sqlx::query_as(
            "SELECT * FROM admin_control_results WHERE request_id=$1 AND agent_id=$2
             AND status=$3 AND payload=$4 AND game_ledger_id IS NOT DISTINCT FROM $5
             AND error_code IS NOT DISTINCT FROM $6",
        )
        .bind(input.request_id)
        .bind(&input.agent_id)
        .bind(input.status)
        .bind(&input.payload)
        .bind(&input.game_ledger_id)
        .bind(&input.error_code)
        .fetch_optional(&mut **tx)
        .await?;
        if phase2_signed(tx, request.request_id).await? {
            if !negotiated && delivery_epoch(tx, &input.agent_id, input.request_id).await? != epoch
            {
                return Err(Error::Unavailable);
            }
            let receipt: signer::ResultEnvelope =
                serde_json::from_value(input.payload.clone()).map_err(|_| Error::InvalidInput)?;
            if receipt.agent_id != input.agent_id
                || Status::from(receipt.status) != input.status
                || receipt.game_ledger_id != input.game_ledger_id
                || receipt.error.as_ref().map(|error| &error.code) != input.error_code.as_ref()
            {
                return Err(Error::InvalidInput);
            }
            if !valid_phase2_receipt(tx, &request, &receipt, &input.payload, now, retry.is_some())
                .await?
            {
                return Err(Error::InvalidInput);
            }
        }
        if let Some(previous) = retry {
            return Ok(previous);
        }
        let mut reconcile = (request.status == Status::Expired
            && request.delivered_at.is_some()
            && input.status == Status::Expired)
            || completed_before_expiry(&request, input, now);
        if reconcile && request.status == Status::Expired {
            // An agent's terminal expiry is authoritative. Only a local timeout,
            // with no prior terminal agent result, is ambiguous.
            let terminal: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM admin_control_results WHERE request_id=$1 AND status IN ('succeeded','failed','rejected','expired','cancelled'))")
                .bind(request.request_id).fetch_one(&mut **tx).await?;
            reconcile = !terminal;
        }
        if request.status == Status::Delivered
            && request.expires_at <= now
            && input.status != Status::Expired
            && !reconcile
        {
            return Err(Error::IllegalTransition);
        }
        if !request.status.permits(input.status) && !reconcile {
            return Err(Error::IllegalTransition);
        }
        Self::write_result(tx, &request, input, epoch).await
    }

    /// Persist a result after the caller has validated its provenance and
    /// serialized the transition against competing publishers.
    pub(super) async fn write_result(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        request: &Request,
        input: &NewResult,
        epoch: i64,
    ) -> Result<ResultRow, Error> {
        // A replayed historical receipt comes here without `validate_result`.
        if input
            .error_code
            .as_ref()
            .is_some_and(|code| !valid_error(code))
        {
            return Err(Error::InvalidInput);
        }
        let result = sqlx::query_as("INSERT INTO admin_control_results
            (request_id,agent_id,game_ledger_id,error_code,status,payload,received_at) VALUES ($1,$2,$3,$4,$5,$6,clock_timestamp()) RETURNING *")
            .bind(input.request_id).bind(&input.agent_id).bind(&input.game_ledger_id)
            .bind(&input.error_code).bind(input.status).bind(&input.payload).fetch_one(&mut **tx).await?;
        sqlx::query(
            "UPDATE admin_control_requests SET status=$2,updated_at=clock_timestamp() WHERE request_id=$1",
        )
        .bind(input.request_id)
        .bind(input.status)
        .execute(&mut **tx)
        .await?;
        audit(
            tx,
            input.request_id,
            None,
            Some(request.status),
            input.status,
            Some(epoch),
        )
        .await?;
        Ok(result)
    }

    /// Accepted work is agent-owned. Only undelivered or unacknowledged requests
    /// expire locally; neither class is ever automatically re-enqueued. A
    /// delivered timeout retains its delivery identity and may be reconciled
    /// by verified evidence of completion inside the original execution window.
    /// Each invocation handles at most 100 rows; later worker runs drain the backlog.
    pub async fn expire_due(&self) -> Result<u64, Error> {
        self.enabled()?;
        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query(
            "SELECT request_id,status FROM admin_control_requests
            WHERE status IN ('queued','delivered') AND expires_at<=clock_timestamp()
            ORDER BY expires_at,request_id LIMIT 100 FOR UPDATE SKIP LOCKED",
        )
        .fetch_all(&mut *tx)
        .await?;
        for row in &rows {
            let id: Uuid = row.try_get("request_id")?;
            let status: Status = row.try_get("status")?;
            sqlx::query("UPDATE admin_control_requests SET status='expired',updated_at=clock_timestamp() WHERE request_id=$1")
                .bind(id).execute(&mut *tx).await?;
            audit(&mut tx, id, None, Some(status), Status::Expired, None).await?;
        }
        tx.commit().await?;
        Ok(rows.len() as u64)
    }

    pub async fn get(&self, id: Uuid) -> Result<Option<Request>, Error> {
        self.enabled()?;
        if id.is_nil() {
            return Err(Error::InvalidInput);
        }
        Ok(
            sqlx::query_as("SELECT * FROM admin_control_requests WHERE request_id=$1")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?,
        )
    }
    pub async fn list(&self, filter: &Filter, limit: u32) -> Result<Vec<Request>, Error> {
        self.enabled()?;
        if !(1..=100).contains(&limit)
            || filter.actor.is_some_and(|id| id.is_nil())
            || filter.operation.as_ref().is_some_and(|s| !bounded(s, 128))
        {
            return Err(Error::InvalidInput);
        }
        Ok(sqlx::query_as(
            "SELECT * FROM admin_control_requests WHERE ($1::uuid IS NULL OR actor=$1)
            AND ($2::text IS NULL OR operation=$2) AND ($3::text IS NULL OR status=$3)
            AND ($4::timestamptz IS NULL OR (created_at,request_id)<($4,$5))
            ORDER BY created_at DESC,request_id DESC LIMIT $6",
        )
        .bind(filter.actor)
        .bind(&filter.operation)
        .bind(filter.status)
        .bind(filter.before.map(|v| v.0))
        .bind(filter.before.map(|v| v.1))
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?)
    }
    pub async fn results(&self, id: Uuid, limit: u32) -> Result<Vec<ResultRow>, Error> {
        self.results_in(&self.pool, id, limit).await
    }
    pub(crate) async fn results_in<'e>(
        &self,
        executor: impl sqlx::PgExecutor<'e>,
        id: Uuid,
        limit: u32,
    ) -> Result<Vec<ResultRow>, Error> {
        self.enabled()?;
        if id.is_nil() || !(1..=100).contains(&limit) {
            return Err(Error::InvalidInput);
        }
        Ok(sqlx::query_as(
            "SELECT * FROM admin_control_results WHERE request_id=$1
            ORDER BY received_at DESC,result_id DESC LIMIT $2",
        )
        .bind(id)
        .bind(i64::from(limit))
        .fetch_all(executor)
        .await?)
    }
    /// An untargeted console view requires one live agent across all scopes.
    pub(crate) async fn sole_live_query_agent(
        &self,
        conn: &mut sqlx::PgConnection,
        operation: &str,
    ) -> Result<Option<Agent>, Error> {
        self.enabled()?;
        let agents: Vec<Agent> = sqlx::query_as(
            "SELECT *, true AS connected FROM admin_control_agents
             WHERE last_seen_at>clock_timestamp()-interval '30 seconds'
                 AND last_seen_at<=clock_timestamp() LIMIT 2",
        )
        .fetch_all(conn)
        .await?;
        Ok(match agents.as_slice() {
            [agent]
                if agent.advertised_operations.iter().any(|op| {
                    op.operation == operation && op.operation_version == 1 && op.kind == Kind::Query
                }) =>
            {
                Some(agent.clone())
            }
            _ => None,
        })
    }

    pub(crate) async fn current_channel_agents<'e>(
        &self,
        executor: impl sqlx::PgExecutor<'e>,
    ) -> Result<Vec<Agent>, Error> {
        self.enabled()?;
        Ok(sqlx::query_as(
            "SELECT a.*, true AS connected FROM admin_control_agents a
             WHERE a.last_seen_at > clock_timestamp()-interval '30 seconds'
               AND a.last_seen_at <= clock_timestamp()
               AND NOT EXISTS (SELECT 1 FROM admin_control_agents b
                  WHERE b.agent_id<>a.agent_id AND b.owner_epoch>=a.owner_epoch
                    AND (a.served_worlds && b.served_worlds OR a.served_nodes && b.served_nodes))
             ORDER BY a.agent_id",
        )
        .fetch_all(executor)
        .await?)
    }

    pub async fn agents(&self) -> Result<Vec<Agent>, Error> {
        self.agents_in(&self.pool).await
    }

    pub(crate) async fn agents_in<'e>(
        &self,
        executor: impl sqlx::PgExecutor<'e>,
    ) -> Result<Vec<Agent>, Error> {
        self.enabled()?;
        Ok(sqlx::query_as("SELECT *, (last_seen_at>clock_timestamp()-interval '30 seconds' AND last_seen_at<=clock_timestamp()) AS connected
            FROM admin_control_agents ORDER BY agent_id LIMIT 1024").fetch_all(executor).await?)
    }
}

pub(super) fn fresh_phase2_authorization(
    risk: signer::RiskClass,
    actor: &signer::Actor,
    approvals: &[Approval],
    now: OffsetDateTime,
) -> bool {
    let recent = |at, max_age| at <= now && now - at < max_age;
    (risk < signer::RiskClass::R3
        || actor
            .step_up_at
            .as_deref()
            .and_then(|stamp| OffsetDateTime::parse(stamp, &Rfc3339).ok())
            .is_some_and(|at| recent(at, Duration::minutes(5))))
        && approvals
            .iter()
            .all(|approval| recent(approval.approved_at, Duration::minutes(30)))
}

async fn scheduled_delivery_authorized(
    tx: &mut sqlx::PgConnection,
    request: &Request,
) -> Result<bool, Error> {
    if request.kind != Kind::Command || request.dry_run {
        return Ok(true);
    }
    let schedule: Option<Option<Uuid>> = sqlx::query_scalar(
        "SELECT (approval->>'approver')::uuid FROM admin_control_scheduled_commands WHERE intent_id=$1",
    ).bind(request.request_id).fetch_optional(&mut *tx).await?;
    let approver = match schedule {
        None => return Ok(true),
        Some(Some(approver)) if approver != request.actor => approver,
        _ => return Ok(false),
    };
    let op = catalog::phase2_operation(&request.operation).ok_or(Error::InvalidInput)?;
    for account in [request.actor, approver] {
        let active: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM accounts WHERE id=$1 AND status='active' AND email_verified_at IS NOT NULL)",
        ).bind(account).fetch_one(&mut *tx).await?;
        if !active {
            return Ok(false);
        }
        for permission in super::commands::required_permissions(op)? {
            match crate::rbac::Authorizer::<crate::web::PortalIdentity>::check_permission(
                tx, account, permission,
            )
            .await
            {
                Ok(()) => (),
                Err(crate::rbac::Error::Denied) => return Ok(false),
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(true)
}

fn bounded(s: &str, max: usize) -> bool {
    !s.trim().is_empty() && s.len() <= max && !s.chars().any(char::is_control)
}
/// Game ended nothing yet and reconciles later: this never settles a request.
const TERMINATION_UNCONFIRMED: &str = "SESSION_TERMINATION_UNCONFIRMED";
/// A transport code, or a domain refusal that the pinned result contract names.
fn valid_error(s: &str) -> bool {
    (s != TERMINATION_UNCONFIRMED && result_schema::known_error(s))
        || s.strip_prefix("ADM_").is_some_and(|tail| {
            !tail.is_empty()
                && tail.len() <= 100
                && tail
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        })
}
fn normalized_reason(reason: &Value) -> Value {
    let mut normalized = reason.clone();
    // Older requests can omit the optional ticket reference.
    if let Some(fields) = normalized.as_object_mut()
        && fields.get("ticket_ref").is_some_and(Value::is_null)
    {
        fields.remove("ticket_ref");
    }
    normalized
}

fn validate_request(input: &NewRequest) -> Result<(), Error> {
    let unscoped_read = input.kind == Kind::Query
        && (super::catalog::global_read(&input.operation)
            || (input.operation == "ops.alerts.list"
                && input.operation_version == 1
                && input.target.character_id.is_none()
                && input.target.account_ref.is_none())
            || (input.operation == "player.search"
                && input.operation_version == 1
                && input.target.character_id.is_none()
                && input.target.account_ref.is_none()));
    if input.request_id.get_version_num() != 7
        || input.admin_operation_id.get_version_num() != 7
        || input.actor.is_nil()
        || !bounded(&input.operation, 128)
        || input.operation_version <= 0
        || (input.kind == Kind::Query && input.admin_operation_id != input.request_id)
        || !input.target.valid()
        || (!unscoped_read
            && !catalog::global_alerts(&input.operation, &input.target)
            && input.target.world_id.is_none()
            && input.target.node_id.is_none())
        || (input.kind == Kind::Query
            && !super::catalog::valid_read_target(&input.operation, &input.target))
        || (catalog::AGENT_CATALOG_READS.contains(&input.operation.as_str())
            && (input.kind != Kind::Query
                || input.operation_version != 1
                || input.risk_class != RiskClass::R0
                || input.dry_run
                || input.target != Target::default()
                || !result_schema::valid_phase2_params(&input.operation, &input.params)))
        || !input.params.is_object()
        || input.params.to_string().len() > dispatch::MAX_REQUEST
        || input.params_digest.len() != 32
        || !input.reason.is_object()
        || input.reason.to_string().len() > 16384
        || input.approvals.len() > 32
        || input.expires_at <= input.issued_at
        || input.expires_at - input.issued_at > Duration::minutes(5)
        || input.nonce.len() != 16
        || !bounded(&input.signer_key_id, 128)
        || input.canonical_envelope.is_empty()
        || input.canonical_envelope.len() > 1048576
        || input.signature.len() != 64
    {
        return Err(Error::InvalidInput);
    }
    for (i, approval) in input.approvals.iter().enumerate() {
        if approval.approver == input.actor {
            return Err(Error::SelfApproval);
        }
        if approval.approval_id.get_version_num() != 7
            || approval.approver.is_nil()
            || approval.preview_digest.len() != 32
            || approval.approved_at > input.issued_at
            || input.approvals[..i]
                .iter()
                .any(|a| a.approver == approval.approver || a.approval_id == approval.approval_id)
        {
            return Err(Error::InvalidInput);
        }
    }
    Ok(())
}
async fn audit(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
    actor: Option<Uuid>,
    before: Option<Status>,
    after: Status,
    owner_epoch: Option<i64>,
) -> Result<Uuid, Error> {
    let mut state = serde_json::json!({"status":after.as_str()});
    if let Some(epoch) = owner_epoch {
        state["owner_epoch"] = epoch.into();
    }
    Ok(sqlx::query_scalar(
        "INSERT INTO audit_log (actor,action,target,before,after,request_id)
        VALUES ($1,'admin.control.transition',$2,$3,$4,$5) RETURNING id",
    )
    .bind(actor)
    .bind(id.to_string())
    .bind(serde_json::json!({"status":before.map(Status::as_str)}))
    .bind(state)
    .bind(id)
    .fetch_one(&mut **tx)
    .await?)
}

/// Expire pending work and prune evidence without outbound I/O.
#[derive(Debug)]
pub struct ExpiryJob(pub Store);
impl oteryn_db::outbox::Cleanup for ExpiryJob {
    fn clean(&self) -> oteryn_db::outbox::CleanupFuture<'_> {
        Box::pin(async move {
            while super::retention::purge_authorizations(&self.0.pool)
                .await
                .map_err(|e| e.to_string())?
                == 1000
            {
                tokio::task::yield_now().await;
            }
            if self.0.enabled().is_ok() {
                self.0.expire_due().await.map_err(|e| e.to_string())?;
            }
            super::retention::purge(&self.0.pool)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

// Scope changes serialize with claims/results; shared locks still allow parallel
// channel claims to exercise row-level SKIP LOCKED without blocking each other.
pub(crate) async fn ownership_lock(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    shared: bool,
) -> Result<(), Error> {
    if shared {
        sqlx::query(
            "SELECT pg_advisory_xact_lock_shared(hashtextextended('admin-control-ownership',0))",
        )
        .execute(&mut **tx)
        .await?;
    } else {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('admin-control-ownership',0))")
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

// NewResult is supplied by the trusted signature-verifying ingress. A local
// delivery timeout is not evidence that the original operation did not finish.
// Reconcile only final evidence for that same operation, completed during its
// execution window; this never dispatches or authorizes further execution.
fn completed_before_expiry(request: &Request, input: &NewResult, now: OffsetDateTime) -> bool {
    if !matches!(request.status, Status::Delivered | Status::Expired)
        || request.delivered_at.is_none()
        || !matches!(
            input.status,
            Status::Succeeded | Status::Failed | Status::Rejected | Status::Cancelled
        )
    {
        return false;
    }
    let Ok(envelope) =
        serde_json::from_value::<super::signer::ResultEnvelope>(input.payload.clone())
    else {
        return false;
    };
    let Some(completed) = envelope.completed_at.as_deref().and_then(|value| {
        OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339).ok()
    }) else {
        return false;
    };
    envelope.request_id == request.request_id
        && envelope.admin_operation_id == request.admin_operation_id
        && envelope.agent_id == input.agent_id
        && serde_json::to_value(envelope.status).ok() == serde_json::to_value(input.status).ok()
        && envelope.game_ledger_id == input.game_ledger_id
        && envelope.error.as_ref().map(|error| &error.code) == input.error_code.as_ref()
        && !envelope.signature.is_empty()
        && (completed >= request.issued_at
            || (super::result_schema::qualified_read(request)
                && super::result_schema::completed_after_issuance(request, completed)))
        && completed < request.expires_at
        && completed <= now
}

#[cfg(test)]
#[path = "store_late_tests.rs"]
mod late_tests;

/// The owner epoch recorded when this agent claimed the request. Only that
/// delivery session may report on it; a later epoch, even of the same agent,
/// or a request it never claimed is superseded.
pub(super) async fn delivery_epoch(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    agent: &str,
    id: Uuid,
) -> Result<i64, Error> {
    let epochs: Vec<i64> = sqlx::query_scalar("SELECT (t.after->>'owner_epoch')::bigint FROM admin_control_requests r JOIN audit_log t ON t.request_id=r.request_id AND t.action='admin.control.transition' AND t.after->>'status'='delivered' AND t.after ? 'owner_epoch' WHERE r.request_id=$1 AND r.agent_id=$2 LIMIT 2")
        .bind(id).bind(agent).fetch_all(&mut **tx).await?;
    match epochs.as_slice() {
        [epoch] => Ok(*epoch),
        _ => Err(Error::Unavailable),
    }
}

pub(super) async fn valid_phase2_receipt(
    connection: &mut sqlx::PgConnection,
    request: &Request,
    receipt: &signer::ResultEnvelope,
    payload: &Value,
    now: OffsetDateTime,
    retry: bool,
) -> Result<bool, sqlx::Error> {
    if retry
        && request.status == Status::Succeeded
        && request.kind == Kind::Command
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM admin_control_results WHERE request_id=$1
             AND agent_id=$2 AND status IN ('accepted','in_progress'))",
        )
        .bind(request.request_id)
        .bind(&receipt.agent_id)
        .fetch_one(connection)
        .await?
    {
        let mut qualification = request.clone();
        qualification.status = Status::Accepted;
        return Ok(result_schema::valid_operation_receipt(
            &qualification,
            receipt,
            payload,
            now,
        ));
    }
    Ok(result_schema::valid_operation_receipt(
        request, receipt, payload, now,
    ))
}

pub(super) async fn phase2_signed(
    connection: &mut sqlx::PgConnection,
    id: Uuid,
) -> Result<bool, Error> {
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM audit_log WHERE request_id=$1 AND action='admin.control.phase2.signed')")
        .bind(id).fetch_one(connection).await?)
}

#[cfg(test)]
#[test]
fn adm2_phase2_signing_bounds_step_up_and_approval_age() -> Result<(), Box<dyn std::error::Error>> {
    let now = OffsetDateTime::parse("2026-11-05T12:00:00Z", &Rfc3339)?;
    let fixture: Value = serde_json::from_str(include_str!(
        "fixtures/admin-control-v1/vectors/phase-2/world.restart-valid.json"
    ))?;
    let mut actor: signer::Actor = serde_json::from_value(fixture["request"]["actor"].clone())?;
    let mut approval = Approval {
        approval_id: Uuid::now_v7(),
        approver: Uuid::now_v7(),
        approved_at: now,
        preview_digest: vec![0; 32],
        decision: Decision::Approved,
    };
    actor.step_up_at = Some((now - Duration::seconds(299)).format(&Rfc3339)?);
    assert!(fresh_phase2_authorization(
        signer::RiskClass::R3,
        &actor,
        std::slice::from_ref(&approval),
        now,
    ));
    assert!(!fresh_phase2_authorization(
        signer::RiskClass::R3,
        &actor,
        &[],
        now + Duration::seconds(1),
    ));
    approval.approved_at = now - Duration::minutes(30);
    assert!(!fresh_phase2_authorization(
        signer::RiskClass::R2,
        &actor,
        &[approval],
        now,
    ));
    Ok(())
}
