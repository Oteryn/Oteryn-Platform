//! Staff surface. Authentication adapters are trusted server configuration, never request data.
use crate::staff_actions;
use crate::{
    audit::{self, AuditContext, Entry},
    hireling_status,
    rbac::{
        AccountState, AccountStateReader, AccountStateUnavailable, Authorizer, Change,
        CheckContext, Error, Permission,
        privileged_grants::{self, PendingGrant},
    },
};
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{OriginalUri, Path, Query, Request, State},
    http::{Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use oteryn_ui::panels::{self, Panel as PanelKind};
use oteryn_web::session::{BrowserSession, SessionLayer, SessionMutationDeadline};
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;
use std::{future::Future, sync::Arc};
use uuid::Uuid;

#[path = "staff_web.rs"]
mod invitations;

/// Staff invitation acceptance without the environment-driven panel router.
#[cfg(test)]
pub(crate) fn invitation_acceptance_router(pool: PgPool, config: PanelConfig) -> Router {
    invitations::acceptance_router(pool, config)
}

mod public_projections;
#[path = "registration_policy.rs"]
mod registration_policy;

#[path = "incidents/mod.rs"]
mod incidents;

#[derive(Debug, Clone, Copy)]
pub struct StaffIdentity {
    pub account: Uuid,
    pub mfa_satisfied: bool,
}
/// Resolve only from the validated server-side browser session.
pub trait StaffSession: Clone + Send + Sync + 'static {
    fn resolve(
        &self,
        session: &BrowserSession,
    ) -> impl Future<Output = Option<StaffIdentity>> + Send;
}
#[derive(Debug, Clone)]
pub struct PendingAuthentication;
impl StaffSession for PendingAuthentication {
    async fn resolve(&self, _session: &BrowserSession) -> Option<StaffIdentity> {
        None
    }
}
impl AccountStateReader for PendingAuthentication {
    async fn state(&self, _: Uuid) -> Result<AccountState, AccountStateUnavailable> {
        Ok(AccountState::Unknown)
    }
}
/// Identity read from the validated browser session and current account/MFA stores.
#[derive(Debug, Clone)]
pub struct PortalIdentity {
    pool: PgPool,
    mfa: Option<oteryn_identity::mfa::Mfa>,
}
impl PortalIdentity {
    pub fn configured(pool: PgPool) -> Self {
        Self::configured_from(pool, &|key| std::env::var(key).ok())
    }
    /// [`Self::configured`] reading its configuration through `lookup`.
    pub fn configured_from(pool: PgPool, lookup: &dyn Fn(&str) -> Option<String>) -> Self {
        let mfa = oteryn_identity::mfa::Mfa::configured_from(pool.clone(), lookup).ok();
        Self { pool, mfa }
    }
}
impl StaffSession for PortalIdentity {
    async fn resolve(&self, session: &BrowserSession) -> Option<StaffIdentity> {
        let account = session.account_id().await?;
        let key =
            oteryn_web::session::SessionKey::<String>::new(oteryn_identity::mfa::SESSION_GRANT_KEY);
        let mfa_satisfied =
            if let (Some(mfa), Ok(Some(grant))) = (&self.mfa, session.get(key).await) {
                mfa.enrolled(account).await.unwrap_or(false)
                    && mfa.satisfied(account, &grant).await.unwrap_or(false)
            } else {
                false
            };
        Some(StaffIdentity {
            account,
            mfa_satisfied,
        })
    }
}
impl AccountStateReader for PortalIdentity {
    async fn authenticated_in(
        &self,
        connection: &mut sqlx::PgConnection,
        context: CheckContext,
    ) -> Result<bool, AccountStateUnavailable> {
        let Some(proof) = context.session_proof else {
            return Ok(false);
        };
        crate::rbac::durable_session_in(connection, context.account, proof).await
    }

    async fn state_in(
        &self,
        connection: &mut sqlx::PgConnection,
        account: Uuid,
    ) -> Result<AccountState, AccountStateUnavailable> {
        let state: Option<(String, bool)> = sqlx::query_as(
            "SELECT status,email_verified_at IS NOT NULL FROM accounts WHERE id=$1 FOR SHARE",
        )
        .bind(account)
        .fetch_optional(connection)
        .await
        .map_err(|_| AccountStateUnavailable)?;
        Ok(match state {
            Some((status, true)) if status == "active" => AccountState::Active,
            Some(_) => AccountState::Disabled,
            None => AccountState::Unknown,
        })
    }
    async fn state(&self, account: Uuid) -> Result<AccountState, AccountStateUnavailable> {
        let state: Option<(String, bool)> =
            sqlx::query_as("SELECT status,email_verified_at IS NOT NULL FROM accounts WHERE id=$1")
                .bind(account)
                .fetch_optional(&self.pool)
                .await
                .map_err(|_| AccountStateUnavailable)?;
        Ok(match state {
            Some((status, true)) if status == "active" => AccountState::Active,
            Some(_) => AccountState::Disabled,
            None => AccountState::Unknown,
        })
    }
}
#[derive(Debug, Clone, Default)]
pub struct PanelConfig {
    pub admin_panel: bool,
    pub host: String,
}
impl PanelConfig {
    pub fn configured() -> Result<Self, Box<dyn std::error::Error>> {
        config_from_env()
    }

    pub fn matches_host(&self, headers: &axum::http::HeaderMap) -> bool {
        self.admin_panel && oteryn_web::staff_host::matches(headers, &self.host)
    }

    fn landing_url(&self) -> Option<String> {
        self.admin_panel
            .then(|| format!("{}/admin", self.csrf_origin()))
    }

    pub fn matches_authority(&self, authority: &str) -> bool {
        oteryn_web::staff_host::canonical_authority(authority)
            .is_some_and(|host| host.eq_ignore_ascii_case(&self.host))
    }

    pub fn csrf_origin(&self) -> String {
        match https_authority(&self.host) {
            Some((host, 443)) => format!("https://{}", host.to_ascii_lowercase()),
            Some((host, port)) => format!("https://{}:{port}", host.to_ascii_lowercase()),
            None => String::new(),
        }
    }
}

fn https_authority(value: &str) -> Option<(&str, u16)> {
    let authority = value.parse::<axum::http::uri::Authority>().ok()?;
    let (host, suffix) = value.split_at(authority.host().len());
    if value.contains('@') || host.is_empty() {
        return None;
    }
    let port = if suffix.is_empty() {
        443
    } else {
        authority.port_u16()?
    };
    Some((host, port))
}

pub(crate) struct Panel<I, A> {
    config: PanelConfig,
    /// Set for feature routes wrapped by [`guarded`]; the panel itself picks per path.
    required: Vec<Permission>,
    use_any_permission: bool,
    players_enabled: bool,
    grant_confirmation: bool,
    invitation_key: Option<crate::rbac::staff::InvitationKey>,
    identity: I,
    pub(crate) auth: Arc<Authorizer<A>>,
    pub(crate) pool: PgPool,
}

pub(crate) const DATA_BROWSER_FLAG: &str = "OTERYN_ADMIN_DATA_BROWSER";
pub(crate) fn config_from_env() -> Result<PanelConfig, Box<dyn std::error::Error>> {
    config_from(&|key| std::env::var(key).ok())
}

