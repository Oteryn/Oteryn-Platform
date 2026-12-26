//! R0 console. All Game reads and query submissions use the Platform channel store.
//! The configured channel signs queries and projects verified, actor-scoped results.
//! Adapters must resolve current hello ownership, verify results, bound R0 fields and
//! enforce request ownership. No network client or guessed channel schema lives here.
pub mod access;
pub mod approvals;
pub mod audit;
pub mod players;
pub mod wallet_reconcile;

mod locale;
mod projection;
mod sanctions;
pub use remediation::Selection as RemediationSelection;
mod capabilities;
mod character_actions;
mod command_history;
mod commands;
pub use integrity_rules::IntegrityEvaluation;
mod remediation;
mod stored;
mod typed_command;
pub use stored::StoredChannel;
mod alert_triage;
mod alerts;
mod analytics;
mod analytics_history;
mod analytics_overview;
pub use analytics_history::AnalyticsHistory;
mod character_creation;
mod dashboard;
mod database;
mod economy_query_charts;
mod event_instances;
pub(crate) mod host_lifecycle;
pub(crate) mod integrity;
mod integrity_rules;
pub(crate) mod ip_bans;
mod monitoring;
pub(crate) mod name_locks;
mod nodes;
mod world_daily;
mod world_ops;
mod worlds;

use crate::{
    rbac::{self, AccountStateReader, CheckContext, Permission},
    web,
};
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use oteryn_ui::panels::{self, Panel};
use oteryn_web::session::BrowserSession;
use serde::Deserialize;
use sqlx::PgPool;
use std::{
    future::Future,
    sync::Arc,
    time::{Duration, SystemTime},
};
use uuid::Uuid;

/// Builds advertised by the current channel owners, keyed by World.
pub async fn current_world_builds(
    pool: &PgPool,
) -> Result<std::collections::HashMap<String, String>, crate::control::Error> {
    let store = crate::control::Store::new(pool.clone(), crate::control::Config { enabled: true });
    let mut builds = std::collections::HashMap::new();
    for agent in store.current_channel_agents(pool).await? {
        for world in agent.served_worlds {
            builds.insert(world, agent.build.clone());
        }
    }
    Ok(builds)
}

