//! Binary composition adapter; identity does not depend on the web router.
use super::account_lifecycle_http::ClosureActions;
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{OriginalUri, Query, Request, State, rejection::FormRejection},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use fluent_bundle::{FluentBundle, FluentResource};
use oteryn_identity::{
    accounts::Accounts,
    credentials::{self, Credentials, Outcome, PasswordChange},
    export::{EXPORT_REAUTH_QUERY, ExportConfig},
    login::{BrowserLogin, recovery_completion},
    mfa,
    native_devices::{self, Device, Revocation},
    navigation::{GAME_ENFORCEMENT_CONFIRMATION, StaffInviteReturn, SudoReturn},
};
use oteryn_web::{
    Language,
    ratelimit::{Keys, NamedPolicy, RateLimiter},
    session::{self, BrowserSession, PrivilegeChange, SessionKey, SessionLayer},
};
use sha2::{Digest, Sha256};
use std::{net::IpAddr, sync::Arc};

#[derive(Debug)]
struct AccountState(Accounts);
impl oteryn_notify::AccountState for AccountState {
    fn active_verified(
        &self,
        id: uuid::Uuid,
    ) -> oteryn_notify::NotifyFuture<'_, Option<oteryn_notify::Account>> {
        Box::pin(async move {
            Ok(self
                .0
                .find_by_id(id)
                .await?
                .filter(|a| a.status == "active" && a.email_verified_at.is_some())
                .map(|a| oteryn_notify::Account {
                    email: a.email,
                    locale: if a.locale == "pl" {
                        oteryn_notify::Locale::Pl
                    } else {
                        oteryn_notify::Locale::En
                    },
                }))
        })
    }
    fn active_verified_in<'a>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'_, sqlx::Postgres>,
        id: uuid::Uuid,
    ) -> oteryn_notify::NotifyFuture<'a, Option<oteryn_notify::Account>> {
        Box::pin(async move {
            Ok(Accounts::find_by_id_in(tx, id)
                .await?
                .filter(|a| a.status == "active" && a.email_verified_at.is_some())
                .map(|a| oteryn_notify::Account {
                    email: a.email,
                    locale: if a.locale == "pl" {
                        oteryn_notify::Locale::Pl
                    } else {
                        oteryn_notify::Locale::En
                    },
                }))
        })
    }
}
/// Build the public routes and report whether general password confirmation is available.
pub fn configured_router(pool: sqlx::PgPool, closure_intake: bool) -> (Router, bool) {
    let Some(mut service) = configured_service(pool) else {
        return (Router::new(), false);
    };
    let credentials_enabled = oteryn_identity::navigation::sudo_enabled();
    service.enabled = credentials_enabled;
    (
        router(
            service,
            closure_intake,
            oteryn_identity::login::enabled(),
            oteryn_identity::navigation::game_closure_enabled(),
        ),
        credentials_enabled,
    )
}

fn configured_service(pool: sqlx::PgPool) -> Option<Credentials> {
    // Security messages never use unsubscribe links.
    let unsubscribe =
        oteryn_notify::Unsubscribe::new(vec![0; 32], "https://localhost/unsubscribe".into())
            .ok()?;
    Some(Credentials {
        pool: pool.clone(),
        enabled: true,
        revoker: Arc::new(credentials::TransactionalRevoker),
        notifications: Arc::new(oteryn_notify::Notifications {
            pool: pool.clone(),
            accounts: Arc::new(AccountState(Accounts { pool })),
            unsubscribe,
        }),
    })
}

#[path = "staff_confirmation_http.rs"]
mod staff_confirmation_http;
pub use staff_confirmation_http::{
    configured_sanction_routes, enforcement_routes as enforcement_confirmation_routes,
    routes as staff_confirmation_routes,
};

/// Without general credentials, sudo exists only for a closure action that
/// is available to the signed-in owner now.
async fn closure_only_guard(
    State((pool, closure)): State<(sqlx::PgPool, ClosureActions)>,
    Extension(session): Extension<BrowserSession>,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let (return_to, _, _) = sudo_target(request.uri())?;
    if !matches!(return_to, SudoReturn::Closure) {
        return Err(StatusCode::NOT_FOUND);
    }
    let account = session.account_id().await.ok_or(StatusCode::NOT_FOUND)?;
    closure.authorize_sudo(&pool, account).await?;
    Ok(next.run(request).await)
}

