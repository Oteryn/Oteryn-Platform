//! Read-only console adapters. Implementations consume verified Platform channel state;
//! they must never open a connection to Game or infer grants from role names.
use super::stored::SnapshotScope;
use crate::rbac::{CheckContext, Permission};
use askama::Template;
use axum::{
    Extension, Router,
    extract::{Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Deserialize;
use sqlx::PgPool;
use std::{future::Future, sync::Arc};

#[derive(Debug, Clone, Copy, Default)]
pub struct Flags {
    pub console: bool,
}
#[derive(Debug, Clone)]
pub enum Error {
    Denied,
    BadInput,
    Conflict,
    Retryable(uuid::Uuid, super::QueryStatus, String),
    SanctionsUnavailable,
    /// The query is queued or running in Game; no verified result exists yet.
    Waiting,
    Unavailable,
    Read(super::GameReadError, &'static str),
}
impl Error {
    fn from_query(error: super::Error, lang: &'static str) -> Self {
        match error {
            super::Error::Read(error) => Self::Read(error, lang),
            super::Error::RetryConflict => Self::Conflict,
            super::Error::Waiting => Self::Waiting,
            super::Error::Retryable(request, status, world) => {
                Self::Retryable(request, status, world)
            }
            _ => Self::Unavailable,
        }
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        match self {
            Self::Denied => StatusCode::FORBIDDEN,
            Self::BadInput => StatusCode::BAD_REQUEST,
            Self::Conflict => StatusCode::CONFLICT,
            Self::Unavailable
            | Self::SanctionsUnavailable
            | Self::Waiting
            | Self::Retryable(..) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Read(error, lang) => {
                return super::locale::error_page(lang, error.status(), tr(lang, error.key()));
            }
        }
        .into_response()
    }
}
impl From<sqlx::Error> for Error {
    fn from(_: sqlx::Error) -> Self {
        Self::Unavailable
    }
}

/// Safe, public metadata only. There is deliberately no key-material field.
#[derive(Debug, Clone)]
pub struct SignerStatus {
    pub key_id: String,
    pub valid_from: String,
    pub valid_until: String,
}
#[derive(Debug, Clone)]
pub struct AgentStatus {
    pub agent_id: String,
    pub operations: Vec<String>,
    pub observed_at: String,
    pub result_authority: bool,
    pub lost: bool,
}
#[derive(Debug, Clone, Default)]
pub struct AccessSnapshot {
    pub signers: Option<Vec<SignerStatus>>,
    pub agents: Option<Vec<AgentStatus>>,
}
#[derive(Debug, Clone)]
pub struct Policy {
    pub operation: String,
    pub minimum_risk: String,
    pub permission: String,
}

#[derive(Debug, Clone)]
pub struct PolicySnapshot {
    pub observed_at: String,
    pub rows: Vec<Policy>,
}

fn contact_lost(
    last_contact: time::OffsetDateTime,
    now: time::OffsetDateTime,
    threshold: u32,
) -> bool {
    last_contact > now || now - last_contact >= time::Duration::seconds(i64::from(threshold))
}

/// Trusted bridge to the channel, permission and approval services.
/// Every call rechecks current authoritative permissions. `advertised` is true only
/// for a unique owning agent, live heartbeat/poll <30s, and operation version 1.
/// Results must be verified, correlated to this actor/input, unexpired and bounded.
/// None means unavailable, never an empty successful response. `Error::Waiting`
/// means the query was admitted and Game has not answered it yet. No raw result JSON
/// or unfiltered free-text secrets may be passed to these presentation types.
pub trait Backend: Clone + Send + Sync + 'static {
    /// The configured adapter can present request-bound approval reviews.
    fn approval_review(&self) -> bool {
        false
    }

    fn for_session(&self, _: oteryn_web::session::BrowserSession) -> Self {
        self.clone()
    }
    fn for_navigation(
        &self,
        session: oteryn_web::session::BrowserSession,
        headers: &axum::http::HeaderMap,
    ) -> Self {
        if super::trusted_navigation(headers)
            && !["sec-purpose", "purpose"].iter().any(|name| {
                headers.get_all(*name).iter().any(|value| {
                    value
                        .as_bytes()
                        .split(|byte| !byte.is_ascii_alphanumeric())
                        .any(|token| {
                            token.eq_ignore_ascii_case(b"prefetch")
                                || token.eq_ignore_ascii_case(b"prerender")
                        })
                })
            })
        {
            self.for_session(session)
        } else {
            self.clone()
        }
    }
    fn permitted(
        &self,
        actor: CheckContext,
        permission: &'static str,
    ) -> impl Future<Output = bool> + Send;
    fn advertised(&self, operation: &str) -> impl Future<Output = bool> + Send;
    fn players(
        &self,
        actor: CheckContext,
        input: &super::players::Input,
        operation: &'static str,
    ) -> impl Future<Output = Result<Option<super::players::Snapshot>, Error>> + Send;
    fn retry_player_query(
        &self,
        _: CheckContext,
        _: &super::players::Input,
        _: &'static str,
        _: uuid::Uuid,
    ) -> impl Future<Output = Result<(), Error>> + Send {
        async { Err(Error::Denied) }
    }
    fn ledger(
        &self,
        actor: CheckContext,
        filter: &super::audit::Filter,
    ) -> impl Future<Output = Result<Option<super::audit::LedgerSnapshot>, Error>> + Send;
    fn access(&self) -> impl Future<Output = Result<AccessSnapshot, Error>> + Send;
    fn policy(
        &self,
        actor: CheckContext,
    ) -> impl Future<Output = Result<Option<PolicySnapshot>, Error>> + Send;
    /// Return pending previews qualified for the reviewer and their current target owner.
    fn approvals(
        &self,
        actor: CheckContext,
    ) -> impl Future<Output = Result<Option<Vec<super::approvals::Pending>>, Error>> + Send;
}
#[derive(Debug, Clone, Copy)]
pub struct PendingBackend;
impl Backend for PendingBackend {
    async fn permitted(&self, _: CheckContext, _: &'static str) -> bool {
        false
    }
    async fn advertised(&self, _: &str) -> bool {
        false
    }
    async fn players(
        &self,
        _: CheckContext,
        _: &super::players::Input,
        _: &'static str,
    ) -> Result<Option<super::players::Snapshot>, Error> {
        Ok(None)
    }
    async fn ledger(
        &self,
        _: CheckContext,
        _: &super::audit::Filter,
    ) -> Result<Option<super::audit::LedgerSnapshot>, Error> {
        Ok(None)
    }
    async fn access(&self) -> Result<AccessSnapshot, Error> {
        Ok(AccessSnapshot::default())
    }
    async fn policy(&self, _: CheckContext) -> Result<Option<PolicySnapshot>, Error> {
        Ok(None)
    }
    async fn approvals(
        &self,
        _: CheckContext,
    ) -> Result<Option<Vec<super::approvals::Pending>>, Error> {
        Ok(None)
    }
}
/// Bridge to current RBAC, verified query results and immutable approval evidence.
#[derive(Debug, Clone)]
pub struct StoredMetadata<A> {
    pool: PgPool,
    auth: crate::rbac::Authorizer<A>,
    store: crate::control::Store,
    approval_review: bool,
    channel: Option<super::StoredChannel>,
    character_projection: oteryn_characters::lcfa::Projection,
    session: Option<oteryn_web::session::BrowserSession>,
}
impl<A: crate::rbac::AccountStateReader> StoredMetadata<A> {
    pub fn with_channel(mut self, channel: super::StoredChannel) -> Self {
        self.channel = Some(channel);
        self
    }

    pub fn new(pool: PgPool, flags: Flags, accounts: A, config: crate::control::Config) -> Self {
        Self {
            pool: pool.clone(),
            auth: crate::rbac::Authorizer::new(pool.clone(), accounts).with_game_flags(
                crate::rbac::GamePermissionFlags {
                    enabled: flags.console,
                    deploy: false,
                },
            ),
            character_projection: oteryn_characters::lcfa::Projection::new(
                pool.clone(),
                oteryn_characters::overview::configured_projection(),
                Arc::new(oteryn_characters::overview::Accounts(pool.clone())),
            ),
            store: crate::control::Store::new(pool, config),
            approval_review: config.enabled,
            channel: None,
            session: None,
        }
    }
}
impl<A: crate::rbac::AccountStateReader + Clone + 'static> StoredMetadata<A> {
    async fn player_query(
        &self,
        actor: CheckContext,
        input: &super::players::Input,
        operation: &'static str,
        retry: Option<uuid::Uuid>,
    ) -> Result<Option<super::players::Snapshot>, Error> {
        input.validate()?;
        match operation {
            "player.search" if input.q.is_some() => (),
            "player.character.get" | "player.inventory.get" | "sanction.list"
                if input.character.is_some() => {}
            _ => return Err(Error::BadInput),
        }
        let permission = if operation == "sanction.list" {
            "game.sanction.read"
        } else {
            "game.player.read"
        };
        if !self.permitted(actor, permission).await {
            return Err(Error::Denied);
        }
        let Some(channel) = &self.channel else {
            return Err(Error::Unavailable);
        };
        let params = match operation {
            "player.search" => serde_json::json!({"limit":100,"name_prefix":input.q}),
            "player.inventory.get" | "sanction.list" => serde_json::json!({"limit":100}),
            _ => serde_json::json!({}),
        };
        let lang = language(input.lang.as_deref())?;
        let Some((request_id, observed_at, value)) = channel
            .snapshot(
                actor,
                super::stored::SnapshotAdmission {
                    session: self.session.as_ref(),
                    retry,
                },
                operation,
                permission,
                SnapshotScope::Player(input),
                params,
            )
            .await
            .map_err(|error| Error::from_query(error, lang))?
        else {
            return Ok(None);
        };
        let snapshot = super::projection::snapshot(
            operation,
            request_id,
            observed_at,
            input.character.as_deref(),
            &value,
        )?;
        if operation == "sanction.list" {
            super::projection::verify_sanction_account(
                &self.character_projection,
                input.character.as_deref().ok_or(Error::BadInput)?,
                &snapshot.observed_at,
                &value,
            )
            .await?;
        }
        Ok(Some(snapshot))
    }
}
impl<A: crate::rbac::AccountStateReader + Clone + 'static> Backend for StoredMetadata<A> {
    fn approval_review(&self) -> bool {
        self.approval_review
    }

    fn for_session(&self, session: oteryn_web::session::BrowserSession) -> Self {
        let mut backend = self.clone();
        backend.session = Some(session);
        backend
    }
    async fn permitted(&self, actor: CheckContext, permission: &'static str) -> bool {
        let Ok(permission) = permission.parse::<Permission>() else {
            return false;
        };
        self.auth.check(actor, permission).await.is_ok()
    }
    async fn advertised(&self, operation: &str) -> bool {
        if crate::control::catalog::advertised_kind(operation, 1)
            != Some(crate::control::signer::Kind::Query)
        {
            return false;
        }
        let Ok(agents) = self.store.agents().await else {
            return false;
        };
        // Without a target-specific query adapter, multiple live owners are ambiguous.
        let mut live = agents.into_iter().filter(|a| a.connected);
        let Some(agent) = live.next() else {
            return false;
        };
        live.next().is_none()
            && self
                .channel
                .as_ref()
                .is_some_and(|channel| channel.has_result_authority(&agent))
            && agent.advertised_operations.iter().any(|op| {
                op.operation == operation
                    && op.operation_version == 1
                    && op.kind == crate::control::Kind::Query
            })
    }

    async fn players(
        &self,
        actor: CheckContext,
        input: &super::players::Input,
        operation: &'static str,
    ) -> Result<Option<super::players::Snapshot>, Error> {
        self.player_query(actor, input, operation, None).await
    }

    async fn retry_player_query(
        &self,
        actor: CheckContext,
        input: &super::players::Input,
        operation: &'static str,
        request: uuid::Uuid,
    ) -> Result<(), Error> {
        match self
            .player_query(actor, input, operation, Some(request))
            .await
        {
            Ok(_) | Err(Error::Waiting) => Ok(()),
            Err(error) => Err(error),
        }
    }

    async fn ledger(
        &self,
        actor: CheckContext,
        filter: &super::audit::Filter,
    ) -> Result<Option<super::audit::LedgerSnapshot>, Error> {
        if !self.permitted(actor, "game.audit.read").await {
            return Err(Error::Denied);
        }
        let Some(channel) = &self.channel else {
            return Err(Error::Unavailable);
        };
        let lang = language(filter.lang.as_deref())?;
        let day = filter.game_day();
        let Some((query_id, observed_at, value)) = channel
            .snapshot(
                actor,
                super::stored::SnapshotAdmission {
                    session: self.session.as_ref(),
                    retry: None,
                },
                "admin.ledger.query",
                "game.audit.read",
                SnapshotScope::Ledger(filter.game_after),
                filter.game_params(day)?,
            )
            .await
            .map_err(|error| Error::from_query(error, lang))?
        else {
            return Ok(None);
        };
        Ok(Some(super::audit::LedgerSnapshot {
            query_id,
            observed_at,
            partial: value
                .get("next_cursor")
                .is_some_and(|cursor| !cursor.is_null()),
            next_cursor: super::projection::ledger_cursor(&value, day)?,
            rows: super::projection::ledger(&value)?,
        }))
    }

    async fn access(&self) -> Result<AccessSnapshot, Error> {
        let agents = match self.store.agents().await {
            Ok(agents) => agents,
            Err(crate::control::Error::Disabled) => return Ok(AccessSnapshot::default()),
            Err(_) => return Err(Error::Unavailable),
        };
        let now = time::OffsetDateTime::now_utc();
        let threshold = oteryn_web::observability::admin_agent_lost_after_seconds();
        Ok(AccessSnapshot {
            signers: None,
            agents: Some(
                agents
                    .into_iter()
                    .map(|agent| AgentStatus {
                        result_authority: agent.connected
                            && self
                                .channel
                                .as_ref()
                                .is_some_and(|channel| channel.has_result_authority(&agent)),
                        lost: contact_lost(agent.last_seen_at, now, threshold),
                        agent_id: agent.agent_id,
                        observed_at: agent.last_seen_at.to_string(),
                        operations: agent
                            .advertised_operations
                            .iter()
                            .map(|op| {
                                format!(
                                    "{}@{} ({})",
                                    op.operation,
                                    op.operation_version,
                                    op.kind.as_str()
                                )
                            })
                            .collect(),
                    })
                    .collect(),
            ),
        })
    }
    async fn policy(&self, actor: CheckContext) -> Result<Option<PolicySnapshot>, Error> {
        if !self.permitted(actor, "game.ops.read").await {
            return Err(Error::Denied);
        }
        let Some(channel) = &self.channel else {
            return Err(Error::Unavailable);
        };
        let Some((_, observed_at, value)) = channel
            .snapshot(
                actor,
                super::stored::SnapshotAdmission {
                    session: self.session.as_ref(),
                    retry: None,
                },
                "admin.policy.get",
                "game.ops.read",
                SnapshotScope::Global,
                serde_json::json!({}),
            )
            .await
            .map_err(|error| Error::from_query(error, "en"))?
        else {
            return Ok(None);
        };
        Ok(Some(PolicySnapshot {
            observed_at,
            rows: super::projection::policy(&value)?,
        }))
    }

    async fn approvals(
        &self,
        actor: CheckContext,
    ) -> Result<Option<Vec<super::approvals::Pending>>, Error> {
        if !self
            .permitted(actor, super::approvals::PERMISSION.as_str())
            .await
        {
            return Err(Error::Denied);
        }
        if self.store.enabled().is_err() {
            return Ok(None);
        }
        let rows = sqlx::query("SELECT r.request_id,r.actor,r.operation,r.target,r.expires_at::text,p.preview_digest,p.preview,p.permission FROM admin_control_requests r JOIN admin_control_previews p ON p.id=r.request_id WHERE r.risk_class='R4' AND r.dry_run AND r.status='succeeded' AND p.requester=r.actor AND p.operation=r.operation AND EXISTS(SELECT 1 FROM admin_control_agents g WHERE g.agent_id=r.agent_id AND g.last_seen_at>clock_timestamp()-interval '30 seconds' AND g.last_seen_at<=clock_timestamp() AND (r.target->>'world_id' IS NULL OR r.target->>'world_id'=ANY(g.served_worlds)) AND (r.target->>'node_id' IS NULL OR r.target->>'node_id'=ANY(g.served_nodes) OR (cardinality(g.served_nodes)=0 AND r.target->>'world_id' IS NOT NULL)) AND g.advertised_operations @> jsonb_build_array(jsonb_build_object('operation',r.operation,'operation_version',r.operation_version,'kind',r.kind)) AND NOT EXISTS(SELECT 1 FROM admin_control_agents other WHERE other.agent_id<>g.agent_id AND other.owner_epoch>=g.owner_epoch AND (r.target->>'world_id'=ANY(other.served_worlds) OR r.target->>'node_id'=ANY(other.served_nodes)))) AND r.expires_at>clock_timestamp() AND p.requester<>$1 AND p.created_at>clock_timestamp()-interval '30 minutes' AND NOT EXISTS(SELECT 1 FROM admin_control_approvals a WHERE a.preview_id=p.id) ORDER BY p.created_at DESC LIMIT 100")
            .bind(actor.account).fetch_all(&self.pool).await?;
        use sqlx::Row;
        let mut pending = Vec::new();
        for row in rows {
            let operation: String = row.try_get("operation")?;
            let permission: String = row.try_get("permission")?;
            let permission: &'static str = match permission.parse::<Permission>() {
                Ok(p) => p.as_str(),
                Err(_) => continue,
            };
            if !self.permitted(actor, permission).await {
                continue;
            }
            let target: serde_json::Value = row.try_get("target")?;
            pending.push(super::approvals::Pending {
                request_id: row.try_get("request_id")?,
                requester: row.try_get("actor")?,
                operation,
                target: super::projection::target(&target)?,
                expires_at: row.try_get("expires_at")?,
                preview_digest: row.try_get("preview_digest")?,
                effects: super::projection::preview(
                    &row.try_get::<serde_json::Value, _>("preview")?,
                )
                .ok()
                .flatten(),
            });
        }
        Ok(Some(pending))
    }
}
pub(crate) struct Console<B> {
    pub pool: PgPool,
    pub flags: Flags,
    pub backend: B,
}
impl<B: Backend> Console<B> {
    pub async fn check(&self, actor: CheckContext, permission: &'static str) -> Result<(), Error> {
        if !self.flags.console
            || actor.account.is_nil()
            || !actor.mfa_verified
            || !self.backend.permitted(actor, permission).await
        {
            return Err(Error::Denied);
        }
        Ok(())
    }
}
pub(crate) fn area_permissions(area: &str) -> Option<&'static [Permission]> {
    match area {
        // Support staff reach the landing page; Game reads are checked again inside.
        "players" => Some(&[Permission::GamePlayerRead, Permission::ManageSupportTickets]),
        "audit" => Some(&[Permission::ViewAudit, Permission::GameAuditRead]),
        // Role managers and Game staff share this page.
        "access" => Some(&[Permission::ManageRoles, Permission::GameOpsRead]),
        _ => None,
    }
}