fn trusted_navigation(headers: &HeaderMap) -> bool {
    let mut sites = headers.get_all("sec-fetch-site").iter();
    matches!(
        sites.next().map(|site| site.as_bytes()),
        Some(b"same-origin" | b"none")
    ) && sites.next().is_none()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum Operation {
    #[serde(rename = "ops.overview.get")]
    Overview,
    #[serde(rename = "world.list")]
    Worlds,
    #[serde(rename = "world.get")]
    World,
    #[serde(rename = "node.list")]
    Nodes,
    #[serde(rename = "node.get")]
    Node,
    #[serde(rename = "db.status")]
    Database,
    #[serde(rename = "db.migrations.list")]
    Migrations,
    #[serde(rename = "admin.agent.list")]
    Agents,
    #[serde(rename = "analytics.catalog")]
    AnalyticsCatalog,
}
impl Operation {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Overview => "ops.overview.get",
            Self::Worlds => "world.list",
            Self::World => "world.get",
            Self::Nodes => "node.list",
            Self::Node => "node.get",
            Self::Database => "db.status",
            Self::Migrations => "db.migrations.list",
            Self::Agents => "admin.agent.list",
            Self::AnalyticsCatalog => "analytics.catalog",
        }
    }
    pub const fn permission(self) -> &'static str {
        match self {
            Self::Overview => dashboard::PERMISSION,
            Self::Worlds | Self::World => worlds::PERMISSION,
            Self::Nodes | Self::Node => nodes::PERMISSION,
            Self::Database | Self::Migrations => database::PERMISSION,
            Self::Agents => dashboard::PERMISSION,
            Self::AnalyticsCatalog => Permission::GameAnalyticsRead.as_str(),
        }
    }
    fn page(self) -> &'static str {
        match self {
            Self::Overview => "dashboard",
            Self::Worlds | Self::World => "worlds",
            Self::Nodes | Self::Node => "nodes",
            Self::Database | Self::Migrations => "database",
            Self::Agents => "agents",
            Self::AnalyticsCatalog => "analytics-catalog",
        }
    }
    fn title(self) -> &'static str {
        match self {
            Self::Overview => "dashboard",
            Self::Worlds => "worlds",
            Self::World => "world",
            Self::Nodes => "nodes",
            Self::Node => "node",
            Self::Database => "database",
            Self::Migrations => "migrations",
            Self::Agents | Self::AnalyticsCatalog => self.page(),
        }
    }
}
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("permission denied")]
    Denied,
    #[error("invalid query")]
    Invalid,
    #[error("query cannot be retried in its current state")]
    RetryConflict,
    #[error("query requires a retry")]
    Retryable(Uuid, QueryStatus, String),
    #[error("Game read refused")]
    Read(GameReadError),
    #[error("query is waiting for its Game result")]
    Waiting,
    #[error("channel unavailable")]
    Unavailable,
    #[error("storage unavailable")]
    Storage(#[from] sqlx::Error),
}
#[derive(Debug, Clone, Copy)]
pub enum GameReadError {
    InvalidTarget,
    CharacterOnline,
}
impl GameReadError {
    fn key(self) -> &'static str {
        match self {
            Self::InvalidTarget => "game-read-invalid-target",
            Self::CharacterOnline => "game-read-character-online",
        }
    }
    fn status(self) -> StatusCode {
        match self {
            Self::InvalidTarget => StatusCode::BAD_REQUEST,
            Self::CharacterOnline => StatusCode::CONFLICT,
        }
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        match self {
            Self::Denied => StatusCode::FORBIDDEN,
            Self::Invalid => StatusCode::BAD_REQUEST,
            Self::RetryConflict => StatusCode::CONFLICT,
            Self::Read(error) => {
                return locale::error_page("en", error.status(), text("en", error.key()));
            }
            _ => StatusCode::SERVICE_UNAVAILABLE,
        }
        .into_response()
    }
}
/// Narrow permission interface pending P2A. The permission is always selected by a route.
pub trait Permissions: Send + Sync + 'static {
    fn check_report(
        &self,
        _context: CheckContext,
        _permission: Permission,
    ) -> impl Future<Output = Result<(), Error>> + Send {
        std::future::ready(Err(Error::Denied))
    }

    fn navigation(&self, context: CheckContext) -> impl Future<Output = Result<(), Error>> + Send {
        self.check(context, Operation::Overview)
    }

    fn check(
        &self,
        context: CheckContext,
        operation: Operation,
    ) -> impl Future<Output = Result<(), Error>> + Send;
}
#[derive(Debug, Clone)]
pub struct PgPermissions<A> {
    pub pool: PgPool,
    pub accounts: A,
}
impl<A: AccountStateReader + 'static> Permissions for PgPermissions<A> {
    async fn check_report(
        &self,
        context: CheckContext,
        permission: Permission,
    ) -> Result<(), Error> {
        let auth = rbac::Authorizer::new(
            self.pool.clone(),
            web::PortalIdentity::configured(self.pool.clone()),
        )
        .with_game_flags(rbac::GamePermissionFlags {
            enabled: true,
            deploy: false,
        });
        auth.check(context, permission)
            .await
            .map_err(|error| match error {
                rbac::Error::Storage(error) => Error::Storage(error),
                _ => Error::Denied,
            })
    }

    async fn navigation(&self, context: CheckContext) -> Result<(), Error> {
        if !context.require_staff_mfa
            || !context.mfa_verified
            || !matches!(
                self.accounts.state(context.account).await,
                Ok(rbac::AccountState::Active)
            )
        {
            return Err(Error::Denied);
        }
        let access:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM account_roles a JOIN role_permissions p ON p.role_id=a.role_id WHERE a.account_id=$1 AND p.permission='admin.access')").bind(context.account).fetch_one(&self.pool).await?;
        if access { Ok(()) } else { Err(Error::Denied) }
    }

    async fn check(&self, context: CheckContext, operation: Operation) -> Result<(), Error> {
        if context.account.is_nil()
            || !context.require_staff_mfa
            || !context.mfa_verified
            || !matches!(
                self.accounts.state(context.account).await,
                Ok(rbac::AccountState::Active)
            )
        {
            return Err(Error::Denied);
        }
        let access: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM account_roles a JOIN role_permissions p ON p.role_id=a.role_id WHERE a.account_id=$1 AND p.permission='admin.access')").bind(context.account).fetch_one(&self.pool).await?;
        if !access {
            return Err(Error::Denied);
        }
        let allowed: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM account_roles a JOIN role_permissions p ON p.role_id=a.role_id WHERE a.account_id=$1 AND p.permission=$2)").bind(context.account).bind(operation.permission()).fetch_one(&self.pool).await?;
        if allowed { Ok(()) } else { Err(Error::Denied) }
    }
}
/// Only R0, allowlisted, privacy-safe fields may be supplied by a channel adapter.
#[derive(Debug, Clone)]
pub struct Field {
    pub label: FieldLabel,
    pub value: FieldValue,
}
#[derive(Debug, Clone)]
pub enum FieldValue {
    Text(String),
    Label(&'static str),
}
#[derive(Debug, Clone, Copy)]
pub enum FieldLabel {
    Players,
    Peak,
    Health,
    Build,
    Assignment,
    Cpu,
    Memory,
    Disk,
    Tick,
    State,
    MapRevision,
    ContentRevision,
    RulesetRevision,
    PolicyRevision,
    Rates,
    Channels,
    Size,
    Connections,
    Locks,
    Lag,
    Bloat,
    OldestTransaction,
    CacheHit,
    BackupAge,
    Alerts,
    Applied,
    Pending,
    Drift,
    OnlineSample,
    CatalogDigest,
    Connected,
    LastHeartbeat,
    MetricRevision,
    Watermark,
}
impl FieldLabel {
    fn key(self) -> &'static str {
        match self {
            Self::Players => "players",
            Self::Peak => "peak",
            Self::Health => "health",
            Self::Build => "build",
            Self::Assignment => "assignment",
            Self::Cpu => "cpu",
            Self::Memory => "memory",
            Self::Disk => "disk",
            Self::Tick => "tick",
            Self::State => "state",
            Self::MapRevision => "map-revision",
            Self::ContentRevision => "content-revision",
            Self::RulesetRevision => "ruleset-revision",
            Self::PolicyRevision => "policy-revision",
            Self::Rates => "rates",
            Self::Channels => "channels",
            Self::Size => "size",
            Self::Connections => "connections",
            Self::Locks => "locks",
            Self::Lag => "lag",
            Self::Bloat => "bloat",
            Self::OldestTransaction => "oldest-transaction",
            Self::CacheHit => "cache-hit",
            Self::BackupAge => "backup-age",
            Self::Alerts => "alerts",
            Self::Applied => "applied",
            Self::Pending => "migration-pending",
            Self::Drift => "drift",
            Self::OnlineSample => "online-sample",
            Self::CatalogDigest => "catalog-digest",
            Self::Connected => "agent-connected",
            Self::LastHeartbeat => "last-heartbeat",
            Self::MetricRevision => "metric-revision",
            Self::Watermark => "watermark",
        }
    }
}
#[derive(Debug, Clone)]
pub enum RecordName {
    Text(String),
    Label(&'static str),
}
#[derive(Debug, Clone)]
pub struct Record {
    pub name: RecordName,
    pub fields: Vec<Field>,
}
#[derive(Debug, Clone)]
pub struct CachedResult {
    pub owner_epoch: u64,
    pub request_id: Uuid,
    pub actor: Uuid,
    pub agent: String,
    pub operation: Operation,
    pub target: Option<String>,
    pub observed_at: SystemTime,
    pub partial: bool,
    pub revision: String,
    pub records: Vec<Record>,
}
#[derive(Debug, Clone)]
pub struct AgentView {
    pub owner_epoch: u64,
    pub last_contact: SystemTime,
    pub current_owner: bool,
    pub operations: Vec<(Operation, u16)>,
    pub result: Option<CachedResult>,
    pub status: QueryStatus,
}
/// The store returns status only after checking actor, target and request ownership.
#[derive(Debug, Clone, Copy)]
pub enum QueryStatus {
    Unavailable,
    Pending,
    InProgress,
    Succeeded,
    Failed,
    Rejected,
    ReadError(GameReadError),
    Expired,
    Cancelled,
    Superseded,
}
impl QueryStatus {
    fn key(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in-progress",
            Self::Unavailable | Self::Succeeded => "unavailable",
            Self::Failed => "failed",
            Self::Rejected => "rejected",
            Self::ReadError(error) => error.key(),
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
            Self::Superseded => "superseded",
        }
    }
}
/// Reads only admin_control_agents and stored results/rollups; never contacts Game.
/// enqueue must use P1A's signed R0 query store, fresh authority/capability checks,
/// a UUIDv7 request id, 60s expiry, audit_log, and per-actor concurrency limits.
pub trait Channel: Send + Sync + 'static {
    fn read(
        &self,
        actor: Uuid,
        agent: &str,
        operation: Operation,
        target: Option<&str>,
        request: Option<Uuid>,
    ) -> impl Future<Output = Result<AgentView, Error>> + Send;
    fn enqueue(
        &self,
        context: CheckContext,
        session: &BrowserSession,
        agent: &str,
        operation: Operation,
        target: Option<&str>,
    ) -> impl Future<Output = Result<Uuid, Error>> + Send;
}
#[derive(Debug, Clone, Copy)]
pub struct UnavailableChannel;
impl Channel for UnavailableChannel {
    async fn read(
        &self,
        _: Uuid,
        _: &str,
        _: Operation,
        _: Option<&str>,
        _: Option<Uuid>,
    ) -> Result<AgentView, Error> {
        Err(Error::Unavailable)
    }
    async fn enqueue(
        &self,
        _: CheckContext,
        _: &BrowserSession,
        _: &str,
        _: Operation,
        _: Option<&str>,
    ) -> Result<Uuid, Error> {
        Err(Error::Unavailable)
    }
}
#[derive(Debug)]
pub struct Console<P, C> {
    pub enabled: bool,
    pub permissions: P,
    pub channel: C,
    pub pool: PgPool,
}
/// Off by default; additionally requires the existing admin host/session/MFA guard.
pub fn configured_router(pool: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    let enabled = access::enabled();
    if !enabled {
        return Ok(Router::new());
    }
    let channel = StoredChannel::configured(pool.clone())?;
    let router = web::configured_guard(
        configured_routes(pool.clone(), enabled, channel.clone()),
        pool.clone(),
        Permission::Access,
    )?;
    channel.commands(enabled).start_scheduler();
    Ok(router.route_layer(axum::middleware::from_fn(locale::response_language)))
}
pub(super) fn configured_routes(pool: PgPool, enabled: bool, channel: StoredChannel) -> Router {
    let world_daily = world_daily::routes(pool.clone(), enabled);
    let event_instances = event_instances::routes(pool.clone(), enabled);
    let world_ops = world_ops::routes(enabled, pool.clone(), &channel);
    let integrity = integrity::routes(pool.clone(), enabled);
    let commands = commands::routes(enabled, &channel);
    let capabilities = capabilities::routes(enabled, channel.commands(enabled));
    let live_worlds = stored::live_worlds::routes(enabled, pool.clone(), channel.clone());
    let rules = integrity_rules::routes(pool.clone(), enabled);
    let logs = log_search::routes(Console {
        enabled,
        permissions: PgPermissions {
            pool: pool.clone(),
            accounts: web::PortalIdentity::configured(pool.clone()),
        },
        channel: channel.clone(),
        pool: pool.clone(),
    });
    let alert_triage = alert_triage::routes(Console {
        enabled,
        permissions: PgPermissions {
            pool: pool.clone(),
            accounts: web::PortalIdentity::configured(pool.clone()),
        },
        channel: channel.clone(),
        pool: pool.clone(),
    });
    let reports = monitoring::routes(Console {
        enabled,
        permissions: PgPermissions {
            pool: pool.clone(),
            accounts: web::PortalIdentity::configured(pool.clone()),
        },
        channel: channel.clone(),
        pool: pool.clone(),
    });
    let node_telemetry = node_telemetry::routes(Console {
        enabled,
        permissions: PgPermissions {
            pool: pool.clone(),
            accounts: web::PortalIdentity::configured(pool.clone()),
        },
        channel: channel.clone(),
        pool: pool.clone(),
    });
    let query_charts = economy_query_charts::routes(Console {
        enabled,
        permissions: PgPermissions {
            pool: pool.clone(),
            accounts: web::PortalIdentity::configured(pool.clone()),
        },
        channel: channel.clone(),
        pool: pool.clone(),
    });
    let analytics_overview = analytics_overview::routes(Console {
        enabled,
        permissions: PgPermissions {
            pool: pool.clone(),
            accounts: web::PortalIdentity::configured(pool.clone()),
        },
        channel: channel.clone(),
        pool: pool.clone(),
    });
    routes(Console {
        enabled,
        permissions: PgPermissions {
            pool: pool.clone(),
            accounts: web::PortalIdentity::configured(pool.clone()),
        },
        channel,
        pool,
    })
    .merge(integrity)
    .merge(commands)
    .merge(live_worlds)
    .merge(reports)
    .merge(node_telemetry)
    .merge(logs)
    .merge(alert_triage)
    .merge(query_charts)
    .merge(analytics_overview)
    .merge(capabilities)
    .merge(world_daily)
    .merge(event_instances)
    .merge(world_ops)
    .merge(rules)
}
#[cfg(test)]
pub(crate) fn command_view_test_routes(service: crate::control::commands::Commands) -> Router {
    capabilities::routes(true, service.clone()).merge(
        Router::new()
            .route(commands::HISTORY, get(command_history::page))
            .with_state(service),
    )
}