pub(crate) fn router(
    service: Credentials,
    closure_intake: bool,
    login_enabled: bool,
    game_enabled: bool,
) -> Router {
    let mut sessions = SessionLayer::new(service.pool.clone());
    sessions.csrf.trusted_origins = oteryn_notify::smtp::configured_public_origin()
        .into_iter()
        .collect();
    if let Ok(host) = std::env::var("OTERYN_ADMIN_HOST")
        && !crate::staff_host::shares_configured_public_host(&host)
        && let Some(authority) = oteryn_web::staff_host::canonical_authority(&host)
    {
        sessions
            .csrf
            .trusted_origins
            .push(format!("https://{authority}"));
    }
    let mut routes = Router::new();
    for prefix in ["", "/pl", "/en"] {
        routes = routes.route(&format!("{prefix}/account/sudo"), get(show_sudo).post(sudo));
        if !service.enabled {
            continue;
        }
        routes = routes
            .route(
                &format!("{prefix}/password/change"),
                oteryn_web::html::get(show_password)
                    .post(change)
                    .put(change),
            )
            .route(&format!("{prefix}/account/security"), get(security_landing))
            .route(
                &format!("{prefix}/account/security/native-devices"),
                get(native_devices_page).post(revoke_native_device).layer(
                    tower_http::set_header::SetResponseHeaderLayer::overriding(
                        header::CACHE_CONTROL,
                        HeaderValue::from_static("no-store, private"),
                    ),
                ),
            );
    }
    let closure = ClosureActions::new(closure_intake, game_enabled);
    if !service.enabled {
        routes = routes.route_layer(middleware::from_fn_with_state(
            (service.pool.clone(), closure),
            closure_only_guard,
        ));
    }
    let routes = routes.layer(Extension(closure));
    rate_limited(
        routes
            .layer(Extension(BrowserLogin(login_enabled)))
            .route_layer(axum::middleware::from_fn_with_state(
                sessions,
                session::middleware,
            )),
        service,
    )
}

fn rate_limited(routes: Router<Credentials>, service: Credentials) -> Router {
    let limiter = RateLimiter::new(service.pool.clone());
    let routes = routes
        .layer(axum::middleware::from_fn_with_state(
            limiter,
            oteryn_web::ratelimit::supply,
        ))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(8192));
    let routes = if service.enabled {
        routes
    } else {
        // Only closure requests may enter the session and form layers in this mode.
        routes.route_layer(axum::middleware::from_fn(closure_sudo_only))
    };
    oteryn_web::ratelimit::finish_routes(routes.with_state(service))
}

async fn closure_sudo_only(
    OriginalUri(uri): OriginalUri,
    request: Request,
    next: Next,
) -> Response {
    match sudo_target(&uri) {
        Ok((SudoReturn::Closure, _, _)) => next.run(request).await,
        Ok(_) => StatusCode::NOT_FOUND.into_response(),
        Err(status) => status.into_response(),
    }
}
async fn security_landing(Extension(lang): Extension<Language>) -> Redirect {
    Redirect::to(&format!("/{}/password/change", lang.code()))
}