pub(crate) fn config_from(
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<PanelConfig, Box<dyn std::error::Error>> {
    let enabled = lookup("OTERYN_ADMIN_PANEL").is_some_and(|v| v == "true");
    let host = if enabled {
        let host = lookup("OTERYN_ADMIN_HOST").unwrap_or_default();
        oteryn_web::staff_host::canonical_authority(&host).ok_or("invalid admin host")?
    } else {
        String::new()
    };
    Ok(PanelConfig {
        admin_panel: enabled,
        host,
    })
}

/// Links to other staff routes composed by the portal.
#[derive(Clone, Copy)]
pub(crate) struct PortalNavigation {
    reports_enabled: bool,
    console_enabled: bool,
    pub(crate) tickets_enabled: bool,
    commerce_enabled: bool,
    season_pass_publication: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct PrivilegedGrantsEnabled;

pub fn configured_router(
    pool: PgPool,
    season_pass_publication: bool,
) -> Result<Router, Box<dyn std::error::Error>> {
    let reports_enabled = std::env::var("OTERYN_REPORTS_ENABLED").as_deref() == Ok("true")
        && std::env::var("OTERYN_REPORTS_PENDING_LIMIT").map_or(true, |v| {
            v.parse::<u8>().is_ok_and(|n| (1..=20).contains(&n))
        })
        && std::env::var("OTERYN_REPORTS_UNJUSTIFIED_LIMIT")
            .map_or(true, |v| v.parse::<u8>().is_ok_and(|n| n > 0));
    let config = config_from_env()?;
    let router = panel_router(
        pool.clone(),
        config.clone(),
        PortalIdentity::configured(pool.clone()),
        PortalIdentity::configured(pool.clone()),
        std::env::var("OTERYN_ADMIN_PLAYERS").is_ok_and(|value| value == "true"),
        crate::console::access::enabled(),
    );
    let router = router.merge(invitations::acceptance_router(pool.clone(), config.clone()));
    let router = router.merge(character_services_router(pool.clone(), config));
    let router = router.merge(crate::errors::configured_router(pool.clone())?);
    let router = router.merge(crate::newsletter::configured_router(pool)?);
    let router = if std::env::var("OTERYN_ADMIN_PRIVILEGED_GRANTS").as_deref() == Ok("true") {
        router.layer(Extension(PrivilegedGrantsEnabled))
    } else {
        router
    };
    Ok(router.layer(Extension(PortalNavigation {
        reports_enabled,
        console_enabled: crate::console::access::enabled(),
        tickets_enabled: std::env::var("OTERYN_SUPPORT_TICKETS").as_deref() == Ok("true"),
        commerce_enabled: std::env::var("OTERYN_ADMIN_COMMERCE").as_deref() == Ok("true"),
        season_pass_publication,
    })))
}

fn character_services_router(pool: PgPool, config: PanelConfig) -> Router {
    Router::new()
        .route(
            "/{lang}/admin/character-services",
            get(character_services_status),
        )
        .route_layer(middleware::from_fn_with_state(
            SessionLayer::new(pool.clone()),
            oteryn_web::session::middleware,
        ))
        .route_layer(middleware::from_fn_with_state((config, true), host_guard))
        .with_state(pool)
}

async fn character_services_status(
    State(pool): State<PgPool>,
    Path(lang): Path<String>,
    Extension(session): Extension<BrowserSession>,
) -> Response {
    let grant = session
        .get(oteryn_web::session::SessionKey::<String>::new(
            oteryn_identity::mfa::SESSION_GRANT_KEY,
        ))
        .await
        .ok()
        .flatten();
    oteryn_characters::services::operator_status(&pool, session.account_id().await, grant, &lang)
        .await
}

/// [`guarded`] with the panel's environment configuration and the server-side
/// authentication adapters used by [`configured_router`].
pub fn configured_guard(
    routes: Router,
    pool: PgPool,
    permission: Permission,
) -> Result<Router, Box<dyn std::error::Error>> {
    configured_guard_from(routes, pool, permission, &|key| std::env::var(key).ok())
}

/// [`configured_guard`] reading its configuration through `lookup`.
pub fn configured_guard_from(
    routes: Router,
    pool: PgPool,
    permission: Permission,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Router, Box<dyn std::error::Error>> {
    configured_guard_with_permissions(routes, pool, &[permission], lookup)
}

/// Protect game sanction confirmation with the permissions required for Support issuance.
pub fn configured_enforcement_confirmation_guard(
    routes: Router,
    pool: PgPool,
) -> Result<Router, Box<dyn std::error::Error>> {
    configured_guard_all(routes, pool, GAME_ENFORCEMENT_CONFIRMATION_PERMISSIONS)
}

const GAME_ENFORCEMENT_CONFIRMATION_PERMISSIONS: &[Permission] = &[
    Permission::ManageSupportEnforcement,
    Permission::GameSanctionRead,
    Permission::GameSanctionEnforce,
];

/// Successful editorial uploads allowed per editor in a rolling minute.
pub const EDITORIAL_MEDIA_UPLOAD_QUOTA: (&str, i64) = ("editorial-media-upload", 10);

/// Bound the preliminary session check for a native media form. The normal
/// staff guard still validates the full CSRF token and audits rejected writes.
#[derive(Clone)]
pub struct MediaUploadPreflight {
    sessions: SessionLayer,
    pool: PgPool,
    mfa_configured: bool,
}

impl std::fmt::Debug for MediaUploadPreflight {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MediaUploadPreflight")
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadBodyAccess {
    Short,
    Authorized,
    Denied,
    MfaRequired,
}

impl MediaUploadPreflight {
    pub fn configured_from(
        pool: PgPool,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let mut sessions = SessionLayer::new(pool.clone());
        sessions.csrf.trusted_origins = vec![config_from(lookup)?.csrf_origin()];
        let mfa_configured = PortalIdentity::configured_from(pool.clone(), lookup)
            .mfa
            .is_some();
        Ok(Self {
            sessions,
            pool,
            mfa_configured,
        })
    }

    pub async fn access(
        &self,
        headers: &axum::http::HeaderMap,
    ) -> Result<UploadBodyAccess, StatusCode> {
        oteryn_web::csrf::verify_origin(headers, &self.sessions.csrf.trusted_origins)?;
        if !headers.contains_key(header::ORIGIN) || !headers.contains_key(header::COOKIE) {
            return Ok(UploadBodyAccess::Short);
        }
        let mut tx = self.pool.begin().await.map_err(upload_preflight_error)?;
        sqlx::raw_sql("SET TRANSACTION READ ONLY; SET LOCAL lock_timeout='1s'; SET LOCAL statement_timeout='2s'")
            .execute(&mut *tx)
            .await
            .map_err(upload_preflight_error)?;
        let Some(session) =
            oteryn_web::session::signed_in_session(&self.sessions, &mut tx, headers)
                .await
                .map_err(upload_preflight_error)?
        else {
            return Ok(UploadBodyAccess::Short);
        };
        let Some(account) = session.account_id().await else {
            return Ok(UploadBodyAccess::Short);
        };
        let grant = session
            .get_in(&mut tx, mfa_grant_key())
            .await
            .map_err(upload_preflight_error)?;
        let Some(proof) = session_proof(&session, grant).await else {
            return Ok(UploadBodyAccess::MfaRequired);
        };
        if !self.mfa_configured
            || !crate::rbac::valid_durable_session_in(&mut tx, account, proof, None)
                .await
                .map_err(upload_preflight_error)?
        {
            return Ok(UploadBodyAccess::MfaRequired);
        }
        for permission in [Permission::Access, Permission::ManageMedia] {
            match Authorizer::<PortalIdentity>::check_permission(&mut tx, account, permission).await
            {
                Ok(()) => {}
                Err(Error::Storage(error)) => return Err(upload_preflight_error(error)),
                Err(_) => return Ok(UploadBodyAccess::Denied),
            }
        }
        tx.commit().await.map_err(upload_preflight_error)?;
        Ok(UploadBodyAccess::Authorized)
    }
}

fn upload_preflight_error(error: sqlx::Error) -> StatusCode {
    match error {
        sqlx::Error::Protocol(message) if message == "invalid session cookie" => {
            StatusCode::BAD_REQUEST
        }
        sqlx::Error::Database(error)
            if matches!(error.code().as_deref(), Some("55P03" | "57014")) =>
        {
            StatusCode::REQUEST_TIMEOUT
        }
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

fn configured_guard_with_permissions(
    routes: Router,
    pool: PgPool,
    permissions: &[Permission],
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Router, Box<dyn std::error::Error>> {
    let identity = PortalIdentity::configured_from(pool.clone(), lookup);
    let auth = Authorizer::new(pool.clone(), identity.clone()).with_game_flags(
        crate::rbac::GamePermissionFlags {
            enabled: (matches!(
                permissions,
                [Permission::GameWorldRead | Permission::GameSanctionRead]
            ) && lookup("OTERYN_ADMIN_CONSOLE").as_deref() == Some("true"))
                || (permissions == GAME_ENFORCEMENT_CONFIRMATION_PERMISSIONS
                    && lookup("PORTAL_GAME_ENFORCEMENT_ENABLED").as_deref() == Some("true")),
            deploy: false,
        },
    );
    Ok(guarded_with_authorizer(
        routes,
        pool,
        config_from(lookup)?,
        identity,
        auth,
        permissions,
    ))
}

pub(super) fn configured_guard_all(
    routes: Router,
    pool: PgPool,
    permissions: &[Permission],
) -> Result<Router, Box<dyn std::error::Error>> {
    configured_guard_with_permissions(routes, pool, permissions, &|key| std::env::var(key).ok())
}

/// Wrap feature routes mounted under `/admin/...` in the panel's guard: admin host,
/// browser session with CSRF, staff MFA, `Permission::Access` and `permission`.
/// Refusals are audited like panel refusals. Handlers read the checked
/// [`CheckContext`] and [`crate::rbac::MutationAuthorization`] from request extensions.
/// Mutations recheck after resource locks and retain their transaction through commit.
pub fn guarded<I: StaffSession, A: AccountStateReader + 'static>(
    routes: Router,
    pool: PgPool,
    config: PanelConfig,
    identity: I,
    accounts: A,
    permission: Permission,
) -> Router {
    guarded_with_permissions(routes, pool, config, identity, accounts, &[permission])
}

fn guarded_with_permissions<I: StaffSession, A: AccountStateReader + 'static>(
    routes: Router,
    pool: PgPool,
    config: PanelConfig,
    identity: I,
    accounts: A,
    permissions: &[Permission],
) -> Router {
    let auth = Authorizer::new(pool.clone(), accounts);
    guarded_with_authorizer(routes, pool, config, identity, auth, permissions)
}

fn guarded_with_authorizer<I: StaffSession, A: AccountStateReader + 'static>(
    routes: Router,
    pool: PgPool,
    config: PanelConfig,
    identity: I,
    auth: Authorizer<A>,
    permissions: &[Permission],
) -> Router {
    guarded_with_permission_mode(routes, pool, config, identity, auth, (permissions, false))
}

pub(crate) fn configured_guard_any_from(
    routes: Router,
    pool: PgPool,
    permissions: &[Permission],
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Router, Box<dyn std::error::Error>> {
    let identity = PortalIdentity::configured_from(pool.clone(), lookup);
    Ok(guarded_any(
        routes,
        pool,
        config_from(lookup)?,
        identity.clone(),
        identity,
        permissions,
    ))
}

pub(crate) fn guarded_any<I: StaffSession, A: AccountStateReader + 'static>(
    routes: Router,
    pool: PgPool,
    config: PanelConfig,
    identity: I,
    accounts: A,
    permissions: &[Permission],
) -> Router {
    let auth = Authorizer::new(pool.clone(), accounts);
    guarded_any_with(routes, pool, config, identity, auth, permissions)
}

pub(crate) fn guarded_any_with<I: StaffSession, A: AccountStateReader + 'static>(
    routes: Router,
    pool: PgPool,
    config: PanelConfig,
    identity: I,
    auth: Authorizer<A>,
    permissions: &[Permission],
) -> Router {
    guarded_with_permission_mode(routes, pool, config, identity, auth, (permissions, true))
}

fn guarded_with_permission_mode<I: StaffSession, A: AccountStateReader + 'static>(
    routes: Router,
    pool: PgPool,
    config: PanelConfig,
    identity: I,
    auth: Authorizer<A>,
    (permissions, use_any_permission): (&[Permission], bool),
) -> Router {
    let mut session = SessionLayer::new(pool.clone());
    if permissions.contains(&Permission::ManageSupportEnforcement) {
        session = session.with_bounded_refresh();
    }
    session.csrf.trusted_origins = vec![config.csrf_origin()];
    let state = Arc::new(Panel {
        config,
        required: permissions.to_vec(),
        use_any_permission,
        players_enabled: false,
        grant_confirmation: false,
        invitation_key: None,
        identity,
        auth: Arc::new(auth),
        pool,
    });
    guard_routes(routes, session, state)
}

fn guard_routes<I: StaffSession, A: AccountStateReader + 'static>(
    routes: Router,
    session: SessionLayer,
    state: Arc<Panel<I, A>>,
) -> Router {
    let admin_csrf = session.csrf.clone();
    routes
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            authenticate::<I, A>,
        ))
        .route_layer(middleware::from_fn_with_state(
            session,
            oteryn_web::session::middleware,
        ))
        .route_layer(axum::Extension(admin_csrf))
        .route_layer(middleware::from_fn_with_state(state, host::<I, A>))
}
/// Mount under `/admin`; host checks run before session or CSRF processing.
pub fn router<I: StaffSession, A: AccountStateReader + 'static>(
    pool: PgPool,
    config: PanelConfig,
    identity: I,
    accounts: A,
) -> Router {
    panel_router(pool, config, identity, accounts, false, false)
}