async fn section_navigation<P: Permissions>(
    permissions: &P,
    context: CheckContext,
    language: &str,
) -> Vec<panels::Link> {
    let mut registry = panels::Registry::default();
    for &(route, label, permission, operation) in rbac::GM_PANEL_SECTIONS {
        registry.register(
            permissions.check(context, operation).await.is_ok(),
            panels::Entry {
                panel: Panel::Gm,
                route,
                label,
                permission: panels::Permission::Staff(permission.as_str()),
            },
        );
    }
    let mut links = registry.links(Panel::Gm, language, |_| true);
    if crate::control::catalog::catalog_reads_enabled() {
        for operation in [Operation::Agents, Operation::AnalyticsCatalog] {
            if permissions.check(context, operation).await.is_ok() {
                links.push(panels::Link {
                    url: format!("/console/{}?lang={language}", operation.page()),
                    label: text(language, operation.title()),
                });
            }
        }
    }
    links
}

async fn navigation<P: Permissions>(
    permissions: &P,
    context: CheckContext,
    language: &str,
) -> Vec<panels::Link> {
    let mut links = section_navigation(permissions, context, language).await;
    links.extend(node_telemetry::link(permissions, context, language).await);
    links.extend(log_search::link(permissions, context, language).await);
    links.extend(alert_triage::link(permissions, context, language).await);
    if permissions
        .check_report(context, economy_query_charts::PERMISSION)
        .await
        .is_ok()
    {
        links.push(panels::Link {
            label: text(language, "adm3-d-title"),
            url: format!("{}?lang={language}", economy_query_charts::PATH),
        });
        if crate::control::catalog::analytics_overview_enabled() {
            links.push(panels::Link {
                label: text(language, "ana-title"),
                url: format!("{}?lang={language}", analytics_overview::PATH),
            });
        }
    }
    if let Some(link) = monitoring::links(permissions, context, language)
        .await
        .into_iter()
        .next()
    {
        links.push(panels::Link {
            label: text(language, "report-navigation"),
            ..link
        });
    }
    let links = world_daily::with_link(links, permissions, context, language).await;
    event_instances::with_link(links, permissions, context, language).await
}