#[derive(Template)]
#[template(
    source = "<!doctype html><html lang=\"{{ lang }}\"><head><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{{ title }}</title><link rel=\"stylesheet\" href=\"/static/css/tokens.css\"><link rel=\"stylesheet\" href=\"/static/css/components.css\"></head><body class=\"op-theme\"><main class=\"op-card op-stack\" id=\"main\"><h1>{{ title }}</h1>{% if failed %}<p role=\"alert\">{{ error }}</p>{% endif %}<form class=\"op-stack\" method=\"post\"><input type=\"hidden\" name=\"_csrf\" value=\"{{ csrf }}\"><p><label for=\"current\">{{ current }}</label><br><input class=\"op-input\" id=\"current\" type=\"password\" name=\"current_password\" autocomplete=\"current-password\" maxlength=\"1024\" required></p>{% if change %}<p><label for=\"new\">{{ new }}</label><br><input class=\"op-input\" id=\"new\" type=\"password\" name=\"password\" autocomplete=\"new-password\" minlength=\"10\" maxlength=\"256\" required></p><p><label for=\"confirm\">{{ confirm }}</label><br><input class=\"op-input\" id=\"confirm\" type=\"password\" name=\"password_confirmation\" autocomplete=\"new-password\" required></p><p><label for=\"step-up\">{{ step_up }}</label><br><input class=\"op-input\" id=\"step-up\" name=\"step_up\" autocomplete=\"off\" spellcheck=\"false\" maxlength=\"160\" aria-describedby=\"step-up-help\"></p><p id=\"step-up-help\">{{ step_up_help }}</p>{% endif %}{% if let Some(label) = totp %}<p><label for=\"totp\">{{ label }}</label><br><input class=\"op-input\" id=\"totp\" name=\"totp\" inputmode=\"numeric\" autocomplete=\"one-time-code\" pattern=\"[0-9]{6}\" maxlength=\"6\" required></p>{% endif %}<button class=\"op-button op-button--primary\" type=\"submit\">{{ submit }}</button></form>{% if change %}{% include \"account/security_navigation.html\" %}{% endif %}{% if !back.is_empty() %}<p><a href=\"{{ back }}\">{{ back_label }}</a></p>{% endif %}</main></body></html>",
    ext = "html",
    config = "../../templates/account/lifecycle/askama.toml"
)]
struct Page {
    lang: &'static str,
    title: String,
    current: String,
    new: String,
    confirm: String,
    step_up: String,
    step_up_help: String,
    submit: String,
    csrf: String,
    change: bool,
    totp: Option<String>,
    failed: bool,
    error: String,
    back: String,
    back_label: String,
    security_title: String,
    security_links: Vec<(String, String)>,
}
fn text(lang: Language, key: &str) -> String {
    let source = if lang == Language::En {
        include_str!("credentials_en.ftl")
    } else {
        include_str!("credentials_pl.ftl")
    };
    let Ok(resource) = FluentResource::try_new(source.into()) else {
        return String::new();
    };
    let Ok(locale) = lang.code().parse::<unic_langid::LanguageIdentifier>() else {
        return String::new();
    };
    let mut bundle = FluentBundle::new(vec![locale]);
    if bundle.add_resource(resource).is_err() {
        return String::new();
    }
    bundle
        .get_message(key)
        .and_then(|m| m.value())
        .map(|p| bundle.format_pattern(p, None, &mut Vec::new()).into_owned())
        .unwrap_or_default()
}
async fn page(
    lang: Language,
    session: BrowserSession,
    security: Option<&Credentials>,
    requires_totp: bool,
    login_enabled: bool,
    return_to: SudoReturn,
    (reference, before): (Option<uuid::Uuid>, Option<uuid::Uuid>),
) -> Result<Response, StatusCode> {
    let Some(account) = session.account_id().await else {
        return signed_out(lang, login_enabled, false);
    };
    let change = security.is_some();
    let security_links = match security {
        Some(service) => security_links(lang, &service.pool, account).await?,
        None => Vec::new(),
    };
    let breached = session
        .get(BREACHED)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .unwrap_or(false);
    let page = Page {
        lang: lang.code(),
        title: text(
            lang,
            if change {
                "password-title"
            } else {
                "sudo-title"
            },
        ),
        current: text(lang, "current"),
        new: text(lang, "new"),
        confirm: text(lang, "confirm"),
        step_up: text(lang, "step-up"),
        step_up_help: text(lang, "step-up-help"),
        submit: text(lang, "submit"),
        csrf: session
            .csrf_token()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
        change,
        totp: requires_totp.then(|| text(lang, "totp")),
        failed: session
            .get(FAILED)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            .unwrap_or(false),
        error: text(
            lang,
            match (change, breached) {
                (false, _) if requires_totp => "sudo-mfa-refused",
                (false, _) => "sudo-refused",
                (true, true) => "breached",
                (true, false) => "refused",
            },
        ),
        back: match return_to {
            SudoReturn::Security if oteryn_identity::navigation::overview_enabled() => {
                "/account".into()
            }
            SudoReturn::Security => String::new(),
            target => sudo_destination(target, lang, reference, before),
        },
        security_title: text(lang, "security-privacy"),
        security_links,
        back_label: match return_to {
            SudoReturn::Security => lang.text("shell-account-overview-back"),
            _ => text(lang, "back-to-action"),
        },
    };
    session
        .set(FAILED, &false)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    session
        .set(BREACHED, &false)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(axum::response::Html(
        page.render()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
    )
    .into_response())
}
async fn security_links(
    lang: Language,
    pool: &sqlx::PgPool,
    account: uuid::Uuid,
) -> Result<Vec<(String, String)>, StatusCode> {
    use oteryn_identity::{navigation, passkeys, reset, termination};

    let eligibility: Option<(String, bool, bool)> = sqlx::query_as(
        "SELECT status, email_verified_at IS NOT NULL, login_mfa_required
         FROM accounts WHERE id = $1",
    )
    .bind(account)
    .fetch_optional(pool)
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let mut links = oteryn_identity::security_wizard::settings_links(
        lang.code(),
        &eligibility,
        crate::registration_delivery::ready,
    );
    let passkeys_eligible = eligibility.is_some_and(|(status, verified, mfa_required)| {
        passkeys::account_eligible(&status, verified, mfa_required)
    });
    let pending_closure = termination::pending_closure(pool, account)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let locale = lang.code();
    for item in navigation::overview_actions(locale, passkeys_eligible, pending_closure) {
        let label = match item.section.as_str() {
            "account-security" => text(lang, "password-title"),
            "account-remembered-devices" => text(lang, "security-browser-devices"),
            _ => item.label,
        };
        links.push((item.url, label));
        match item.section.as_str() {
            "account-security"
                if reset::enabled() && reset::DeliveryKey::configured_for_browser().is_some() =>
            {
                links.push((
                    format!("/{locale}/forgot-password"),
                    text(lang, "security-password-reset"),
                ));
            }
            "account-mfa" => links.push((
                format!("/{locale}/mfa#recovery-codes"),
                text(lang, "security-recovery-codes"),
            )),
            _ => {}
        }
    }
    Ok(links)
}