pub(crate) fn enabled() -> bool {
    std::env::var("OTERYN_ADMIN_CONSOLE").is_ok_and(|v| v == "true")
}

/// All adapters are trusted application wiring, never request extensions or input.
pub fn router<I, A, B>(
    pool: PgPool,
    flags: Flags,
    panel: crate::web::PanelConfig,
    identity: I,
    accounts: A,
    backend: B,
) -> Router
where
    I: crate::web::StaffSession,
    A: crate::rbac::AccountStateReader + Clone + 'static,
    B: Backend,
{
    let state = Arc::new(Console {
        pool: pool.clone(),
        flags,
        backend,
    });
    let mut routes = Router::new();
    for (path, permission, area) in [
        ("/admin/console/players", Permission::Access, "players"),
        ("/admin/console/audit", Permission::Access, "audit"),
        ("/admin/console/access", Permission::Access, "access"),
        (
            "/admin/console/approvals",
            super::approvals::PERMISSION,
            "approvals",
        ),
    ] {
        if area == "approvals" && !(flags.console && state.backend.approval_review()) {
            continue;
        }
        let page = match area {
            "players" => Router::new()
                .route(
                    path,
                    get(super::players::page::<B>).post(super::players::search::<B>),
                )
                .route(
                    "/admin/console/players/retry",
                    axum::routing::post(super::players::retry::<B>),
                ),
            "audit" => Router::new().route(path, get(super::audit::page::<B>)),
            "approvals" => Router::new().route(path, get(super::approvals::page::<B>)),
            _ => Router::new().route(path, get(page::<B>)),
        }
        .with_state(state.clone());
        // Areas more than one staff group may open. The guard decides, so a refusal
        // is audited like every other panel refusal.
        let any = area_permissions(area);
        if let Some(any) = any {
            routes = routes.merge(crate::web::guarded_any_with(
                page,
                pool.clone(),
                panel.clone(),
                identity.clone(),
                crate::rbac::Authorizer::new(pool.clone(), accounts.clone()).with_game_flags(
                    crate::rbac::GamePermissionFlags {
                        enabled: flags.console,
                        deploy: false,
                    },
                ),
                any,
            ));
            continue;
        }
        routes = routes.merge(crate::web::guarded(
            page,
            pool.clone(),
            panel.clone(),
            identity.clone(),
            accounts.clone(),
            permission,
        ));
    }
    if flags.console {
        routes = routes.merge(crate::web::guarded(
            super::sanctions::routes(pool.clone(), accounts.clone()),
            pool,
            panel,
            identity,
            accounts,
            Permission::Access,
        ));
    }
    routes.route_layer(axum::middleware::from_fn(super::locale::response_language))
}
pub fn configured_router(pool: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    // Channel operations remain unavailable until a verified agent is connected.
    let flags = Flags { console: enabled() };
    if !flags.console {
        return Ok(Router::new());
    }
    let panel = crate::web::config_from_env()?;
    let identity = crate::web::PortalIdentity::configured(pool.clone());
    let channel = super::StoredChannel::configured(pool.clone())?;
    let commands = channel.commands(flags.console);
    let control = crate::control::Config::from_env();
    let command_review = channel.signer.is_some() && commands.enabled().is_ok();
    let approval_review = control.enabled || command_review;
    let mut backend =
        StoredMetadata::new(pool.clone(), flags, identity.clone(), control).with_channel(channel);
    backend.approval_review = approval_review;
    let mut app = router(
        pool.clone(),
        flags,
        panel.clone(),
        identity.clone(),
        identity.clone(),
        backend.clone(),
    );
    let state = Arc::new(Console {
        pool: pool.clone(),
        flags,
        backend,
    });
    let localized = super::approvals::localized_routes(state, commands.clone());
    if command_review && !control.enabled {
        app = app.layer(Extension(commands));
    }
    if localized.has_routes() {
        app = app.merge(
            crate::web::guarded(
                localized,
                pool,
                panel,
                identity.clone(),
                identity,
                Permission::Access,
            )
            .route_layer(axum::middleware::from_fn(super::locale::response_language)),
        );
    }
    Ok(app)
}
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Locale {
    pub lang: Option<String>,
}
pub(crate) fn language(value: Option<&str>) -> Result<&'static str, Error> {
    match value {
        None | Some("pl") => Ok("pl"),
        Some("en") => Ok("en"),
        _ => Err(Error::BadInput),
    }
}
pub(crate) fn tr(lang: &str, key: &str) -> String {
    super::locale::message(lang, key, None, true).unwrap_or_default()
}
#[derive(Template)]
#[template(path = "read.html", config = "src/console/templates/askama.toml")]
pub(crate) struct Page {
    pub lang: &'static str,
    pub title: String,
    pub path: String,
    pub language_label: String,
    pub(super) language_paths: Option<(&'static str, &'static str)>,
    pub skip: String,
    pub audit_rows: Option<super::audit::Rows>,
    pub source: String,
    pub sections: Vec<Section>,
    /// Section titles whose Game query is still being answered.
    pub(super) waiting: Vec<&'static str>,
    pub audit_diff: Option<super::audit::DiffLabels>,