async fn landing<P: Permissions, C: Channel>(
    State(s): State<Arc<Console<P, C>>>,
    Extension(context): Extension<CheckContext>,
    headers: HeaderMap,
    chrome: Option<Extension<oteryn_ui::Chrome>>,
    Query(q): Query<Selection>,
) -> Result<Response, Error> {
    if !s.enabled {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    q.validate()?;
    s.permissions.navigation(context).await?;
    let language = lang(&headers, chrome.as_deref(), &q);
    let url = landing_destination(&s.permissions, &s.pool, context, language)
        .await
        .ok_or(Error::Denied)?;
    Ok(Redirect::to(&url).into_response())
}

pub(crate) async fn landing_destination<P: Permissions>(
    permissions: &P,
    pool: &PgPool,
    context: CheckContext,
    language: &str,
) -> Option<String> {
    let links = section_navigation(permissions, context, language).await;
    if links.is_empty()
        && let Some(report) = monitoring::links(permissions, context, language)
            .await
            .first()
    {
        return Some(report.url.clone());
    }
    if links.is_empty() && integrity::visible(pool, context, true).await {
        return Some(format!("/console/integrity?lang={language}"));
    }
    if links.is_empty() && integrity_rules::visible(pool, context).await {
        return Some(integrity_rules::RULES.to_owned());
    }
    links.into_iter().next().map(|link| link.url)
}

/// Embedders must wrap these routes with web::guarded (trusted staff context + CSRF).
fn routes<P: Permissions, C: Channel>(console: Console<P, C>) -> Router {
    Router::new()
        .route("/console", get(landing::<P, C>))
        .route(
            "/console/dashboard",
            get(dashboard_page::<P, C>).post(submit::<P, C>),
        )
        .route(
            "/console/worlds",
            get(worlds_page::<P, C>).post(submit::<P, C>),
        )
        .route(
            "/console/nodes",
            get(nodes_page::<P, C>).post(submit::<P, C>),
        )
        .route(
            "/console/database",
            get(database_page::<P, C>).post(submit::<P, C>),
        )
        .route(
            "/console/agents",
            get(agents_page::<P, C>).post(submit::<P, C>),
        )
        .route(
            "/console/analytics-catalog",
            get(analytics_catalog_page::<P, C>).post(submit::<P, C>),
        )
        .with_state(Arc::new(console))
}
/// Configured embedding with actual staff adapters, retaining the existing guard.
pub fn router<P: Permissions, C: Channel, I: web::StaffSession, A: AccountStateReader + 'static>(
    console: Console<P, C>,
    panel: web::PanelConfig,
    identity: I,
    accounts: A,
) -> Router {
    let pool = console.pool.clone();
    web::guarded(
        routes(console),
        pool,
        panel,
        identity,
        accounts,
        Permission::Access,
    )
    .route_layer(axum::middleware::from_fn(locale::response_language))
}