async fn show_password(
    Extension(login): Extension<BrowserLogin>,
    State(service): State<Credentials>,
    Extension(lang): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
) -> Result<Response, StatusCode> {
    page(
        lang,
        session,
        Some(&service),
        false,
        login.0,
        SudoReturn::default(),
        (None, None),
    )
    .await
}
#[derive(serde::Deserialize)]
struct SudoQuery {
    #[serde(default)]
    return_to: SudoReturn,
    #[serde(flatten)]
    devices: DeviceQuery,
    review: Option<uuid::Uuid>,
}

impl SudoQuery {
    fn reference(&self) -> Result<Option<uuid::Uuid>, StatusCode> {
        match self.return_to {
            SudoReturn::NativeDevices => self.devices.cursor(),
            SudoReturn::SanctionReviews => {
                if self.review.is_some_and(|id| {
                    id.get_version_num() != 7 || id.get_variant() != uuid::Variant::RFC4122
                }) {
                    return Err(StatusCode::BAD_REQUEST);
                }
                Ok(self.review)
            }
            _ => Ok(None),
        }
    }
}

/// Staff confirmation routes carry no closure actions: a closure target is
/// absent there.
fn closure_actions(
    closure: Option<Extension<ClosureActions>>,
) -> Result<ClosureActions, StatusCode> {
    closure
        .map(|Extension(closure)| closure)
        .ok_or(StatusCode::NOT_FOUND)
}