    pub next_page_label: String,
    pub can_open_players: bool,
    pub can_open_audit: bool,
    pub can_open_access: bool,
    pub players: String,
    pub audit: String,
    pub access: String,
    pub staff_invites: Option<String>,
    pub invitations: Option<String>,
    pub is_access: bool,
    pub approvals: Option<String>,
    pub(super) command_approvals: Option<super::approvals::Inbox>,
    pub sanction_reviews: Option<String>,
    pub character_enforcement: Option<String>,
    pub watchlisted: Option<String>,
    pub retries: Vec<super::players::Retry>,
    pub retry_csrf: String,
    pub retry_query: String,
    pub search: bool,
    pub search_worlds: Option<Vec<String>>,
    pub search_world_label: String,
    pub csrf: String,
    pub audit_filter: Option<super::audit::Filter>,
    pub submit: String,
    pub query_label: String,
    pub character_label: String,
    pub character_world_label: String,
    pub characters_label: String,
    pub(super) character_action_links: Vec<(String, String)>,
    pub(super) character_actions_label: String,
    pub character_links: Vec<(String, Option<String>)>,
    pub request_label: String,
    pub admin_label: String,
    pub operation_label: String,
    pub target_label: String,
    pub(super) remediation: Option<super::remediation::View>,
    pub(super) remediation_label: String,
}
#[derive(Debug)]
pub(crate) struct Section {
    pub title: String,
    pub lines: Vec<SectionLine>,
    pub next_query: Option<String>,
    pub game_observation: Option<String>,
}