fn lang(
    headers: &HeaderMap,
    chrome: Option<&oteryn_ui::Chrome>,
    selection: &Selection,
) -> &'static str {
    match selection.lang.as_deref() {
        Some("pl") => "pl",
        Some("en") => "en",
        _ if chrome.is_some_and(|chrome| chrome.lang == "en") => "en",
        _ if chrome.is_some_and(|chrome| chrome.lang == "pl") => "pl",
        _ => oteryn_web::negotiate(headers).code(),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    agent: Option<String>,
    target: Option<String>,
    request: Option<Uuid>,
    lang: Option<String>,
}
impl Selection {
    fn validate(&self) -> Result<(), Error> {
        for id in [&self.agent, &self.target].into_iter().flatten() {
            if id.is_empty()
                || id.len() > 128
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            {
                return Err(Error::Invalid);
            }
        }
        if self.request.is_some_and(|id| id.get_version_num() != 7)
            || self
                .lang
                .as_deref()
                .is_some_and(|l| !matches!(l, "pl" | "en"))
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryForm {
    operation: Operation,
    agent: String,
    target: Option<String>,
    lang: String,
    _csrf: String,
}
pub(crate) fn text(lang: &str, key: &str) -> String {
    locale::message(lang, key, None, false).unwrap_or_default()
}
pub(super) async fn record_console_view(
    pool: &PgPool,
    actor: CheckContext,
    request_id: Uuid,
    view: &str,
    scope: serde_json::Value,
) -> Result<(), rbac::Error> {
    let mut tx = pool.begin().await?;
    crate::rbac::mutation_budget(&mut tx).await?;
    crate::audit::append(
        &mut tx,
        crate::audit::Entry {
            context: crate::audit::AuditContext {
                actor: Some(actor.account),
                request_id,
            },
            action: "console.viewed",
            target: view,
            before: serde_json::Value::Null,
            after: scope,
        },
    )
    .await?;
    Ok(tx.commit().await?)
}
async fn record_console_inventory(
    pool: &PgPool,
    actor: CheckContext,
    view: &str,
    count: usize,
) -> Result<(), Error> {
    if count != 0 {
        record_console_view(
            pool,
            actor,
            Uuid::now_v7(),
            view,
            serde_json::json!({ "selector_count": count }),
        )
        .await
        .map_err(|_| Error::Unavailable)?;
    }
    Ok(())
}

fn connected(view: &AgentView, op: Operation, now: SystemTime) -> bool {
    view.owner_epoch > 0
        && view.current_owner
        && now
            .duration_since(view.last_contact)
            .is_ok_and(|age| age < Duration::from_secs(30))
        && view.operations.iter().filter(|(o, _)| *o == op).count() == 1
        && view.operations.contains(&(op, 1))
}
struct Section {
    title: String,
    source: String,
    freshness: String,
    observed_at: Option<String>,
    state: String,
    revision: String,
    records: Vec<DisplayRecord>,
    operation: &'static str,
    can_query: bool,
}
struct DisplayRecord {
    name: String,
    fields: Vec<(String, String)>,
}
#[derive(Template)]
#[template(path = "page.html", config = "src/console/templates/askama.toml")]
struct Page {
    lang: &'static str,
    language_label: String,
    title: String,
    nav: Vec<panels::Link>,
    nav_label: String,
    sections: Vec<Section>,
    source_label: String,
    freshness_label: String,
    observed_at_label: String,
    revision_label: String,
    agent_label: String,
    target_label: String,
    show_target: bool,
    select_label: String,
    query_label: String,
    poll_label: String,
    skip: String,
    note: String,
    csrf: String,
    agent: String,
    target: String,
    path: String,
    poll: String,
    world_ops: Option<String>,
}
fn game_section(
    language: &str,
    actor: Uuid,
    q: &Selection,
    op: Operation,
    view: Option<AgentView>,
    now: SystemTime,
) -> Section {
    let mut section = Section {
        title: text(language, op.title()),
        source: text(language, "game-source"),
        freshness: text(language, "unknown"),
        observed_at: None,
        state: text(language, "unavailable"),
        revision: String::new(),
        records: vec![],
        operation: op.name(),
        can_query: false,
    };
    if let Some(agent) = q.agent.as_deref()
        && let Some(view) = view
        && connected(&view, op, now)
    {
        section.can_query = true;
        section.freshness = text(language, "unavailable");
        section.state = text(language, view.status.key());
        if matches!(view.status, QueryStatus::Succeeded)
            && let Some(result) = view.result
            && result.owner_epoch == view.owner_epoch
            && result.request_id.get_version_num() == 7
            && result.actor == actor
            && result.agent == agent
            && result.operation == op
            && result.target == q.target
            && q.request.is_none_or(|id| id == result.request_id)
            && let Ok(age) = now.duration_since(result.observed_at)
        {
            section.freshness = locale::seconds_ago(language, age.as_secs());
            section.observed_at = time::OffsetDateTime::from(result.observed_at)
                .format(&time::format_description::well_known::Rfc3339)
                .ok();
            section.state = text(
                language,
                if result.partial {
                    "game-result-partial"
                } else if age < Duration::from_secs(60) {
                    "fresh"
                } else {
                    "stale"
                },
            );
            section.revision = result.revision;
            section.records = result
                .records
                .into_iter()
                .take(200)
                .map(|r| DisplayRecord {
                    name: match r.name {
                        RecordName::Text(name) => name,
                        RecordName::Label(key) => text(language, key),
                    },
                    fields: r
                        .fields
                        .into_iter()
                        .take(32)
                        .map(|f| {
                            let value = match f.value {
                                FieldValue::Text(value) => value,
                                FieldValue::Label(key) => text(language, key),
                            };
                            (text(language, f.label.key()), value)
                        })
                        .collect(),
                })
                .collect();
        }
    }
    section
}

async fn render<P: Permissions, C: Channel>(
    s: Arc<Console<P, C>>,
    context: CheckContext,
    session: BrowserSession,
    language: &'static str,
    q: Selection,
    operations: &[Operation],
) -> Result<Response, Error> {
    if !s.enabled {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    q.validate()?;
    if q.target.is_some()
        && !operations
            .iter()
            .all(|op| matches!(op, Operation::World | Operation::Node))
    {
        let error = GameReadError::InvalidTarget;
        return Ok(locale::error_page(
            language,
            error.status(),
            text(language, error.key()),
        ));
    }
    s.permissions.navigation(context).await?;
    for op in operations {
        s.permissions.check(context, *op).await?;
    }
    let mut sections = Vec::new();
    for op in operations {
        let view = if let Some(agent) = &q.agent {
            s.channel
                .read(context.account, agent, *op, q.target.as_deref(), q.request)
                .await
                .ok()
        } else {
            None
        };
        let request_id = view
            .as_ref()
            .and_then(|view| view.result.as_ref())
            .map(|result| result.request_id);
        if view.as_ref().is_some_and(|view| view.result.is_some())
            && matches!(
                op,
                Operation::Worlds | Operation::World | Operation::Nodes | Operation::Node
            )
        {
            commands::audit_view_with_data(
                &s.pool,
                context,
                "console.topology.viewed",
                op.name(),
                serde_json::json!({"agent": q.agent, "target": q.target, "request_id": request_id}),
            )
            .await
            .map_err(|_| Error::Unavailable)?;
        }
        if *op == Operation::World
            && let Some(result) = view.as_ref().and_then(|view| view.result.as_ref())
        {
            commands::view_audit(
                &s.pool,
                context,
                "console.world.detail_viewed",
                &result.request_id.to_string(),
            )
            .await
            .map_err(|_| Error::Unavailable)?;
        }
        let section = game_section(language, context.account, &q, *op, view, SystemTime::now());
        if let (Some(request_id), Some(_)) = (request_id, &section.observed_at) {
            record_console_view(
                &s.pool,
                context,
                request_id,
                op.name(),
                serde_json::json!({"agent": q.agent, "target": q.target}),
            )
            .await
            .map_err(|_| Error::Unavailable)?;
        }
        sections.push(section);
    }
    if operations.contains(&Operation::Overview) {
        let auth = rbac::Authorizer::new(
            s.pool.clone(),
            web::PortalIdentity::configured(s.pool.clone()),
        );
        let metrics = async {
            if auth
                .check(context, Permission::AdminAnalyticsView)
                .await
                .is_ok()
            {
                Some(dashboard::section(&s.pool, language).await)
            } else {
                None
            }
        };
        let binding = async {
            if auth
                .check(context, Permission::ReadPlayerdataBindingAlerts)
                .await
                .is_ok()
            {
                let (alarms, creation) = tokio::join!(
                    alerts::section(&s.pool, language),
                    character_creation::section(&s.pool, language),
                );
                (Some(alarms), Some(creation))
            } else {
                (None, None)
            }
        };
        let (metrics, (alarms, creation)) = tokio::join!(metrics, binding);
        for (view, section) in [
            ("dashboard.metrics", metrics),
            ("dashboard.binding_alerts", alarms),
            ("dashboard.character_creation", creation),
        ] {
            let Some(section) = section else { continue };
            if section.state == text(language, "fresh") {
                record_console_view(
                    &s.pool,
                    context,
                    Uuid::now_v7(),
                    view,
                    serde_json::Value::Null,
                )
                .await
                .map_err(|_| Error::Unavailable)?;
            }
            sections.push(section);
        }
    }
    let mut nav = navigation(&s.permissions, context, language).await;
    if crate::control::Config::from_env().enabled
        && (s
            .permissions
            .check(context, Operation::Worlds)
            .await
            .is_ok()
            || s.permissions.check(context, Operation::Nodes).await.is_ok())
    {
        nav.push(panels::Link {
            url: format!("/{language}/admin/console/worlds"),
            label: text(language, "live-worlds-title"),
        });
    }

    if integrity::visible(&s.pool, context, s.enabled).await {
        nav.push(panels::Link {
            url: format!("/console/integrity?lang={language}"),
            label: text(language, "integrity-title"),
        });
    }
    if s.enabled && integrity_rules::visible(&s.pool, context).await {
        nav.push(panels::Link {
            url: format!("/console/integrity/rules?lang={language}"),
            label: text(language, "integrity-rules-title"),
        });
    }
    if commands::visible(&s.pool, context).await {
        nav.push(panels::Link {
            url: format!("/console/commands?lang={language}"),
            label: text(language, "commands-title"),
        });
    }
    if s.permissions
        .check(context, Operation::Worlds)
        .await
        .is_ok()
    {
        nav.push(panels::Link {
            url: format!("/admin/{language}/world-directories"),
            label: text(language, "world-directories"),
        });
    }
    let op = operations[0];
    let path = format!("/console/{}", op.page());
    let poll = format!(
        "{path}?lang={language}{}{}{}",
        q.agent
            .as_ref()
            .map(|a| format!("&agent={a}"))
            .unwrap_or_default(),
        q.target
            .as_ref()
            .map(|t| format!("&target={t}"))
            .unwrap_or_default(),
        q.request
            .map(|id| format!("&request={id}"))
            .unwrap_or_default()
    );
    let csrf = session.csrf_token().await.map_err(|_| Error::Unavailable)?;
    Ok(oteryn_web::render(&Page {
        lang: language,
        language_label: text(language, "language"),
        title: text(language, op.page()),
        nav,
        nav_label: oteryn_ui::text(language, Panel::Gm.label()),
        sections,
        source_label: text(language, "source"),
        freshness_label: text(language, "freshness"),
        observed_at_label: text(language, "game-observed-at"),
        revision_label: text(language, "revision"),
        agent_label: text(language, "agent"),
        target_label: text(language, "target"),
        show_target: !matches!(op, Operation::Agents | Operation::AnalyticsCatalog),
        select_label: text(language, "select"),
        query_label: text(language, "query"),
        poll_label: text(language, "poll"),
        skip: text(language, "skip"),
        note: text(language, "note"),
        csrf,
        agent: q.agent.unwrap_or_default(),
        world_ops: world_ops_label(
            op,
            q.target.as_deref(),
            crate::control::Config::from_env().enabled,
            language,
        ),
        target: q.target.unwrap_or_default(),
        path,
        poll,
    }))
}
fn world_ops_link(op: Operation, target: Option<&str>, enabled: bool) -> bool {
    enabled && op == Operation::World && target.is_some()
}

#[cfg(test)]
#[test]
fn adm2_world_detail_links_to_operations() {
    assert!(world_ops_link(Operation::World, Some("world-a"), true));
    assert!(!world_ops_link(Operation::Worlds, None, true));
    assert!(!world_ops_link(Operation::World, Some("world-a"), false));
}

fn world_ops_label(
    op: Operation,
    target: Option<&str>,
    enabled: bool,
    language: &str,
) -> Option<String> {
    world_ops_link(op, target, enabled).then(|| text(language, "world-ops-title"))
}

#[test]
fn adm2_world_detail_exposes_ops_entry_in_both_locales() {
    for language in ["en", "pl"] {
        assert_eq!(
            world_ops_label(Operation::World, Some("alpha"), true, language),
            Some(text(language, "world-ops-title"))
        );
        assert!(world_ops_label(Operation::Worlds, None, true, language).is_none());
        assert!(world_ops_label(Operation::World, Some("alpha"), false, language).is_none());
    }
}

macro_rules! page_handler {
    ($name:ident, $base:expr, $detail:expr) => {
        async fn $name<P: Permissions, C: Channel>(
            State(s): State<Arc<Console<P, C>>>,
            Extension(context): Extension<CheckContext>,
            Extension(session): Extension<BrowserSession>,
            headers: HeaderMap,
            chrome: Option<Extension<oteryn_ui::Chrome>>,
            Query(mut q): Query<Selection>,
        ) -> Result<Response, Error> {
            if q.agent.as_deref() == Some("") {
                q.agent = None;
            }
            if q.target.as_deref() == Some("") {
                q.target = None;
            }
            let op = if q.target.is_some() { $detail } else { $base };
            let language = lang(&headers, chrome.as_deref(), &q);
            render(s, context, session, language, q, &[op]).await
        }
    };
}
page_handler!(dashboard_page, Operation::Overview, Operation::Overview);
page_handler!(agents_page, Operation::Agents, Operation::Agents);
page_handler!(
    analytics_catalog_page,
    Operation::AnalyticsCatalog,
    Operation::AnalyticsCatalog
);
page_handler!(worlds_page, Operation::Worlds, Operation::World);
page_handler!(nodes_page, Operation::Nodes, Operation::Node);
async fn database_page<P: Permissions, C: Channel>(
    State(s): State<Arc<Console<P, C>>>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    headers: HeaderMap,
    chrome: Option<Extension<oteryn_ui::Chrome>>,
    Query(mut q): Query<Selection>,
) -> Result<Response, Error> {
    if q.agent.as_deref() == Some("") {
        q.agent = None;
    }
    if q.target.as_deref() == Some("") {
        q.target = None;
    }
    render(
        s,
        context,
        session,
        lang(&headers, chrome.as_deref(), &q),
        q,
        &[Operation::Database, Operation::Migrations],
    )
    .await
}
async fn submit<P: Permissions, C: Channel>(
    State(s): State<Arc<Console<P, C>>>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    uri: axum::http::Uri,
    Form(form): Form<QueryForm>,
) -> Result<Response, Error> {
    if !s.enabled {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    let target = form.target.filter(|s| !s.is_empty());
    let q = Selection {
        agent: Some(form.agent.clone()),
        target: target.clone(),
        request: None,
        lang: Some(form.lang.clone()),
    };
    q.validate()?;
    if uri.path() != format!("/console/{}", form.operation.page()) {
        return Err(Error::Invalid);
    }
    if matches!(form.operation, Operation::World | Operation::Node) != target.is_some() {
        let language = if form.lang == "en" { "en" } else { "pl" };
        let error = GameReadError::InvalidTarget;
        return Ok(locale::error_page(
            language,
            error.status(),
            text(language, error.key()),
        ));
    }
    s.permissions.check(context, form.operation).await?;
    let view = s
        .channel
        .read(
            context.account,
            &form.agent,
            form.operation,
            target.as_deref(),
            None,
        )
        .await?;
    if !connected(&view, form.operation, SystemTime::now()) {
        return Err(Error::Unavailable);
    }
    let id = s
        .channel
        .enqueue(
            context,
            &session,
            &form.agent,
            form.operation,
            target.as_deref(),
        )
        .await?;
    if id.get_version_num() != 7 {
        return Err(Error::Unavailable);
    }
    Ok(Redirect::to(&format!(
        "/console/{}?lang={}&agent={}&target={}&request={id}",
        form.operation.page(),
        form.lang,
        form.agent,
        target.unwrap_or_default()
    ))
    .into_response())
}

#[cfg(test)]
#[path = "dashboard_tests.rs"]
mod tests;

pub mod enforcement;

mod log_search;
mod node_telemetry;