pub(crate) fn panel_router<I: StaffSession, A: AccountStateReader + 'static>(
    pool: PgPool,
    config: PanelConfig,
    identity: I,
    accounts: A,
    players_enabled: bool,
    console_enabled: bool,
) -> Router {
    panel_router_with_confirmation(
        pool,
        config,
        identity,
        accounts,
        players_enabled,
        console_enabled,
        oteryn_identity::navigation::sudo_enabled(),
    )
}

pub(crate) fn panel_router_with_confirmation<I: StaffSession, A: AccountStateReader + 'static>(
    pool: PgPool,
    config: PanelConfig,
    identity: I,
    accounts: A,
    players_enabled: bool,
    console_enabled: bool,
    grant_confirmation: bool,
) -> Router {
    let mut session = SessionLayer::new(pool.clone());
    session.csrf.trusted_origins = vec![config.csrf_origin()];
    let admin_csrf = session.csrf.clone();
    let invitation_key = config
        .admin_panel
        .then(invitations::configured_key)
        .flatten();
    let state = Arc::new(Panel {
        config,
        required: Vec::new(),
        use_any_permission: false,
        players_enabled,
        grant_confirmation,
        invitation_key,
        identity,
        auth: Arc::new(Authorizer::new(pool.clone(), accounts).with_game_flags(
            crate::rbac::GamePermissionFlags {
                enabled: console_enabled,
                deploy: false,
            },
        )),
        pool: pool.clone(),
    });
    Router::new()
        .route("/admin", get(page::<I, A>))
        .route(
            crate::client_build::PATH,
            get(crate::client_build::page::<I, A>),
        )
        .route("/admin/roles", get(page::<I, A>).post(change::<I, A>))
        .merge(crate::character_cases::web::routes::<I, A>())
        .merge(crate::world_operations::routes::<I, A>())
        .route("/admin/mail-outbox", get(crate::mail_ops::page::<I, A>))
        .route("/admin/native-login", get(crate::native_login::page))
        .route(
            "/admin/mail-outbox/retry",
            post(crate::mail_ops::retry::<I, A>),
        )
        .route(
            "/admin/mail-outbox/retry-kind",
            post(crate::mail_ops::retry_kind::<I, A>),
        )
        .route(
            "/admin/mail-outbox/cancel",
            post(crate::mail_ops::cancel::<I, A>),
        )
        .route(
            invitations::PATH,
            get(invitations::list::<I, A>).post(invitations::create::<I, A>),
        )
        .route(
            "/admin/roles/invitations/{id}/revoke",
            post(invitations::revoke::<I, A>),
        )
        .route(
            registration_policy::PATH,
            get(registration_policy::show::<I, A>).post(registration_policy::save::<I, A>),
        )
        .route(
            registration_policy::CONFIRM_PATH,
            axum::routing::post(registration_policy::confirm::<I, A>),
        )
        .merge(crate::data_browser::configured(&state))
        .merge(crate::system::routes(pool))
        .merge(crate::charts::routes(
            state.pool.clone(),
            std::env::var("OTERYN_ADMIN_CHARTS_EXTENDED_ENABLED")
                .is_ok_and(|value| value == "true"),
        ))
        .route("/admin/public-projections", get(public_projections::page))
        .route(
            "/admin/audit-evidence",
            get(crate::audit_evidence::page::<I, A>).post(crate::audit_evidence::export::<I, A>),
        )
        .route(
            "/admin/incidents",
            get(incidents::index::<I, A>).post(incidents::create::<I, A>),
        )
        .route("/admin/incidents/{id}", get(incidents::detail::<I, A>))
        .route("/admin/incidents/assign", post(incidents::assign::<I, A>))
        .merge(crate::operational_mail::http::routes::<I, A>())
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            authenticate::<I, A>,
        ))
        .route_layer(middleware::from_fn_with_state(
            session,
            oteryn_web::session::middleware,
        ))
        .route_layer(Extension(oteryn_web::csrf::LocalizedRefusal))
        .route_layer(axum::Extension(admin_csrf))
        .route_layer(middleware::from_fn_with_state(state.clone(), host::<I, A>))
        .with_state(state)
}
/// Compose adapters that must run before shared CSRF verification but after
/// the staff panel/host refusal boundary.
pub fn configured_host_boundary(router: Router) -> Result<Router, Box<dyn std::error::Error>> {
    configured_host_boundary_from(router, &|key| std::env::var(key).ok())
}
/// Configuration injection for applications mounting an outer request adapter.
pub fn configured_host_boundary_from(
    router: Router,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Router, Box<dyn std::error::Error>> {
    Ok(router.layer(middleware::from_fn_with_state(
        (config_from(lookup)?, false),
        host_guard,
    )))
}

async fn host<I: StaffSession, A: AccountStateReader>(
    State(s): State<Arc<Panel<I, A>>>,
    request: Request,
    next: Next,
) -> Response {
    host_guard(State((s.config.clone(), false)), request, next).await
}

/// Shared outer host boundary: reject before session, authorization or audit work.
/// Analytics opts into private cache headers; the existing panel keeps no-store.
pub(crate) async fn host_guard(
    State((config, private)): State<(PanelConfig, bool)>,
    request: Request,
    next: Next,
) -> Response {
    if !config.matches_host(request.headers()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut response = next.run(request).await;
    for (name, value) in [
        (
            "content-security-policy",
            "default-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'",
        ),
        (
            "strict-transport-security",
            "max-age=63072000; includeSubDomains",
        ),
        ("x-content-type-options", "nosniff"),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=()",
        ),
        (
            "cache-control",
            if private {
                "no-store, private"
            } else {
                "no-store"
            },
        ),
    ] {
        response
            .headers_mut()
            .insert(name, axum::http::HeaderValue::from_static(value));
    }
    let headers = response.headers_mut();
    if headers
        .get(header::REFERRER_POLICY)
        .is_none_or(|policy| policy != "no-referrer" && policy != "same-origin")
    {
        headers.insert(
            header::REFERRER_POLICY,
            axum::http::HeaderValue::from_static("strict-origin-when-cross-origin"),
        );
    }
    if private {
        response.headers_mut().insert(
            header::PRAGMA,
            axum::http::HeaderValue::from_static("no-cache"),
        );
    }
    response
}
/// Whether a path belongs to a staff route family, including localized routes.
pub fn staff_route_path(path: &str) -> bool {
    let path = path
        .strip_prefix("/en")
        .or_else(|| path.strip_prefix("/pl"))
        .filter(|tail| tail.starts_with('/'))
        .unwrap_or(path);
    path == "/admin"
        || path.starts_with("/admin/")
        || path == "/console"
        || path.starts_with("/console/")
}

/// Accept origin-relative destinations inside the staff route families.
pub fn admin_return_path(target: &str) -> Option<&str> {
    // Keep the session value within its storage budget even after JSON escaping.
    if target.len() > 4096
        || !target.bytes().all(|byte| byte.is_ascii_graphic())
        || target.contains('#')
    {
        return None;
    }
    let uri: axum::http::Uri = target.parse().ok()?;
    let path = uri.path();
    if uri.scheme().is_some() || uri.authority().is_some() || !staff_route_path(path) {
        return None;
    }
    let path = path.to_ascii_lowercase();
    if path.contains('\\') || ["%2f", "%5c", "%25"].iter().any(|esc| path.contains(esc)) {
        return None;
    }
    let path = path.replace("%2e", ".");
    (!path.split('/').any(|segment| matches!(segment, "." | ".."))).then_some(target)
}

#[derive(Deserialize)]
struct StaffRefusalLocale {
    lang: Option<String>,
}

#[derive(Template)]
#[template(path = "admin/mfa_refusal.html", config = "src/web_askama.toml")]
struct StaffMfaRefusal {
    lang: &'static str,
    title: String,
}

pub fn staff_mfa_refusal(request: &Request) -> Response {
    let locale = Query::<StaffRefusalLocale>::try_from_uri(request.uri()).ok();
    let lang = match locale
        .as_ref()
        .and_then(|Query(locale)| locale.lang.as_deref())
    {
        Some("pl") => "pl",
        Some("en") => "en",
        _ => page_language(request.headers(), request.extensions().get()),
    };
    let page = StaffMfaRefusal {
        lang,
        title: text(lang, "mfa"),
    };
    (
        [(header::CONTENT_LANGUAGE, lang)],
        oteryn_web::render_form_refusal(StatusCode::FORBIDDEN, &page),
    )
        .into_response()
}

async fn authenticate<I: StaffSession, A: AccountStateReader + 'static>(
    State(s): State<Arc<Panel<I, A>>>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(session) = request.extensions().get::<BrowserSession>() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Some(identity) = s.identity.resolve(session).await else {
        let target = request.uri().path_and_query().map(|value| value.as_str());
        if matches!(*request.method(), Method::GET | Method::HEAD)
            && let Some(target) = target.and_then(admin_return_path)
            && let Ok(query) = serde_urlencoded::to_string([("next", target)])
        {
            return Redirect::to(&format!("/login?{query}")).into_response();
        }
        return Redirect::to("/login?next=%2Fadmin").into_response();
    };
    if !identity.mfa_satisfied {
        return staff_mfa_refusal(&request);
    }
    let deadline = request
        .extensions()
        .get::<oteryn_web::session::SessionMutationDeadline>()
        .cloned();
    let grant = match read_request(
        deadline.as_ref(),
        session.get(oteryn_web::session::SessionKey::<String>::new(
            oteryn_identity::mfa::SESSION_GRANT_KEY,
        )),
    )
    .await
    {
        Ok(grant) => grant,
        Err(status) => return status.into_response(),
    };
    let proof = match (session.identity_hash().await, grant) {
        (Some(hash), Ok(Some(grant))) => {
            use sha2::{Digest, Sha256};
            hash.try_into()
                .ok()
                .map(|session_hash| crate::rbac::SessionProof {
                    session_hash,
                    grant_hash: Sha256::digest(grant.as_bytes()).into(),
                })
        }
        _ => None,
    };
    let context = CheckContext {
        account: identity.account,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: proof,
    };
    let panel_permissions: &[Permission] = match (request.uri().path(), request.method()) {
        (crate::client_build::PATH, _) => &[Permission::ManageDownloads],
        ("/admin/character-cases", _) => &[Permission::ManageSupportTickets],
        ("/admin/public-projections", _) => &[Permission::GameCatalogAccess],
        ("/admin/native-login", _) => &[Permission::ViewAudit],
        ("/admin/roles", _) => &[Permission::ManageRoles],
        ("/admin/mail-outbox", _) => &[Permission::MailView],
        ("/admin/mail-outbox/retry", _) => &[Permission::MailRetry],
        ("/admin/mail-outbox/retry-kind", _) => &[Permission::MailRetryBatch],
        ("/admin/mail-outbox/cancel", _) => &[Permission::MailCancel],
        (invitations::PATH, &Method::POST) => &[Permission::CreateStaffInvite],
        (path, &Method::POST) if path.starts_with("/admin/roles/invitations/") => {
            &[Permission::RevokeStaffInvite]
        }
        (registration_policy::PATH, &axum::http::Method::GET | &axum::http::Method::HEAD) => {
            &[Permission::ViewRegistrationPolicy]
        }
        (registration_policy::PATH | registration_policy::CONFIRM_PATH, _) => &[
            Permission::ManageRegistrationPolicy,
            Permission::ViewRegistrationPolicy,
        ],
        ("/admin/system" | "/admin/system/data", _) => &[Permission::ViewSystem],
        (crate::charts::PAGE | crate::charts::STYLESHEET, _) => &[Permission::AdminAnalyticsView],
        (path, _) if path.starts_with("/admin/charts/") => &[
            Permission::AdminAnalyticsView,
            Permission::AdminAnalyticsExport,
        ],
        ("/admin/audit-evidence", _) => &[Permission::ViewAudit],
        ("/admin/incidents/assign", _) => &[Permission::ManageRoles],
        (path, _) if path.starts_with("/admin/incidents") => &[Permission::ViewAudit],
        _ => &[],
    };
    let configured_permissions = s.required.as_slice();
    let permissions = if configured_permissions.is_empty() {
        panel_permissions
    } else {
        configured_permissions
    };
    let authorization = async {
        s.auth.check(context, Permission::Access).await?;
        if s.use_any_permission {
            s.auth.check_any(context, permissions).await?;
        } else {
            for &permission in permissions {
                s.auth.check(context, permission).await?;
            }
        }
        Ok::<_, Error>(())
    }
    .await;
    if let Err(error) = authorization {
        if matches!(error, Error::Storage(_)) {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        return match refusal(
            &s.pool,
            context.account,
            request.uri().path(),
            deadline.as_ref(),
        )
        .await
        {
            Ok(()) => StatusCode::FORBIDDEN.into_response(),
            Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        };
    }
    if configured_permissions.is_empty() && request.uri().path() == crate::charts::PAGE {
        let export = s
            .auth
            .check(context, Permission::AdminAnalyticsExport)
            .await
            .is_ok();
        request
            .extensions_mut()
            .insert(crate::charts::CanExport(export));
    }
    request.extensions_mut().insert(context);
    request
        .extensions_mut()
        .insert(crate::rbac::MutationAuthorization::new(s.auth.clone()));
    next.run(request).await
}
pub(crate) async fn staff_context(
    session: &BrowserSession,
    identity: StaffIdentity,
) -> CheckContext {
    let grant = session.get(mfa_grant_key()).await.ok().flatten();
    CheckContext {
        account: identity.account,
        require_staff_mfa: true,
        mfa_verified: identity.mfa_satisfied,
        session_proof: session_proof(session, grant).await,
    }
}

fn mfa_grant_key() -> oteryn_web::session::SessionKey<String> {
    oteryn_web::session::SessionKey::new(oteryn_identity::mfa::SESSION_GRANT_KEY)
}

async fn session_proof(
    session: &BrowserSession,
    grant: Option<String>,
) -> Option<crate::rbac::SessionProof> {
    use sha2::{Digest, Sha256};
    let grant = grant?;
    Some(crate::rbac::SessionProof {
        session_hash: session.identity_hash().await?.try_into().ok()?,
        grant_hash: Sha256::digest(grant.as_bytes()).into(),
    })
}

/// Presentation check for the shared account menu.
pub fn configured_dashboard_link(
    pool: PgPool,
) -> Result<Option<oteryn_web::chrome::StaffDashboard>, Box<dyn std::error::Error>> {
    let Some(url) = config_from_env()?.landing_url() else {
        return Ok(None);
    };
    let auth = Arc::new(Authorizer::new(
        pool.clone(),
        PortalIdentity::configured(pool),
    ));
    Ok(Some(oteryn_web::chrome::StaffDashboard {
        url,
        allows: Arc::new(move |account| {
            let auth = auth.clone();
            Box::pin(async move {
                auth.check(
                    CheckContext {
                        require_staff_mfa: false,
                        ..CheckContext::new(account)
                    },
                    Permission::Access,
                )
                .await
                .is_ok()
            })
        }),
    }))
}

pub(crate) async fn read_request<T>(
    deadline: Option<&SessionMutationDeadline>,
    read: impl Future<Output = T>,
) -> Result<T, StatusCode> {
    match deadline {
        Some(deadline) => deadline.read_request(read).await,
        None => Ok(read.await),
    }
}

pub(crate) async fn refusal(
    pool: &PgPool,
    actor: Uuid,
    target: &str,
    deadline: Option<&SessionMutationDeadline>,
) -> Result<(), Error> {
    let target = if target.starts_with(audit::EDITORIAL_PAGE_PATH_PREFIX) {
        audit::EDITORIAL_PAGE_ROUTE
    } else {
        target
    };
    let mut tx = match deadline {
        Some(deadline) => deadline.begin(pool).await?,
        None => pool.begin().await?,
    };
    audit::append(
        &mut tx,
        Entry {
            context: AuditContext {
                actor: Some(actor),
                request_id: Uuid::now_v7(),
            },
            action: "admin.access.denied",
            target,
            before: json!(null),
            after: json!({"allowed":false}),
        },
    )
    .await?;
    if deadline.is_some() && !oteryn_db::transaction::arm_commit(&mut tx, None).await? {
        return Err(sqlx::Error::PoolTimedOut.into());
    }
    tx.commit().await?;
    Ok(())
}
fn language_for(requested: Option<&str>, headers: &axum::http::HeaderMap) -> &'static str {
    match requested {
        Some("pl") => "pl",
        Some("en") => "en",
        _ => language(headers),
    }
}