#[derive(Debug)]
pub(crate) struct SectionLine {
    pub identifier: Option<String>,
    pub text: String,
    pub changes: Vec<super::audit::Change>,
}
impl Page {
    pub fn new(lang: &'static str, title: &str) -> Self {
        Self {
            lang,
            title: tr(lang, title),
            path: format!("/admin/console/{title}"),
            language_label: tr(lang, "language"),
            language_paths: None,
            skip: tr(lang, "skip"),
            audit_rows: None,
            source: tr(lang, "source"),
            sections: vec![],
            waiting: vec![],
            audit_diff: None,

            next_page_label: tr(lang, "next-page"),
            can_open_players: false,
            can_open_audit: false,
            can_open_access: false,
            players: tr(lang, "players"),
            audit: tr(lang, "audit"),
            access: tr(lang, "access"),
            staff_invites: None,
            invitations: None,
            is_access: title == "access",
            approvals: None,
            command_approvals: None,
            sanction_reviews: None,
            character_enforcement: None,
            watchlisted: None,
            retries: Vec::new(),
            retry_csrf: String::new(),
            retry_query: tr(lang, "retry-query"),
            search: false,
            search_worlds: None,
            search_world_label: tr(lang, "search-world"),
            csrf: String::new(),
            audit_filter: None,
            submit: tr(lang, "submit"),
            query_label: tr(lang, "query"),
            character_label: tr(lang, "character"),
            character_world_label: tr(lang, "character-world"),
            characters_label: tr(lang, "characters"),
            character_action_links: vec![],
            character_actions_label: super::text(lang, "character-actions-title"),
            character_links: vec![],
            request_label: tr(lang, "request"),
            admin_label: tr(lang, "admin"),
            operation_label: tr(lang, "operation"),
            target_label: tr(lang, "target"),
            remediation: None,
            remediation_label: if matches!(title, "players" | "remediation") {
                tr(lang, "remediation")
            } else {
                String::new()
            },
        }
    }
    pub(super) async fn navigation<B: Backend>(&mut self, state: &Console<B>, actor: CheckContext) {
        for (area, visible) in [
            ("players", &mut self.can_open_players),
            ("audit", &mut self.can_open_audit),
            ("access", &mut self.can_open_access),
        ] {
            for permission in area_permissions(area).unwrap_or_default() {
                if state.check(actor, permission.as_str()).await.is_ok() {
                    *visible = true;
                    break;
                }
            }
        }
    }