async fn show_sudo(
    Extension(login): Extension<BrowserLogin>,
    State(service): State<Credentials>,
    closure: Option<Extension<ClosureActions>>,
    Extension(lang): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    OriginalUri(uri): OriginalUri,
) -> Result<Response, StatusCode> {
    let sanction = SanctionQuery::from_uri(&uri)?;
    let (lang, return_to, reference, before) = if let Some(sanction) = sanction {
        (
            sanction.language()?,
            SudoReturn::SanctionReviews,
            sanction.id,
            sanction.before,
        )
    } else {
        let (target, _, reference) = sudo_target(&uri)?;
        (lang, target, reference, None)
    };
    let Some(account) = session.account_id().await else {
        return signed_out(lang, login.0, false);
    };
    if matches!(return_to, SudoReturn::Closure) {
        closure_actions(closure)?
            .authorize_sudo(&service.pool, account)
            .await?;
    }
    let requires_totp = mfa::confirmed(&service.pool, account)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    page(
        lang,
        session,
        None,
        requires_totp,
        login.0,
        return_to,
        (reference, before),
    )
    .await
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SanctionQuery {
    lang: String,
    id: Option<uuid::Uuid>,
    before: Option<uuid::Uuid>,
}

impl SanctionQuery {
    fn from_uri(uri: &axum::http::Uri) -> Result<Option<Self>, StatusCode> {
        if uri.path() != oteryn_identity::navigation::SANCTION_CONFIRMATION_PATH {
            return Ok(None);
        }
        let Query(query) = Query::<Self>::try_from_uri(uri).map_err(|_| StatusCode::BAD_REQUEST)?;
        if (query.id.is_some() && query.before.is_some())
            || [query.id, query.before]
                .into_iter()
                .flatten()
                .any(|id| id.get_version_num() != 7 || id.get_variant() != uuid::Variant::RFC4122)
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok(Some(query))
    }

    fn language(&self) -> Result<Language, StatusCode> {
        match self.lang.as_str() {
            "en" => Ok(Language::En),
            "pl" => Ok(Language::Pl),
            _ => Err(StatusCode::BAD_REQUEST),
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
enum StaffContinuation {
    StaffInvites,
}

#[derive(serde::Deserialize)]
struct StaffSudoQuery {
    return_to: Option<StaffContinuation>,
    approval: Option<uuid::Uuid>,
    before: Option<uuid::Uuid>,
}

fn sudo_target(
    uri: &axum::http::Uri,
) -> Result<(SudoReturn, &'static str, Option<uuid::Uuid>), StatusCode> {
    if uri
        .path()
        .strip_prefix("/en/")
        .or_else(|| uri.path().strip_prefix("/pl/"))
        == Some(GAME_ENFORCEMENT_CONFIRMATION)
    {
        return Ok((SudoReturn::StaffEnforcement, "", None));
    }
    if matches!(
        uri.path(),
        "/en/admin/roles/confirm" | "/pl/admin/roles/confirm"
    ) {
        let Query(query) =
            Query::<StaffSudoQuery>::try_from_uri(uri).map_err(|_| StatusCode::BAD_REQUEST)?;
        let destination = match query.return_to {
            Some(StaffContinuation::StaffInvites) => SudoReturn::StaffInvites(StaffInviteReturn {
                approval: query.approval,
                before: query.before,
            }),
            None => SudoReturn::StaffRoles,
        };
        return Ok((destination, "", None));
    }
    if ExportConfig::configured().enabled && uri.query() == Some(EXPORT_REAUTH_QUERY) {
        return Ok((SudoReturn::Export, "?continue=account-export", None));
    }
    let Query(query) =
        Query::<SudoQuery>::try_from_uri(uri).map_err(|_| StatusCode::BAD_REQUEST)?;
    if matches!(query.return_to, SudoReturn::Mfa) && !oteryn_identity::navigation::mfa_enabled() {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok((query.return_to, query.return_to.query(), query.reference()?))
}
pub(crate) fn is_sanction_confirmation(uri: &axum::http::Uri) -> bool {
    matches!(sudo_target(uri), Ok((SudoReturn::SanctionReviews, _, _)))
}

fn sudo_destination(
    target: SudoReturn,
    lang: Language,
    reference: Option<uuid::Uuid>,
    before: Option<uuid::Uuid>,
) -> String {
    if matches!(target, SudoReturn::SanctionReviews) {
        return oteryn_identity::navigation::sanction_review_path(
            "/admin/console/sanctions",
            lang.code(),
            reference,
            before,
        );
    }
    device_page_path(target.path(lang.code()), reference)
}

fn session_hash(headers: &HeaderMap) -> Option<Vec<u8>> {
    let mut values = headers
        .get_all(axum::http::header::COOKIE)
        .iter()
        .filter_map(|h| h.to_str().ok())
        .flat_map(|h| h.split(';'))
        .filter_map(|h| h.trim().split_once('='))
        .filter(|(k, _)| *k == session::COOKIE_NAME)
        .map(|(_, v)| v);
    let value = values.next()?;
    if values.next().is_some() || value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    Some(Sha256::digest(value.as_bytes()).to_vec())
}
#[derive(serde::Deserialize)]
struct Input {
    current_password: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    password_confirmation: String,
    #[serde(default)]
    step_up: String,
}
#[derive(serde::Deserialize)]
struct SudoInput {
    current_password: String,
    totp: Option<String>,
}

async fn check(
    limiter: &RateLimiter,
    session: &BrowserSession,
    peer: IpAddr,
    policy: NamedPolicy,
    language: Language,
) -> Result<(), Box<Response>> {
    let id = session
        .account_id()
        .await
        .ok_or_else(|| Box::new(StatusCode::UNAUTHORIZED.into_response()))?;
    let mut keys = Keys::source(peer);
    keys.account = Some(id.to_string());
    limiter
        .check(policy, &[keys])
        .await
        .map_err(|e| Box::new(e.response(language, false)))
}
async fn change(
    (Extension(login), Extension(lang)): (Extension<BrowserLogin>, Extension<Language>),
    State(service): State<Credentials>,
    Extension(session): Extension<BrowserSession>,
    Extension(limiter): Extension<RateLimiter>,
    (oteryn_web::ratelimit::ClientSource(peer), headers): (
        oteryn_web::ratelimit::ClientSource,
        HeaderMap,
    ),
    method: Method,
    Form(input): Form<Input>,
) -> Result<Response, StatusCode> {
    if let Err(response) = check(
        &limiter,
        &session,
        peer,
        NamedPolicy::IdentityPasswordChange,
        lang,
    )
    .await
    {
        return Ok(*response);
    }
    let hash = session_hash(&headers).ok_or(StatusCode::UNAUTHORIZED)?;
    let mut response = match service
        .change(
            &hash,
            PasswordChange {
                current_password: input.current_password,
                password: input.password,
                password_confirmation: input.password_confirmation,
                step_up: input.step_up,
            },
        )
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    {
        Outcome::Changed if login.0 => Ok(redirect("/login")),
        Outcome::Changed => {
            // No login page to land on: render the outcome and drop the cookie here.
            // The password change is already committed, so a failed rotation is
            // logged rather than reported as a failed change.
            if let Err(error) = session::rotate(&session, PrivilegeChange::Logout).await {
                tracing::error!(%error, "session rotation failed after password change");
            }
            signed_out(lang, false, true)
        }
        Outcome::Refused | Outcome::Invalid => refuse(lang, &session, "password/change").await,
        Outcome::Breached => {
            session
                .set(BREACHED, &true)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            refuse(lang, &session, "password/change").await
        }
        Outcome::Unavailable => Err(StatusCode::SERVICE_UNAVAILABLE),
    }?;
    if method == Method::PUT && response.status() == StatusCode::FOUND {
        *response.status_mut() = StatusCode::SEE_OTHER;
    }
    Ok(response)
}
async fn sudo(
    Extension(lang): Extension<Language>,
    State(service): State<Credentials>,
    closure: Option<Extension<ClosureActions>>,
    (Extension(session), Extension(limiter)): (Extension<BrowserSession>, Extension<RateLimiter>),
    oteryn_web::ratelimit::ClientSource(peer): oteryn_web::ratelimit::ClientSource,
    parts: axum::http::request::Parts,
    input: Result<Form<SudoInput>, FormRejection>,
) -> Result<Response, StatusCode> {
    let sanction = SanctionQuery::from_uri(&parts.uri)?;
    let target = if sanction.is_some() {
        Ok((SudoReturn::SanctionReviews, "", None))
    } else {
        sudo_target(&parts.uri)
    };
    if !matches!(target, Ok((SudoReturn::Closure, _, _)))
        && let Err(rejection) = input
    {
        return Ok(rejection.into_response());
    }
    let (return_to, query, reference) = target?;
    let (lang, reference, before) = match sanction {
        Some(sanction) => (sanction.language()?, sanction.id, sanction.before),
        None => (lang, reference, None),
    };
    let closure = matches!(return_to, SudoReturn::Closure)
        .then(|| closure_actions(closure))
        .transpose()?;
    // An unavailable closure action is absent before input or quota is used.
    if let Some(closure) = closure {
        let account = session.account_id().await.ok_or(StatusCode::UNAUTHORIZED)?;
        closure.authorize_sudo(&service.pool, account).await?;
    }
    let Form(input) = match input {
        Ok(form) => form,
        Err(rejection) => return Ok(rejection.into_response()),
    };
    if let Err(response) = check(
        &limiter,
        &session,
        peer,
        NamedPolicy::IdentitySecurityMutation,
        lang,
    )
    .await
    {
        return Ok(*response);
    }
    let hash = session_hash(&parts.headers).ok_or(StatusCode::UNAUTHORIZED)?;
    let proof = credentials::prove_password(&service.pool, &hash, input.current_password)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let mut tx = service
        .pool
        .begin()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    oteryn_db::admin_delivery::lock_authority_writer(&mut tx)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let Some((id, password)) = credentials::authenticated(&mut tx, &hash)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    else {
        return Err(StatusCode::UNAUTHORIZED);
    };
    if let Some(closure) = closure {
        // A worker or cancellation may have changed availability meanwhile.
        closure.authorize_sudo(&mut *tx, id).await?;
    } else if !service.enabled {
        return Err(StatusCode::NOT_FOUND);
    }
    let Some(verified) = credentials::verify_sudo(
        &service.pool,
        &mut tx,
        id,
        &proof,
        &password,
        input.totp.as_deref(),
        false,
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    else {
        tx.rollback()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        if parts.uri.path() == oteryn_identity::navigation::SANCTION_CONFIRMATION_PATH {
            let path = oteryn_identity::navigation::sanction_review_path(
                parts.uri.path(),
                lang.code(),
                reference,
                before,
            );
            return refuse_at(&session, &path).await;
        }
        if matches!(return_to, SudoReturn::StaffInvites(_)) {
            return refuse_at(&session, &return_to.sudo_path(lang.code())).await;
        }
        let mut path = match (return_to, query) {
            (SudoReturn::StaffRoles, "") => "admin/roles/confirm".into(),
            (SudoReturn::StaffEnforcement, _) => GAME_ENFORCEMENT_CONFIRMATION.into(),
            _ => format!("account/sudo{query}"),
        };
        if let Some(reference) = reference {
            let key = match return_to {
                SudoReturn::SanctionReviews => "review",
                _ => "before",
            };
            path.push_str(&format!("&{key}={reference}"));
        }
        return refuse(lang, &session, &path).await;
    };
    let until = credentials::record_sudo_confirmation(&mut tx, id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let player = matches!(
        return_to,
        SudoReturn::Security
            | SudoReturn::Export
            | SudoReturn::Closure
            | SudoReturn::Mfa
            | SudoReturn::NativeDevices
    );
    if player && !session.live_in(&mut tx).await.map_err(unavailable)? {
        tx.rollback().await.map_err(unavailable)?;
        return Err(StatusCode::UNAUTHORIZED);
    }
    let rotation = session::rotate_in_transaction(&session, &mut tx, until)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    verified
        .record_in_session(&mut tx, id, &rotation.identity_hash(), until)
        .await
        .map_err(unavailable)?;
    if player
        && !oteryn_db::live_browser_session(&mut tx, id, &rotation.identity_hash())
            .await
            .map_err(unavailable)?
    {
        tx.rollback().await.map_err(unavailable)?;
        return Err(StatusCode::UNAUTHORIZED);
    }
    tx.commit()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    session::apply_rotation(&session, rotation).await;
    Ok(redirect(&sudo_destination(
        return_to, lang, reference, before,
    )))
}

#[cfg(test)]
#[path = "credentials_http_tests.rs"]
mod tests;

const FAILED: SessionKey<bool> = SessionKey::new("credentials_failed");
const BREACHED: SessionKey<bool> = SessionKey::new("credentials_breached");
fn redirect(path: &str) -> Response {
    let mut response = Redirect::to(path).into_response();
    *response.status_mut() = StatusCode::FOUND;
    response
}
fn signed_out(lang: Language, login_enabled: bool, changed: bool) -> Result<Response, StatusCode> {
    if login_enabled {
        return Ok(redirect("/login"));
    }
    let message = text(lang, "sign-in-unavailable");
    if !changed {
        let mut response = StatusCode::SERVICE_UNAVAILABLE.into_response();
        response
            .extensions_mut()
            .insert(oteryn_ui::RefusalMessage(message));
        return Ok(response);
    }
    let title = text(lang, "password-changed");
    recovery_completion(lang.code(), &title, &message)
}
async fn refuse(
    lang: Language,
    session: &BrowserSession,
    path: &str,
) -> Result<Response, StatusCode> {
    refuse_at(session, &format!("/{}/{path}", lang.code())).await
}

async fn refuse_at(session: &BrowserSession, path: &str) -> Result<Response, StatusCode> {
    session
        .set(FAILED, &true)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(redirect(path))
}

const DEVICE_REVOKED: SessionKey<bool> = SessionKey::new("native_device_revoked");

#[derive(Template)]
#[template(
    path = "account/native_devices.html",
    config = "../../templates/account/lifecycle/askama.toml"
)]
struct NativeDevicesPage {
    lang: Language,
    entries: Vec<Device>,
    path: String,
    action: String,
    next: Option<uuid::Uuid>,
    older: bool,
    confirm: Option<String>,
    recent: bool,
    csrf: String,
    revoked: bool,
    lane: &'static str,
}

impl NativeDevicesPage {
    fn text(&self, key: &str) -> String {
        text(self.lang, key)
    }
}

#[derive(serde::Deserialize)]
struct DeviceQuery {
    before: Option<String>,
}

impl DeviceQuery {
    fn cursor(&self) -> Result<Option<uuid::Uuid>, StatusCode> {
        self.before
            .as_deref()
            .map(native_devices::parse_family)
            .transpose()
            .map_err(|_| StatusCode::BAD_REQUEST)
    }
}

fn device_page_path(path: String, before: Option<uuid::Uuid>) -> String {
    match before {
        Some(before) => format!("{path}?before={before}"),
        None => path,
    }
}

fn device_sudo_path(lang: Language, before: Option<uuid::Uuid>) -> String {
    let path = SudoReturn::NativeDevices.sudo_path(lang.code());
    match before {
        Some(before) => format!("{path}&before={before}"),
        None => path,
    }
}

async fn native_devices_page(
    State(service): State<Credentials>,
    Extension(lang): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    Query(query): Query<DeviceQuery>,
) -> Result<Response, StatusCode> {
    let Some(owner) = session.account_id().await else {
        return Ok(redirect(&format!("/{}/login", lang.code())));
    };
    let hash = session
        .identity_hash()
        .await
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let before = query.cursor()?;
    let (entries, next) = native_devices::list(&service.pool, owner, before)
        .await
        .map_err(unavailable)?;
    let recent = service.require_sudo(&hash).await.map_err(unavailable)? == Some(owner);
    let can_revoke = entries.iter().any(Device::can_revoke);
    let csrf = if recent && can_revoke {
        session.csrf_token().await.map_err(unavailable)?
    } else {
        String::new()
    };
    let revoked = session
        .get(DEVICE_REVOKED)
        .await
        .map_err(unavailable)?
        .unwrap_or(false);
    if revoked {
        session
            .set(DEVICE_REVOKED, &false)
            .await
            .map_err(unavailable)?;
    }
    let path = SudoReturn::NativeDevices.path(lang.code());
    Ok(oteryn_web::render(&NativeDevicesPage {
        lang,
        entries,
        action: device_page_path(path.clone(), before),
        path,
        next,
        older: before.is_some(),
        confirm: (!recent && can_revoke).then(|| device_sudo_path(lang, before)),
        recent,
        csrf,
        revoked,
        lane: native_enrollment_status(&service.pool).await,
    }))
}

async fn native_enrollment_status(pool: &sqlx::PgPool) -> &'static str {
    use oteryn_gameauth::devices::{NativeAuthority, PlatformAuthority};
    let get = |key: &str| std::env::var(key).ok();
    if get("OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED").as_deref() != Some("true") {
        return "native-devices-disabled";
    }
    if !oteryn_core::restricted_environment(get)
        || ![
            "OTERYN_NATIVE_TLS_BIND",
            "OTERYN_NATIVE_TLS_CERT_FILE",
            "OTERYN_NATIVE_TLS_KEY_FILE",
        ]
        .iter()
        .all(|key| get(key).is_some_and(|value| !value.trim().is_empty()))
    {
        return "native-devices-restricted";
    }
    let authority = PlatformAuthority {
        oauth: oteryn_gameauth::oauth::Config::from_env(),
        projection_authority: String::new(),
    };
    if authority.deployment_ready().is_err() {
        return "native-devices-restricted";
    }
    let clients: Vec<_> = authority
        .oauth
        .clients
        .iter()
        .filter_map(|client| native_devices::parse_family(&client.client_id).ok())
        .filter(|id| {
            (1..=8).contains(&id.get_version_num()) && id.get_variant() == uuid::Variant::RFC4122
        })
        .collect();
    if matches!(
        native_devices::has_native_client(pool, &clients).await,
        Ok(true)
    ) {
        "native-devices-enabled"
    } else {
        "native-devices-restricted"
    }
}

fn unavailable(_: sqlx::Error) -> StatusCode {
    StatusCode::SERVICE_UNAVAILABLE
}

#[derive(serde::Deserialize)]
struct DeviceInput {
    family: String,
}

async fn revoke_native_device(
    State(service): State<Credentials>,
    Extension(lang): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    Extension(limiter): Extension<RateLimiter>,
    oteryn_web::ratelimit::ClientSource(peer): oteryn_web::ratelimit::ClientSource,
    Query(query): Query<DeviceQuery>,
    Form(input): Form<DeviceInput>,
) -> Result<Response, StatusCode> {
    let owner = session.account_id().await.ok_or(StatusCode::UNAUTHORIZED)?;
    let hash = session
        .identity_hash()
        .await
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if let Err(response) = check(
        &limiter,
        &session,
        peer,
        NamedPolicy::IdentitySecurityMutation,
        lang,
    )
    .await
    {
        return Ok(*response);
    }
    let family =
        native_devices::parse_family(&input.family).map_err(|_| StatusCode::BAD_REQUEST)?;
    let before = query.cursor()?;
    let target = SudoReturn::NativeDevices;
    match native_devices::revoke(&service.pool, owner, &hash, family)
        .await
        .map_err(unavailable)?
    {
        Revocation::Denied => Err(StatusCode::UNAUTHORIZED),
        Revocation::Confirm => Ok(Redirect::to(&device_sudo_path(lang, before)).into_response()),
        Revocation::Missing => Err(StatusCode::NOT_FOUND),
        Revocation::Revoked => {
            session
                .set(DEVICE_REVOKED, &true)
                .await
                .map_err(unavailable)?;
            Ok(Redirect::to(&device_page_path(target.path(lang.code()), before)).into_response())
        }
    }
}