pub(crate) async fn charge_staff_quota(
    pool: &PgPool,
    actor: Uuid,
    (name, limit): crate::staff_quotas::MinuteQuota,
) -> Result<Option<i64>, sqlx::Error> {
    let (count, retry_after): (i64, i64) = sqlx::query_as(
        "INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count)
         VALUES($1,sha256(uuid_send($2)),date_trunc('minute',statement_timestamp()),1)
         ON CONFLICT(limiter_name,key_hash,window_start) DO UPDATE
         SET count=least(web_rate_limits.count+1,$3+1)
         RETURNING count,greatest(1,ceil(extract(epoch FROM
           window_start + interval '1 minute' - statement_timestamp())))::bigint",
    )
    .bind(name)
    .bind(actor)
    .bind(limit)
    .fetch_one(pool)
    .await?;
    Ok((count > limit).then_some(retry_after))
}

pub(crate) fn language(headers: &axum::http::HeaderMap) -> &'static str {
    oteryn_web::Language::negotiate(headers).code()
}

pub(super) fn panel_language(headers: &axum::http::HeaderMap) -> &'static str {
    language(headers)
}
pub(crate) fn messages(
    lang: &str,
) -> Option<fluent_bundle::FluentBundle<fluent_bundle::FluentResource>> {
    let mut bundle = fluent_bundle::FluentBundle::new(vec![lang.parse().ok()?]);
    let resource = fluent_bundle::FluentResource::try_new(locale_source(lang).to_owned()).ok()?;
    bundle.add_resource(resource).ok()?;
    Some(bundle)
}