    fn policy_result(
        &mut self,
        result: Result<Option<PolicySnapshot>, Error>,
        manages_roles: bool,
    ) -> Result<Option<PolicySnapshot>, Error> {
        match result {
            Err(Error::Waiting) => {
                self.waiting.push("policy");
                Ok(None)
            }
            Err(Error::Unavailable | Error::Read(..)) if manages_roles => Ok(None),
            Err(Error::Read(error, _)) => Err(Error::Read(error, self.lang)),
            other => other,
        }
    }

    pub fn show_approvals(&mut self) {
        self.approvals = Some(tr(self.lang, "approvals"));
    }

    pub fn section(&mut self, title: &str, lines: Option<Vec<String>>) {
        self.text_section(title, lines, None, None);
    }

    pub(super) fn game_section(
        &mut self,
        title: &str,
        lines: Option<Vec<String>>,
        next_query: Option<String>,
        observation: Option<(&str, bool)>,
    ) {
        let observation =
            observation.map(|(timestamp, partial)| game_observation(self.lang, timestamp, partial));
        self.text_section(title, lines, next_query, observation);
    }

    fn text_section(
        &mut self,
        title: &str,
        lines: Option<Vec<String>>,
        next_query: Option<String>,
        observation: Option<String>,
    ) {
        let lines = lines.map(|lines| {
            lines
                .into_iter()
                .map(|text| SectionLine {
                    identifier: None,
                    text,
                    changes: vec![],
                })
                .collect()
        });
        self.section_with_query(title, lines, next_query, observation);
    }
    pub(super) fn section_with_query(
        &mut self,
        title: &str,
        lines: Option<Vec<SectionLine>>,
        next_query: Option<String>,
        game_observation: Option<String>,
    ) {
        self.sections.push(Section {
            title: tr(self.lang, title),
            lines: match lines {
                Some(lines) if !lines.is_empty() => lines,
                other => vec![SectionLine {
                    identifier: None,
                    text: tr(
                        self.lang,
                        if other.is_some() {
                            "empty"
                        } else if self.waiting.contains(&title) {
                            "waiting"
                        } else {
                            "unavailable"
                        },
                    ),
                    changes: vec![],
                }],
            },
            next_query,
            game_observation,
        });
    }
    pub fn response(self) -> Result<Response, Error> {
        // Native forms must keep their same-origin Origin header for CSRF checks.
        let referrer = if (self.search && !self.csrf.is_empty()) || !self.retries.is_empty() {
            "same-origin"
        } else {
            "no-referrer"
        };
        let html = self.render().map_err(|_| Error::Unavailable)?;
        Ok((
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (header::CONTENT_LANGUAGE, self.lang),
                (header::CACHE_CONTROL, "no-store"),
                (header::REFERRER_POLICY, referrer),
            ],
            html,
        )
            .into_response())
    }
}
pub(super) fn game_observation(lang: &str, timestamp: &str, partial: bool) -> String {
    let label = super::text(lang, "game-observed-at");
    if partial {
        format!(
            "{} · {label} {timestamp}",
            super::text(lang, "game-result-partial")
        )
    } else {
        format!("{label} {timestamp}")
    }
}

fn role_permission_label(lang: &str, permission: &str) -> String {
    let key = match permission.parse() {
        Ok(Permission::EditPlayerEmail) => "permission-edit-player-email",
        Ok(Permission::EditPlayerDisplayName) => "permission-edit-player-display-name",
        Ok(Permission::EditPlayerLocale) => "permission-edit-player-locale",
        Ok(Permission::EditPlayerPublicAccountAssociation) => "permission-edit-player-association",
        Ok(Permission::EditPlayerPublicStatusVisible) => "permission-edit-player-status",
        Ok(Permission::EditPlayerCharacterProfilesHidden) => "permission-edit-player-profiles",
        _ => return permission.to_owned(),
    };
    tr(lang, key)
}

pub(crate) async fn page<B: Backend>(
    State(state): State<Arc<Console<B>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<oteryn_web::session::BrowserSession>,
    headers: axum::http::HeaderMap,
    Query(input): Query<Locale>,
) -> Result<Response, Error> {
    let manages_roles = state.check(actor, "admin.roles.manage").await.is_ok();
    if !manages_roles {
        state.check(actor, "game.ops.read").await?;
    }
    let lang = super::locale::select(input.lang.as_deref(), &headers).ok_or(Error::BadInput)?;
    let mut page = Page::new(lang, "access");
    page.navigation(&state, actor).await;
    if manages_roles {
        platform_access(&state, actor, &mut page).await?;
    }
    let backend = state.backend.for_navigation(session, &headers);
    let policy = if backend.permitted(actor, "game.ops.read").await
        && backend.advertised("admin.policy.get").await
    {
        page.policy_result(backend.policy(actor).await, manages_roles)?
    } else {
        None
    };
    page.game_section(
        "policy",
        policy.as_ref().map(|snapshot| {
            snapshot
                .rows
                .iter()
                .map(|p| format!("{} · {} · {}", p.operation, p.minimum_risk, p.permission))
                .collect()
        }),
        None,
        policy
            .as_ref()
            .map(|snapshot| (snapshot.observed_at.as_str(), false)),
    );
    super::record_console_view(
        &state.pool,
        actor,
        uuid::Uuid::now_v7(),
        "access",
        serde_json::json!({"policy": policy.is_some(), "platform": manages_roles}),
    )
    .await
    .map_err(|_| Error::Unavailable)?;
    page.response()
}