pub(crate) fn text(lang: &str, key: &str) -> String {
    messages(lang)
        .map(|bundle| message(&bundle, key))
        .unwrap_or_default()
}

pub(crate) fn message(
    bundle: &fluent_bundle::FluentBundle<fluent_bundle::FluentResource>,
    key: &str,
) -> String {
    bundle
        .get_message(key)
        .and_then(|m| m.value())
        .map(|p| bundle.format_pattern(p, None, &mut vec![]).into_owned())
        .unwrap_or_default()
}

pub(crate) fn locale_source(lang: &str) -> &'static str {
    if lang == "en" {
        include_str!("../../../templates/admin/en.ftl")
    } else {
        include_str!("../../../templates/admin/pl.ftl")
    }
}

/// Account-read composition status supplied by portal startup.
#[derive(Debug, Clone, Copy)]
pub struct AccountReadStatus {
    pub configured: bool,
    pub journal: ReadAvailability,
    pub coins: ReadAvailability,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadAvailability {
    Disabled,
    Unavailable,
    Ready,
}

impl ReadAvailability {
    pub fn from_source(enabled: bool, qualified: bool) -> Self {
        match (enabled, qualified) {
            (false, _) => Self::Disabled,
            (true, false) => Self::Unavailable,
            (true, true) => Self::Ready,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Disabled => "account-read-disabled",
            Self::Unavailable => "account-read-unavailable",
            Self::Ready => "account-read-ready",
        }
    }
}

#[derive(Template)]
#[template(path = "admin/roles.html", config = "src/web_askama.toml")]
struct Page {
    lang: &'static str,
    title: String,
    roles_label: String,
    reports_label: String,
    world_catalog_link: Option<(String, String)>,
    moderate_reports: bool,
    mail_link: Option<String>,
    client_build_link: Option<String>,
    world_daily_link: Option<String>,
    character_cases_link: Option<String>,
    projections_link: Option<String>,
    native_login_link: Option<String>,
    pages_link: Option<String>,
    account_reads: Option<AccountReadStatus>,
    optional_consents: bool,
    closure_link: Option<String>,
    incidents_link: Option<String>,
    operational_mail_link: Option<String>,
    players_label: String,
    operations_link: Option<String>,
    players: bool,
    registration_policy_label: Option<String>,
    errors_label: Option<String>,
    system_label: Option<String>,
    db_console_link: Option<(String, String)>,
    status_label: Option<String>,
    charts_label: String,
    can_view_charts: bool,
    newsletter_label: Option<String>,
    forum_label: Option<String>,
    editorial_links: Vec<(&'static str, String)>,
    section_links: Vec<(&'static str, String)>,
    privileged_grants: Option<Vec<PendingGrant>>,
    grants_enabled: bool,
    request_key: Uuid,
    grant_viewer: Uuid,
    next_grant: Option<Uuid>,
    enforcement_link: Option<String>,
    audit_link: Option<String>,
    downloads_link: Option<String>,
    audit_evidence_link: Option<String>,
    account_label: String,
    role_label: String,
    grant: String,
    can_grant: bool,
    can_revoke: bool,
    reason_label: String,
    reason_assignment: String,
    step_up_label: String,
    navigation: Vec<panels::Link>,
    revoke: String,
    csrf: String,
    roles: Vec<(Uuid, String)>,
    permission_revisions: String,
    manage: bool,
    invitations_label: Option<String>,
    next: Option<Uuid>,
    hireling_status: Option<hireling_status::Status>,
    translations: fluent_bundle::FluentBundle<fluent_bundle::FluentResource>,
}
impl Page {
    fn has_panel_link(&self, href: &str) -> bool {
        self.navigation.iter().any(|link| {
            link.url
                .split_once('?')
                .map_or(link.url.as_str(), |(path, _)| path)
                == href
        })
    }

    fn text(&self, key: &str) -> String {
        message(&self.translations, key)
    }

    fn can_approve(&self, grant: &PendingGrant) -> bool {
        self.grant_viewer != grant.requester && self.grant_viewer != grant.target
    }

    fn permission_catalog(&self) -> &'static [Permission] {
        Permission::ALL
    }

    fn referral_operations(&self) -> String {
        text(self.lang, "referral-operations")
    }

    fn hireling_text(&self, key: &str) -> String {
        message(&self.translations, key)
    }
}
const ROLE_PAGE_SIZE: i64 = 50;
#[derive(Deserialize, Default)]
struct RolePageQuery {
    after: Option<Uuid>,
    grant_after: Option<Uuid>,
    lang: Option<String>,
}
pub(crate) async fn role_page(
    pool: &PgPool,
    after: Option<Uuid>,
) -> Result<Vec<(Uuid, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id,key FROM roles WHERE ($1::uuid IS NULL OR id>$1) ORDER BY id LIMIT $2",
    )
    .bind(after)
    .bind(ROLE_PAGE_SIZE)
    .fetch_all(pool)
    .await
}
/// `role:revision` pairs for the edit form, so a replacement made from a page
/// rendered before another change to that role is refused.
async fn role_revisions(pool: &PgPool, roles: &[(Uuid, String)]) -> Result<String, sqlx::Error> {
    let ids: Vec<Uuid> = roles.iter().map(|(id, _)| *id).collect();
    let rows: Vec<(Uuid, time::OffsetDateTime, Vec<String>)> = sqlx::query_as(
        "SELECT id, updated_at, ARRAY(SELECT permission FROM role_permissions
                                      WHERE role_id = roles.id ORDER BY permission)
         FROM roles WHERE id = ANY($1) ORDER BY id",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|(id, updated_at, permissions)| {
            format!(
                "{id}:{}",
                crate::rbac::permission_revision(*id, *updated_at, permissions)
            )
        })
        .collect::<Vec<_>>()
        .join(" "))
}