/// Roles, signing keys and agents: only for staff who may manage roles.
async fn platform_access<B: Backend>(
    state: &Console<B>,
    actor: CheckContext,
    page: &mut Page,
) -> Result<(), Error> {
    let lang = page.lang;
    let roles: Vec<(String,String)> = sqlx::query_as("SELECT r.key, COALESCE(rp.permission,'') FROM roles r LEFT JOIN role_permissions rp ON rp.role_id = r.id ORDER BY r.key, rp.permission LIMIT 1000").fetch_all(&state.pool).await?;
    let metadata = state.backend.access().await?;
    if state.backend.approval_review() {
        page.show_approvals();
    }
    page.staff_invites = Some(crate::web::text(lang, "staff-invite-title"));
    if state
        .backend
        .permitted(actor, Permission::ListStaffInvites.as_str())
        .await
        || state
            .backend
            .permitted(actor, Permission::CreateStaffInvite.as_str())
            .await
    {
        page.invitations = Some(crate::web::text(lang, "invite-legacy-link"));
    }
    page.section_with_query(
        "roles",
        Some(
            roles
                .into_iter()
                .map(|(role, permission)| {
                    let label = role_permission_label(lang, &permission);
                    let (identifier, text) = if label == permission {
                        (format!("{role}: {permission}"), String::new())
                    } else {
                        (format!("{role}:"), format!(" {label}"))
                    };
                    SectionLine {
                        identifier: Some(identifier),
                        text,
                        changes: vec![],
                    }
                })
                .collect(),
        ),
        None,
        None,
    );
    page.section(
        "signers",
        metadata.signers.map(|keys| {
            keys.into_iter()
                .map(|k| format!("{}: {} – {}", k.key_id, k.valid_from, k.valid_until))
                .collect()
        }),
    );
    page.section(
        "result-authority",
        metadata
            .agents
            .as_ref()
            .filter(|agents| !agents.is_empty())
            .map(|agents| {
                agents
                    .iter()
                    .map(|agent| {
                        let status = if agent.result_authority {
                            "result-key-current"
                        } else {
                            "unavailable"
                        };
                        format!("{} · {}", agent.agent_id, tr(lang, status))
                    })
                    .collect()
            }),
    );
    page.section("game-effects", None);
    page.section(
        "agents",
        metadata.agents.as_ref().map(|agents| {
            agents
                .iter()
                .map(|agent| {
                    format!(
                        "{} · {} · {}",
                        agent.agent_id,
                        agent.observed_at,
                        agent.operations.join(", ")
                    )
                })
                .collect()
        }),
    );
    page.section(
        "agent-contact",
        metadata.agents.map(|agents| {
            agents
                .into_iter()
                .map(|a| {
                    format!(
                        "{} · {}",
                        a.agent_id,
                        super::text(
                            lang,
                            if a.lost {
                                "agent-contact-lost"
                            } else {
                                "agent-contact-current"
                            }
                        )
                    )
                })
                .collect()
        }),
    );
    Ok(())
}

pub(super) async fn audit_view(
    pool: &PgPool,
    actor: CheckContext,
    action: &str,
    target: &str,
) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    crate::rbac::mutation_budget(&mut tx).await?;
    super::integrity_rules::audit(
        &mut tx,
        actor,
        action,
        target,
        serde_json::Value::Null,
        serde_json::Value::Null,
    )
    .await
    .map_err(|_| Error::Unavailable)?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
#[test]
fn agent_contact_crosses_threshold_and_recovers() {
    let first = time::OffsetDateTime::UNIX_EPOCH;
    let now = first + time::Duration::seconds(40);
    assert!(!contact_lost(first, now, 41));
    assert!(contact_lost(first, now, 40));
    assert!(!contact_lost(now, now, 40));
    assert!(contact_lost(now, first, 40));
}

#[cfg(test)]
#[test]
fn adm2_frozen_regression_future_contact_is_lost() {
    let now = time::OffsetDateTime::UNIX_EPOCH;
    assert!(contact_lost(now + time::Duration::seconds(1), now, 40));
}

#[cfg(test)]
#[test]
fn game_freshness_renders_unavailable_for_missing_snapshot() -> Result<(), askama::Error> {
    let mut page = Page::new("en", "players");
    let observed_at = "2026-12-06T09:00:01Z";
    page.game_section("inventory", None, None, None);
    page.game_section(
        "sanctions",
        Some(Vec::new()),
        None,
        Some((observed_at, true)),
    );
    let html = page.render()?;
    assert!(html.contains("<p>Unavailable</p>"));
    assert!(html.contains(&format!("Partial · Observed at {observed_at}")));
    assert!(!html.contains("<p>0</p>"));
    Ok(())
}

#[cfg(test)]
#[test]
fn policy_errors_follow_page_language_and_role_access() {
    for lang in ["pl", "en"] {
        let mut page = Page::new(lang, "access");
        assert!(matches!(
            page.policy_result(Err(Error::Unavailable), true),
            Ok(None)
        ));
        assert!(matches!(
            page.policy_result(Err(Error::Unavailable), false),
            Err(Error::Unavailable)
        ));
        let error = Error::Read(super::GameReadError::InvalidTarget, "en");
        assert!(
            matches!(page.policy_result(Err(error), false), Err(Error::Read(_, actual)) if actual == lang)
        );
        assert!(matches!(
            page.policy_result(Err(Error::Denied), true),
            Err(Error::Denied)
        ));
    }
}