/// The revision submitted for `role`. An absent list leaves the replacement
/// unconditional; a list without a well-formed entry for `role` is invalid.
fn submitted_revision(revisions: &str, role: Uuid) -> Result<Option<&str>, ()> {
    if revisions.is_empty() {
        return Ok(None);
    }
    for entry in revisions.split(' ') {
        let (id, revision) = entry.split_once(':').ok_or(())?;
        if revision.len() != 64
            || !revision
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(());
        }
        if id.parse::<Uuid>().map_err(|_| ())? == role {
            return Ok(Some(revision));
        }
    }
    Err(())
}
pub(crate) async fn holder_batch(
    pool: &PgPool,
    role: Uuid,
    excluded: Uuid,
    after: Option<Uuid>,
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar("SELECT account_id FROM account_roles WHERE role_id=$1 AND account_id<>$2 AND ($3::uuid IS NULL OR account_id>$3) ORDER BY account_id LIMIT $4")
        .bind(role).bind(excluded).bind(after).bind(ROLE_PAGE_SIZE).fetch_all(pool).await
}
async fn page<I: StaffSession, A: AccountStateReader>(
    State(s): State<Arc<Panel<I, A>>>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    navigation: Option<Extension<PortalNavigation>>,
    (account_reads, grant_flag): (
        Option<Extension<AccountReadStatus>>,
        Option<Extension<PrivilegedGrantsEnabled>>,
    ),
    (OriginalUri(uri), headers): (OriginalUri, axum::http::HeaderMap),
    Query(query): Query<RolePageQuery>,
) -> Response {
    let manage = match s.auth.check(context, Permission::ManageRoles).await {
        Ok(()) => true,
        Err(Error::Denied) => false,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    // Link the player-report queue for every grant the queue route accepts.
    let moderate_reports = if navigation.as_ref().is_some_and(|nav| nav.reports_enabled) {
        match s
            .auth
            .check_any(context, crate::support::Area::Reports.permissions())
            .await
        {
            Ok(()) => true,
            Err(Error::Denied) => false,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    } else {
        false
    };
    let support = match s
        .auth
        .check(context, Permission::ManageSupportTickets)
        .await
    {
        Ok(()) => true,
        Err(Error::Denied) => false,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let roles = if manage {
        match role_page(&s.pool, query.after).await {
            Ok(v) => v,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    } else {
        vec![]
    };
    let permission_revisions = match role_revisions(&s.pool, &roles).await {
        Ok(revisions) => revisions,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let can_revoke = manage && s.auth.check(context, Permission::GrantRoles).await.is_ok();
    let can_grant = s.grant_confirmation && can_revoke;
    let privileged_grants = if can_revoke && uri.path() == "/admin/roles" {
        match privileged_grants::requests(
            &s.pool,
            query.grant_after,
            ROLE_PAGE_SIZE,
            can_grant && grant_flag.is_some(),
        )
        .await
        {
            Ok(rows) => Some(rows),
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    } else {
        None
    };
    let next_grant = privileged_grants
        .as_ref()
        .filter(|rows| rows.len() == ROLE_PAGE_SIZE as usize)
        .and_then(|rows| rows.last())
        .map(|grant| grant.id);
    let csrf = match session.csrf_token().await {
        Ok(token) => token,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let lang = language_for(query.lang.as_deref(), &headers);
    let mail_link = match s.auth.check(context, Permission::MailView).await {
        Ok(()) => Some(text(lang, "mail-title")),
        Err(Error::Denied) => None,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let invitations_label = match (
        invitations::allowed(&s, context, Permission::ListStaffInvites).await,
        if s.invitation_key.is_some() {
            invitations::allowed(&s, context, Permission::CreateStaffInvite).await
        } else {
            Ok(false)
        },
    ) {
        (Ok(true), _) | (_, Ok(true)) => Some(text(lang, "invite-legacy-link")),
        (Ok(false), Ok(false)) => None,
        _ => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let registration_policy_label = match s
        .auth
        .check(context, Permission::ViewRegistrationPolicy)
        .await
    {
        Ok(()) => Some(text(lang, "registration-title")),
        Err(Error::Denied) => None,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let system_label = s
        .auth
        .check(context, Permission::ViewSystem)
        .await
        .ok()
        .map(|()| text(lang, "system-title"));
    let db_console_link = system_label
        .as_ref()
        .and_then(|_| db_console_url(std::env::var("OTERYN_ADMIN_DB_CONSOLE_URL").ok()))
        .map(|url| (url, text(lang, "db-console-link")));
    let mut editorial_links = Vec::new();
    for (permission, href, label) in [
        (Permission::ManageNews, "/admin/news", "cms-news"),
        (Permission::ManageEvents, "/admin/events", "cms-events"),
        (
            Permission::ManagePortalAnnouncements,
            "/admin/announcements",
            "cms-announcements",
        ),
    ] {
        match s.auth.check(context, permission).await {
            Ok(()) => editorial_links.push((href, text(lang, label))),
            Err(Error::Denied) => continue,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }
    let incidents_link = match s.auth.check(context, Permission::ViewAudit).await {
        Ok(()) => Some(text(lang, "incident-title")),
        Err(Error::Denied) => None,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let operational_mail_link = match crate::operational_mail::http::visible(&s.auth, context).await
    {
        Ok(visible) => visible.then(|| text(lang, "operational-mail-title")),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let hireling_status = if uri.path() == "/admin" {
        match s.auth.check(context, Permission::AdminAnalyticsView).await {
            Ok(()) => Some(hireling_status::Status::load(&s.pool).await),
            Err(Error::Denied) => None,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    } else {
        None
    };
    let client_build_link = match s.auth.check(context, Permission::ManageDownloads).await {
        Ok(()) => Some(text(lang, "build-title")),
        Err(Error::Denied) => None,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let world_daily_link = if navigation
        .as_ref()
        .is_some_and(|Extension(nav)| nav.console_enabled)
    {
        match s
            .auth
            .check_console_section(context, crate::console::Operation::Worlds)
            .await
        {
            Ok(()) => Some(text(lang, "world-daily")),
            Err(Error::Denied) => None,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    } else {
        None
    };
    let enforcement_link = match s
        .auth
        .check(context, Permission::ManageSupportEnforcement)
        .await
    {
        Ok(()) => Some(crate::support::web::text(lang, "enforcement")),
        Err(Error::Denied) => None,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let audit_link = if navigation.as_ref().is_some_and(|nav| nav.console_enabled)
        && s.auth.check_console_audit(context).await.is_ok()
    {
        Some(text(lang, "audit-link"))
    } else {
        None
    };
    let projections_link = match s.auth.check(context, Permission::GameCatalogAccess).await {
        Ok(()) => Some(text(lang, "public-projections-title")),
        Err(Error::Denied) => None,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let operations_link = match crate::world_operations::has_scope(&s.pool, context.account).await {
        Ok(true) => Some(text(lang, "ops-title")),
        Ok(false) => None,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let mut can_view_world = std::env::var("OTERYN_WORLD_ADMIN").as_deref() == Ok("true");
    if can_view_world {
        for permission in [
            Permission::GameCatalogAccess,
            Permission::ViewGameCatalogSnapshots,
        ] {
            match s.auth.check(context, permission).await {
                Ok(()) => continue,
                Err(Error::Denied) => {
                    can_view_world = false;
                    break;
                }
                Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
    }
    let world_catalog_link =
        can_view_world.then(|| (text(lang, "downloads-catalog"), text(lang, "world-catalog")));
    let auth = &s.auth;
    let link = |permission, label| async move {
        match auth.check(context, permission).await {
            Ok(()) => Ok(Some(text(lang, label))),
            Err(Error::Denied) => Ok(None),
            Err(_) => Err(StatusCode::SERVICE_UNAVAILABLE),
        }
    };
    let Ok(downloads_link) = link(Permission::ManageDownloads, "downloads-title").await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let audit_evidence_link = match s.auth.check(context, Permission::ViewAudit).await {
        Ok(()) => Some(text(lang, "audit-evidence-title")),
        Err(Error::Denied) => None,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let native_login_link = match s.auth.check(context, Permission::ViewAudit).await {
        Ok(()) => Some(text(lang, "native-login-title")),
        Err(Error::Denied) => None,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let pages_link = match s.auth.check(context, Permission::ManagePages).await {
        Ok(()) => Some(text(lang, "pages-link")),
        Err(Error::Denied) => None,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let closure_link = match s.auth.check(context, Permission::ViewAudit).await {
        Ok(()) => Some(text(lang, "account-closure-status")),
        Err(Error::Denied) => None,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let errors_label = s
        .auth
        .check(context, Permission::ViewPortalErrors)
        .await
        .ok()
        .map(|()| text(lang, "errors-title"));
    let status_label = s
        .auth
        .check(context, Permission::StatusView)
        .await
        .ok()
        .map(|()| crate::status::text(lang, "staff-title"));
    let can_view_charts = s
        .auth
        .check(context, Permission::AdminAnalyticsView)
        .await
        .is_ok();
    let newsletter_label = s
        .auth
        .check(context, Permission::NewsletterView)
        .await
        .is_ok()
        .then(|| crate::newsletter::label(lang, "title"));
    let forum_label = s
        .auth
        .check(context, Permission::ForumModerator)
        .await
        .ok()
        .map(|()| text(lang, "forum"));
    let mut section_links = match navigation {
        Some(Extension(nav)) => match section_links(&s.auth, context, nav, support, lang).await {
            Ok(links) => links,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        },
        None => Vec::new(),
    };
    match s.auth.check(context, Permission::ManageMarketplace).await {
        Ok(()) => section_links.push(bazaar_readiness_link(lang)),
        Err(Error::Denied) => {}
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    if oteryn_characters::services::operator_status_available(&s.pool, context.account).await {
        let path = if lang == "pl" {
            "/pl/admin/character-services"
        } else {
            "/en/admin/character-services"
        };
        section_links.push((path, text(lang, "character-service-operations")));
    }
    let mut registry = panels::Registry::default();
    for &(route, label, permission, flag) in crate::rbac::ADMIN_PANEL_SECTIONS {
        registry.register(
            flag.is_none_or(|key| std::env::var(key).as_deref() == Ok("true"))
                && s.auth.check(context, permission).await.is_ok(),
            panels::Entry {
                panel: PanelKind::Admin,
                route,
                label,
                permission: panels::Permission::Staff(permission.as_str()),
            },
        );
    }
    if std::env::var("OTERYN_ADMIN_ANALYTICS_PRESENT").as_deref() == Ok("true") {
        let analytics_auth = crate::analytics::web::view_authorizer(
            s.pool.clone(),
            PortalIdentity::configured(s.pool.clone()),
            true,
        );
        if let Some(permission) =
            crate::analytics::web::view_permission(&analytics_auth, context).await
        {
            registry.register(
                true,
                panels::Entry {
                    panel: PanelKind::Admin,
                    route: crate::analytics::web::OVERVIEW_ROUTE,
                    label: "ops-analytics",
                    permission: panels::Permission::Staff(permission.as_str()),
                },
            );
        }
    }
    if navigation.as_ref().is_some_and(|nav| nav.console_enabled) {
        let permissions = crate::console::PgPermissions {
            pool: s.pool.clone(),
            accounts: PortalIdentity::configured(s.pool.clone()),
        };
        if crate::console::landing_destination(&permissions, &s.pool, context, lang)
            .await
            .is_some()
        {
            registry.register(
                true,
                panels::Entry {
                    panel: PanelKind::Admin,
                    route: PanelKind::Gm.root(),
                    label: PanelKind::Gm.label(),
                    permission: panels::Permission::Staff(Permission::Access.as_str()),
                },
            );
        }
    }
    let Some(translations) = messages(lang) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let tr = |key| message(&translations, key);
    oteryn_web::render(&Page {
        section_links,
        privileged_grants,
        grants_enabled: can_grant && grant_flag.is_some(),
        request_key: Uuid::now_v7(),
        grant_viewer: context.account,
        next_grant,
        pages_link,
        lang,
        editorial_links,
        registration_policy_label,
        title: tr("title"),
        roles_label: tr("roles"),
        reports_label: tr("reports"),
        world_catalog_link,
        moderate_reports,
        mail_link,
        incidents_link,
        operational_mail_link,
        players_label: tr("players"),
        players: s.players_enabled && support,
        can_grant,
        can_revoke,
        reason_assignment: tr("role-reason-assignment"),
        reason_label: tr("role-reason"),
        step_up_label: tr("role-step-up"),
        navigation: registry
            .links(PanelKind::Admin, lang, |_| true)
            .into_iter()
            .map(|mut link| {
                if link.url == "/admin/roles" {
                    link.url = format!("/admin/roles?lang={lang}");
                }
                link
            })
            .collect(),
        errors_label,
        client_build_link,
        world_daily_link,
        character_cases_link: support.then(|| text(lang, "character-case-title")),
        projections_link,
        operations_link,
        native_login_link,
        account_reads: account_reads
            .filter(|_| uri.path() == "/admin")
            .map(|Extension(status)| status),
        optional_consents: oteryn_identity::consents::OptionalConfig::configured().enabled,
        closure_link,
        system_label,
        db_console_link,
        status_label,
        charts_label: crate::charts::nav_label(lang),
        can_view_charts,
        newsletter_label,
        forum_label,
        account_label: tr("account"),
        role_label: tr("role"),
        grant: tr("grant"),
        revoke: tr("revoke"),
        enforcement_link,
        audit_link,
        downloads_link,
        audit_evidence_link,
        csrf,
        next: (roles.len() == ROLE_PAGE_SIZE as usize)
            .then(|| roles.last().map(|r| r.0))
            .flatten(),
        roles,
        permission_revisions,
        manage,
        invitations_label,
        hireling_status,
        translations,
    })
}
/// External database console offered to staff who may view the system page.
/// Only an absolute https URL is accepted; anything else hides the link.
fn db_console_url(raw: Option<String>) -> Option<String> {
    let url = raw?.trim().to_owned();
    let rest = url.strip_prefix("https://")?;
    let host = rest.split('/').next().unwrap_or_default();
    (!host.is_empty()
        && !url.contains(|c: char| c.is_whitespace() || c == '"' || c == '<' || c == '>'))
    .then_some(url)
}

fn bazaar_readiness_link(lang: &str) -> (&'static str, String) {
    let path = if lang == "pl" {
        "/admin/pl/bazaar/readiness"
    } else {
        "/admin/en/bazaar/readiness"
    };
    (
        path,
        oteryn_bazaar::characters::http::text(lang, "readiness-title"),
    )
}

async fn section_links<A: AccountStateReader>(
    auth: &Authorizer<A>,
    context: CheckContext,
    nav: PortalNavigation,
    support: bool,
    lang: &'static str,
) -> Result<Vec<(&'static str, String)>, Error> {
    use crate::console::{self, Operation};
    let mut links = Vec::new();
    links.extend(crate::data_browser::navigation(auth, context, lang).await?);
    for (permission, href, label) in [
        (Permission::WikiAccess, "/admin/wiki", "cms-wiki"),
        (Permission::ManageMedia, "/admin/media", "cms-media"),
    ] {
        match auth.check(context, permission).await {
            Ok(()) => links.push((href, text(lang, label))),
            Err(Error::Denied) => (),
            Err(error) => return Err(error),
        }
    }
    if nav.console_enabled {
        for (area, href) in [
            ("players", "/admin/console/players"),
            ("access", "/admin/console/access"),
        ] {
            if let Some(permissions) = console::access::area_permissions(area) {
                match auth.check_any(context, permissions).await {
                    Ok(()) => links.push((href, console::access::tr(lang, area))),
                    Err(Error::Denied) => (),
                    Err(error) => return Err(error),
                }
            }
        }
        for (operation, href, label) in [
            (Operation::Overview, "/console/dashboard", "dashboard"),
            (Operation::Worlds, "/console/worlds", "worlds"),
            (Operation::Nodes, "/console/nodes", "nodes"),
            (Operation::Database, "/console/database", "database"),
        ] {
            match auth.check_console_section(context, operation).await {
                Ok(()) => links.push((href, console::text(lang, label))),
                Err(Error::Denied) => (),
                Err(error) => return Err(error),
            }
        }
    }
    if nav.season_pass_publication
        && match auth.check(context, Permission::PublishEvents).await {
            Ok(()) => true,
            Err(Error::Denied) => false,
            Err(error) => return Err(error),
        }
    {
        links.push((
            if lang == "pl" {
                "/pl/admin/pass/operator"
            } else {
                "/en/admin/pass/operator"
            },
            text(lang, "season-pass-operations"),
        ));
    }
    if nav.tickets_enabled && support {
        links.push((
            "/admin/support/tickets",
            crate::support::web::text(lang, "tickets"),
        ));
    }
    if nav.commerce_enabled {
        for permission in [
            Permission::ManagePremiumTime,
            Permission::ManageMarketplace,
            Permission::ReconcilePayments,
        ] {
            match auth.check(context, permission).await {
                Ok(()) => {
                    let label = if lang == "pl" { "Handel" } else { "Commerce" };
                    links.push(("/admin/commerce", label.into()));
                    break;
                }
                Err(Error::Denied) => (),
                Err(error) => return Err(error),
            }
        }
    }
    Ok(links)
}

#[derive(Deserialize)]
struct RoleForm {
    request_key: Option<Uuid>,
    #[serde(default)]
    account: Uuid,
    #[serde(default)]
    role: Uuid,
    action: String,
    #[serde(default)]
    key: String,
    #[serde(default)]
    permissions: String,
    #[serde(default)]
    permission_revisions: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    grant_request: Uuid,
    #[serde(default)]
    version: i32,
}
async fn change<I: StaffSession, A: AccountStateReader + 'static>(
    State(s): State<Arc<Panel<I, A>>>,
    Extension(context): Extension<CheckContext>,
    (grant_flag, Extension(authority), csrf): (
        Option<Extension<PrivilegedGrantsEnabled>>,
        Extension<crate::rbac::MutationAuthorization>,
        Option<Extension<oteryn_web::csrf::Verified>>,
    ),
    chrome: Option<Extension<oteryn_ui::Chrome>>,
    headers: axum::http::HeaderMap,
    form: Result<Form<RoleForm>, axum::extract::rejection::FormRejection>,
) -> Response {
    let localized = |status: StatusCode| {
        (
            status,
            oteryn_web::negotiate(&headers).text(&format!("error-{}-description", status.as_u16())),
        )
            .into_response()
    };
    let invalid = || localized(StatusCode::BAD_REQUEST);
    let standalone = chrome.is_none();
    let fallback = oteryn_ui::Registry::default().chrome(
        language(&headers),
        "/admin/roles",
        oteryn_ui::Account::Anonymous,
    );
    let chrome = chrome
        .as_ref()
        .map_or(&fallback, |Extension(chrome)| chrome);
    let Form(form) = match form {
        Ok(form) => form,
        Err(error) if error.status() == StatusCode::UNPROCESSABLE_ENTITY => {
            if standalone {
                return localized(StatusCode::UNPROCESSABLE_ENTITY);
            }
            return staff_actions::Error::Invalid.response(chrome);
        }
        Err(error) => return error.into_response(),
    };
    let csrf = csrf.map(|Extension(proof)| proof);
    if let Err(error) = staff_actions::verify_session(context, csrf) {
        return error.response(chrome);
    }
    let guard = staff_actions::Guard {
        actor: context,
        authority: &authority,
        csrf,
    };
    let result = match form.action.as_str() {
        "request-grant" | "approve-grant" | "decline-grant" | "withdraw-grant"
            if grant_flag.is_none() =>
        {
            return StatusCode::NOT_FOUND.into_response();
        }
        "request-grant" | "approve-grant" | "decline-grant" | "withdraw-grant"
            if !s.grant_confirmation =>
        {
            return staff_actions::Error::Forbidden.response(chrome);
        }
        "request-grant" | "approve-grant" | "approve-revoke" | "decline-revoke"
        | "decline-grant" | "withdraw-grant" | "withdraw-revoke" => {
            let reasons: &[&str] = match form.action.as_str() {
                "decline-revoke" => &[
                    staff_actions::ROLE_REASON,
                    "no_longer_needed",
                    "incorrect_request",
                ],
                "decline-grant" | "withdraw-grant" | "withdraw-revoke" => {
                    &["no_longer_needed", "incorrect_request"]
                }
                _ => &[staff_actions::ROLE_REASON],
            };
            let reason = match staff_actions::validated_code(&form.reason, reasons) {
                Ok(reason) => reason,
                Err(error) => return error.response(chrome),
            };
            if form.action == "request-grant" {
                s.auth
                    .request_privileged_change(
                        context,
                        form.account,
                        form.role,
                        reason,
                        form.request_key,
                        false,
                    )
                    .await
            } else {
                let review = match form.action.as_str() {
                    "withdraw-grant" => privileged_grants::Review::WithdrawGrant,
                    "withdraw-revoke" => privileged_grants::Review::WithdrawRevoke,
                    "decline-grant" => privileged_grants::Review::DeclineGrant,
                    "approve-revoke" => privileged_grants::Review::Revoke,
                    "decline-revoke" => privileged_grants::Review::DeclineRevoke,
                    _ => privileged_grants::Review::Grant,
                };
                s.auth
                    .review_privileged_change(
                        context,
                        form.grant_request,
                        form.version,
                        review,
                        reason,
                    )
                    .await
            }
        }
        "create" | "create-grant-role" | "set-permissions" => {
            let reason = if form.reason.trim().is_empty() {
                None
            } else {
                match staff_actions::validated_code(&form.reason, &[staff_actions::ROLE_REASON]) {
                    Ok(reason) => Some(reason),
                    Err(error) => return error.response(chrome),
                }
            };
            let permissions: Result<Vec<Permission>, _> = form
                .permissions
                .split(|c: char| c.is_whitespace() || c == ',')
                .filter(|value| !value.is_empty())
                .map(str::parse)
                .collect();
            let Ok(permissions) = permissions else {
                return invalid();
            };
            if form.action != "set-permissions"
                && (form.action == "create-grant-role")
                    != permissions.contains(&Permission::GrantRoles)
            {
                return StatusCode::FORBIDDEN.into_response();
            }
            if form.action == "set-permissions" {
                if form.role.is_nil() {
                    return invalid();
                }
                let Ok(revision) = submitted_revision(&form.permission_revisions, form.role) else {
                    return invalid();
                };
                s.auth
                    .change_from_panel_with_reason(
                        context,
                        Uuid::now_v7(),
                        Change::SetPermissions {
                            role: form.role,
                            permissions: &permissions,
                        },
                        reason,
                        s.grant_confirmation,
                        revision,
                    )
                    .await
            } else {
                s.auth
                    .change_from_panel_with_reason(
                        context,
                        Uuid::now_v7(),
                        Change::CreateRole {
                            key: &form.key,
                            permissions: &permissions,
                        },
                        reason,
                        s.grant_confirmation,
                        None,
                    )
                    .await
            }
            .map(|_| ())
        }
        "grant" => {
            if !s.grant_confirmation {
                return staff_actions::Error::Forbidden.response(chrome);
            }
            if form.account.is_nil() || form.role.is_nil() {
                return invalid();
            }
            let grant_action = staff_actions::Action {
                permission: Permission::GrantRoles,
                reason: &form.reason,
                reason_codes: &[staff_actions::ROLE_REASON],
                step_up: staff_actions::StepUp::RecentPassword,
            };
            use staff_actions::AuditChange;
            let auth = s.auth.clone();
            let result = staff_actions::run(
                &s.pool,
                guard,
                grant_action,
                || Ok((vec![form.account], (form.account, form.role))),
                move |connection, (account, role)| {
                    Box::pin(async move {
                        let granted = auth
                            .grant_from_staff_action(connection, context, account, role)
                            .await?;
                        Ok(granted.then_some(AuditChange::RoleGrant { account, role }))
                    })
                },
            )
            .await;
            return match result {
                Ok(()) => Redirect::to("/admin/roles").into_response(),
                Err(staff_actions::Error::Forbidden) => {
                    match refusal(&s.pool, context.account, "/admin/roles", None).await {
                        Ok(()) => staff_actions::Error::Forbidden.response(chrome),
                        Err(_) => staff_actions::Error::Unavailable.response(chrome),
                    }
                }
                result => staff_action_response(&s.pool, context.account, result, chrome).await,
            };
        }
        "revoke" => {
            let reason =
                match staff_actions::validated_code(&form.reason, &[staff_actions::ROLE_REASON]) {
                    Ok(reason) => reason,
                    Err(error) => return error.response(chrome),
                };
            revoke(
                &s,
                context,
                form.account,
                form.role,
                reason,
                form.request_key,
            )
            .await
        }
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    match result {
        Ok(()) => Redirect::to("/admin/roles").into_response(),
        Err(Error::Denied) => match refusal(&s.pool, context.account, "/admin/roles", None).await {
            Ok(()) => StatusCode::FORBIDDEN.into_response(),
            Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        },
        Err(Error::InvalidInput | Error::RoleNotFound) => invalid(),
        Err(Error::Conflict) if form.action == "set-permissions" => localized(StatusCode::CONFLICT),
        Err(Error::Conflict) => StatusCode::CONFLICT.into_response(),
        Err(Error::ReasonRequired) => staff_actions::Error::Reason.response(chrome),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}
async fn staff_action_response(
    pool: &PgPool,
    actor: Uuid,
    result: Result<(), staff_actions::Error>,
    chrome: &oteryn_ui::Chrome,
) -> Response {
    match result {
        Ok(()) => Redirect::to("/admin/roles").into_response(),
        Err(error @ (staff_actions::Error::Forbidden | staff_actions::Error::StepUp)) => {
            match refusal(pool, actor, "/admin/roles", None).await {
                Ok(()) => error.response(chrome),
                Err(_) => staff_actions::Error::Unavailable.response(chrome),
            }
        }
        Err(error) => error.response(chrome),
    }
}

/// Serialize with every T10 role writer and recheck authorization under that lock.
/// T10 has no owner key: its full-access platform administrator is also protected.
async fn revoke<I: StaffSession, A: AccountStateReader>(
    s: &Panel<I, A>,
    context: CheckContext,
    account: Uuid,
    role: Uuid,
    reason: &'static str,
    request_key: Option<Uuid>,
) -> Result<(), Error> {
    if account.is_nil() || role.is_nil() {
        return Err(Error::InvalidInput);
    }
    let permissions = [
        Permission::Access,
        Permission::ManageRoles,
        Permission::GrantRoles,
    ];
    let survivor = s.auth.survivor(account, role).await?;
    let mut tx = s.pool.begin().await?;
    crate::rbac::mutation_budget(&mut tx).await?;
    oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
    let mut accounts = vec![context.account, account];
    accounts.extend(survivor);
    crate::rbac::authorize_mutation(&mut tx, &accounts, s.auth.as_ref(), context, &permissions)
        .await?;
    for permission in permissions {
        s.auth.check_in(&mut tx, context, permission).await?;
    }
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM roles WHERE id=$1)")
        .bind(role)
        .fetch_one(&mut *tx)
        .await?;
    if !exists {
        return Err(Error::RoleNotFound);
    }
    let assigned: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM account_roles WHERE account_id=$1 AND role_id=$2)",
    )
    .bind(account)
    .bind(role)
    .fetch_one(&mut *tx)
    .await?;
    if assigned
        && account != context.account
        && crate::rbac::requires_grant_approval(&mut tx, &[role]).await?
    {
        // The request transaction rechecks privilege and membership under its own locks.
        tx.rollback().await?;
        return s
            .auth
            .request_privileged_change(context, account, role, reason, request_key, true)
            .await;
    }
    if assigned && !oteryn_db::protected_role_survives(&mut tx, account, Some(role)).await? {
        return Err(Error::Denied);
    }
    let removed = assigned
        && sqlx::query("DELETE FROM account_roles WHERE account_id=$1 AND role_id=$2")
            .bind(account)
            .bind(role)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            == 1;
    if removed {
        crate::rbac::revoke_pending_invitations(&mut tx, account, role).await?;
        audit::append_with_reason(
            &mut tx,
            Entry {
                context: AuditContext {
                    actor: Some(context.account),
                    request_id: Uuid::now_v7(),
                },
                action: "rbac.role.revoked",
                target: &account.to_string(),
                before: json!({"role":role,"assigned":true}),
                after: json!({"role":role,"assigned":false}),
            },
            Some(reason),
        )
        .await?;
    }
    if removed && account == context.account {
        // Self-revocation removed the actor's grant; the retained RBAC fence
        // keeps roles fixed, so only time-bound session state can change.
        s.auth.session_in(&mut tx, context).await?;
    } else {
        for permission in permissions {
            s.auth.check_in(&mut tx, context, permission).await?;
        }
    }
    if removed {
        Change::Revoke { account, role }
            .revoke_browser_credentials(&mut tx, context)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod landing_tests {
    use super::*;

    #[test]
    fn staff_landing_uses_configured_admin_origin_only_when_enabled()
    -> Result<(), Box<dyn std::error::Error>> {
        for enabled in [false, true] {
            let config = config_from(&|name| match name {
                "OTERYN_ADMIN_PANEL" => Some(enabled.to_string()),
                "OTERYN_ADMIN_HOST" => Some("Staff.Example.test:8443".into()),
                _ => None,
            })?;
            assert_eq!(
                config.landing_url().as_deref(),
                enabled.then_some("https://staff.example.test:8443/admin")
            );
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "staff_review_tests.rs"]
mod staff_review_tests;
#[cfg(test)]
#[path = "web_tests.rs"]
mod web_tests;

pub(crate) fn selected_language(
    headers: &axum::http::HeaderMap,
    lang: Option<&str>,
) -> &'static str {
    match lang {
        Some("pl") => "pl",
        Some("en") => "en",
        _ => language(headers),
    }
}

pub(crate) fn text_with_args(
    lang: &str,
    key: &str,
    args: Option<&fluent_bundle::FluentArgs<'_>>,
) -> String {
    translated_with_args(translations(lang).as_ref(), key, args)
}

pub(crate) fn page_language(
    headers: &axum::http::HeaderMap,
    chrome: Option<&oteryn_ui::Chrome>,
) -> &'static str {
    match chrome.map(|chrome| chrome.lang.as_str()) {
        Some("en") => "en",
        Some(_) => "pl",
        None => language(headers),
    }
}

pub(crate) fn translations(
    lang: &str,
) -> Option<fluent_bundle::FluentBundle<fluent_bundle::FluentResource>> {
    messages(lang)
}

pub(crate) fn translated(
    bundle: Option<&fluent_bundle::FluentBundle<fluent_bundle::FluentResource>>,
    key: &str,
) -> String {
    bundle.map_or_else(String::new, |bundle| message(bundle, key))
}

pub(crate) fn translated_with_args(
    bundle: Option<&fluent_bundle::FluentBundle<fluent_bundle::FluentResource>>,
    key: &str,
    args: Option<&fluent_bundle::FluentArgs<'_>>,
) -> String {
    bundle
        .and_then(|bundle| {
            let pattern = bundle.get_message(key)?.value()?;
            Some(
                bundle
                    .format_pattern(pattern, args, &mut vec![])
                    .into_owned(),
            )
        })
        .unwrap_or_default()
}

#[cfg(test)]
#[tokio::test]
async fn data_browser_mount_matches_configured_mode() -> Result<(), Box<dyn std::error::Error>> {
    use tower::ServiceExt;

    let pool = PgPool::connect_lazy_with(sqlx::postgres::PgConnectOptions::new());
    let app = router(
        pool,
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        PendingAuthentication,
        PendingAuthentication,
    );
    let response = app
        .oneshot(
            axum::http::Request::get("/admin/data")
                .header("host", "staff.test")
                .body(axum::body::Body::empty())?,
        )
        .await?;
    let enabled = matches!(
        std::env::var(DATA_BROWSER_FLAG).as_deref(),
        Ok("read" | "write")
    );
    assert_eq!(
        response.headers().contains_key("content-security-policy"),
        enabled
    );
    Ok(())
}
