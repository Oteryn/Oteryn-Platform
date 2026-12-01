//! Binary composition adapter; identity does not depend on the web router.
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{OriginalUri, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use fluent_bundle::{FluentBundle, FluentResource};
use oteryn_admin::rbac::{CheckContext, MutationAuthorization, Permission};
use oteryn_identity::{
    accounts::Accounts,
    credentials::{self, Credentials, Outcome, PasswordChange},
    export::{EXPORT_REAUTH_QUERY, ExportConfig},
    native_devices::{self, Device, Revocation},
    navigation::SudoReturn,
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
fn configured_service(pool: sqlx::PgPool) -> Option<Credentials> {
    // Security messages never use unsubscribe links.
    let unsubscribe =
        oteryn_notify::Unsubscribe::new(vec![0; 32], "https://localhost/unsubscribe".into())
            .ok()?;
    Some(Credentials {
        pool: pool.clone(),
        enabled: oteryn_identity::navigation::sudo_enabled(),
        revoker: Arc::new(credentials::TransactionalRevoker),
        notifications: Arc::new(oteryn_notify::Notifications {
            pool: pool.clone(),
            accounts: Arc::new(AccountState(Accounts { pool })),
            unsubscribe,
        }),
    })
}

pub fn configured_router(pool: sqlx::PgPool, closure_intake: bool) -> Router {
    configured_service(pool).map_or_else(Router::new, |service| router(service, closure_intake))
}

pub(crate) fn configured_staff_router(
    pool: sqlx::PgPool,
) -> Result<Router, Box<dyn std::error::Error>> {
    if std::env::var("OTERYN_ADMIN_CONSOLE").as_deref() != Ok("true")
        || std::env::var("OTERYN_ADMIN_PANEL").as_deref() != Ok("true")
    {
        return Ok(Router::new());
    }
    configured_service(pool).map_or_else(|| Ok(Router::new()), sanction_confirmation_router)
}

const SANCTION_CONFIRMATION: &str = "/admin/console/sanctions/confirm";

fn sanction_confirmation_router(
    service: Credentials,
) -> Result<Router, Box<dyn std::error::Error>> {
    let pool = service.pool.clone();
    let routes = Router::new()
        .route(SANCTION_CONFIRMATION, get(show_sudo).post(sudo))
        .layer(Extension(ClosureIntake(false)))
        .layer(axum::middleware::from_fn_with_state(
            RateLimiter::new(pool.clone()),
            oteryn_web::ratelimit::supply,
        ))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(8192))
        .with_state(service);
    let routes = oteryn_admin::web::configured_guard(routes, pool, Permission::GameSanctionRead)?;
    Ok(oteryn_web::ratelimit::finish_routes(routes))
}

#[derive(Clone, Copy)]
struct ClosureIntake(bool);

pub(crate) fn router(service: Credentials, closure_intake: bool) -> Router {
    let mut sessions = SessionLayer::new(service.pool.clone());
    sessions.csrf.trusted_origins = std::env::var("OTERYN_PUBLIC_ORIGIN")
        .ok()
        .into_iter()
        .collect();
    let limiter = RateLimiter::new(service.pool.clone());
    let mut routes = Router::new();
    for prefix in ["", "/pl", "/en"] {
        routes = routes.route(&format!("{prefix}/account/sudo"), get(show_sudo).post(sudo));
        if service.enabled {
            routes = routes
                .route(
                    &format!("{prefix}/password/change"),
                    get(show_password).post(change).put(change),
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
    }
    let routes = routes
        .layer(Extension(ClosureIntake(closure_intake)))
        .route_layer(axum::middleware::from_fn_with_state(
            sessions,
            session::middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            limiter,
            oteryn_web::ratelimit::supply,
        ))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(8192))
        .with_state(service);
    oteryn_web::ratelimit::finish_routes(routes)
}
async fn security_landing(Extension(lang): Extension<Language>) -> Redirect {
    Redirect::to(&format!("/{}/password/change", lang.code()))
}

#[derive(Template)]
#[template(
    source = "<!doctype html><html lang=\"{{ lang }}\"><head><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{{ title }}</title><link rel=\"stylesheet\" href=\"/static/css/tokens.css\"><link rel=\"stylesheet\" href=\"/static/css/components.css\"></head><body class=\"op-theme\"><main class=\"op-card op-stack\" id=\"main\"><h1>{{ title }}</h1>{% if failed %}<p role=\"alert\">{{ error }}</p>{% endif %}<form class=\"op-stack\" method=\"post\"><input type=\"hidden\" name=\"_csrf\" value=\"{{ csrf }}\"><p><label for=\"current\">{{ current }}</label><br><input class=\"op-input\" id=\"current\" type=\"password\" name=\"current_password\" autocomplete=\"current-password\" maxlength=\"1024\" required></p>{% if change %}<p><label for=\"new\">{{ new }}</label><br><input class=\"op-input\" id=\"new\" type=\"password\" name=\"password\" autocomplete=\"new-password\" minlength=\"10\" maxlength=\"256\" required></p><p><label for=\"confirm\">{{ confirm }}</label><br><input class=\"op-input\" id=\"confirm\" type=\"password\" name=\"password_confirmation\" autocomplete=\"new-password\" required></p>{% endif %}<button class=\"op-button op-button--primary\" type=\"submit\">{{ submit }}</button></form>{% if change %}<p><a href=\"{{ native_devices }}\">{{ native_devices_label }}</a></p>{% endif %}{% if !back.is_empty() %}<p><a href=\"{{ back }}\">{{ back_label }}</a></p>{% endif %}</main></body></html>",
    ext = "html"
)]
struct Page {
    lang: &'static str,
    title: String,
    current: String,
    new: String,
    confirm: String,
    submit: String,
    csrf: String,
    change: bool,
    failed: bool,
    error: String,
    back: String,
    back_label: String,
    native_devices: String,
    native_devices_label: String,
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
    change: bool,
    target: SudoTarget,
) -> Result<Response, StatusCode> {
    if session.account_id().await.is_none() {
        return Ok(redirect("/login"));
    }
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
        submit: text(lang, "submit"),
        csrf: session
            .csrf_token()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
        change,
        failed: session
            .get(FAILED)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            .unwrap_or(false),
        error: text(
            lang,
            match (change, breached) {
                (false, _) => "sudo-refused",
                (true, true) => "breached",
                (true, false) => "refused",
            },
        ),
        back: match target {
            SudoTarget::Account(SudoReturn::Security, ..)
                if oteryn_identity::navigation::overview_enabled() =>
            {
                "/account".into()
            }
            SudoTarget::Account(SudoReturn::Security, ..) => String::new(),
            target => target.destination(lang),
        },
        native_devices: SudoReturn::NativeDevices.path(lang.code()),
        native_devices_label: lang.text("shell-account-native-devices"),
        back_label: match target {
            SudoTarget::Account(SudoReturn::Security, ..) => {
                lang.text("shell-account-overview-back")
            }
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
async fn show_password(
    Extension(lang): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
) -> Result<Response, StatusCode> {
    page(
        lang,
        session,
        true,
        SudoTarget::Account(SudoReturn::default(), "", None),
    )
    .await
}
#[derive(serde::Deserialize)]
struct SudoQuery {
    #[serde(default)]
    return_to: SudoReturn,
    #[serde(flatten)]
    devices: DeviceQuery,
}

impl SudoQuery {
    fn device_cursor(&self) -> Result<Option<uuid::Uuid>, StatusCode> {
        match self.return_to {
            SudoReturn::NativeDevices => self.devices.cursor(),
            _ => Ok(None),
        }
    }
}

async fn show_sudo(
    State(service): State<Credentials>,
    Extension(intake): Extension<ClosureIntake>,
    Extension(lang): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    OriginalUri(uri): OriginalUri,
) -> Result<Response, StatusCode> {
    let (lang, target) = sudo_target(&uri, lang)?;
    if !service.enabled
        && let SudoTarget::Account(return_to, ..) = target
    {
        let account = session.account_id().await.ok_or(StatusCode::NOT_FOUND)?;
        check_closure_sudo(&service.pool, return_to, intake, account).await?;
    }
    page(lang, session, false, target).await
}

async fn check_closure_sudo<'a>(
    db: impl sqlx::PgExecutor<'a>,
    target: SudoReturn,
    intake: ClosureIntake,
    account: uuid::Uuid,
) -> Result<(), StatusCode> {
    if !matches!(target, SudoReturn::Closure) {
        return Err(StatusCode::NOT_FOUND);
    }
    if intake.0
        || oteryn_identity::termination::pending_closure(db, account)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    {
        Ok(())
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}

#[derive(Clone, Copy)]
enum SudoTarget {
    Account(SudoReturn, &'static str, Option<uuid::Uuid>),
    SanctionReview(Option<uuid::Uuid>, Option<uuid::Uuid>),
}

impl SudoTarget {
    fn destination(self, lang: Language) -> String {
        match self {
            Self::Account(target, _, before) => device_page_path(target.path(lang.code()), before),
            Self::SanctionReview(id, before) => {
                Self::review_path("/admin/console/sanctions", lang, id, before)
            }
        }
    }

    fn confirmation_path(self, lang: Language) -> String {
        match self {
            Self::Account(_, query, before) => {
                let mut path = format!("/{}/account/sudo{query}", lang.code());
                if let Some(before) = before {
                    path.push_str(&format!("&before={before}"));
                }
                path
            }
            Self::SanctionReview(id, before) => {
                Self::review_path(SANCTION_CONFIRMATION, lang, id, before)
            }
        }
    }

    fn review_path(
        path: &str,
        lang: Language,
        id: Option<uuid::Uuid>,
        before: Option<uuid::Uuid>,
    ) -> String {
        let mut path = format!("{path}?lang={}", lang.code());
        if let Some(id) = id {
            path.push_str(&format!("&id={id}"));
        }
        if let Some(before) = before {
            path.push_str(&format!("&before={before}"));
        }
        path
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SanctionQuery {
    lang: String,
    id: Option<uuid::Uuid>,
    before: Option<uuid::Uuid>,
}

fn sudo_target(
    uri: &axum::http::Uri,
    lang: Language,
) -> Result<(Language, SudoTarget), StatusCode> {
    if uri.path() == SANCTION_CONFIRMATION {
        let Query(query) =
            Query::<SanctionQuery>::try_from_uri(uri).map_err(|_| StatusCode::BAD_REQUEST)?;
        let lang = match query.lang.as_str() {
            "pl" => Language::Pl,
            "en" => Language::En,
            _ => return Err(StatusCode::BAD_REQUEST),
        };
        if (query.id.is_some() && query.before.is_some())
            || [query.id, query.before]
                .into_iter()
                .flatten()
                .any(|id| id.get_version_num() != 7 || id.get_variant() != uuid::Variant::RFC4122)
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        return Ok((lang, SudoTarget::SanctionReview(query.id, query.before)));
    }
    if ExportConfig::configured().enabled && uri.query() == Some(EXPORT_REAUTH_QUERY) {
        return Ok((
            lang,
            SudoTarget::Account(SudoReturn::Export, "?continue=account-export", None),
        ));
    }
    let Query(query) =
        Query::<SudoQuery>::try_from_uri(uri).map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok((
        lang,
        SudoTarget::Account(
            query.return_to,
            query.return_to.query(),
            query.device_cursor()?,
        ),
    ))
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
    Extension(lang): Extension<Language>,
    State(service): State<Credentials>,
    Extension(session): Extension<BrowserSession>,
    Extension(limiter): Extension<RateLimiter>,
    oteryn_web::ratelimit::ClientSource(peer): oteryn_web::ratelimit::ClientSource,
    headers: HeaderMap,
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
    match service
        .change(
            &hash,
            PasswordChange {
                current_password: input.current_password,
                password: input.password,
                password_confirmation: input.password_confirmation,
            },
        )
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    {
        Outcome::Changed => {
            session::rotate(&session, PrivilegeChange::Logout)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            Ok(redirect("/login"))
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
    }
}
async fn sudo(
    (Extension(intake), Extension(lang)): (Extension<ClosureIntake>, Extension<Language>),
    State(service): State<Credentials>,
    Extension(session): Extension<BrowserSession>,
    Extension(limiter): Extension<RateLimiter>,
    oteryn_web::ratelimit::ClientSource(peer): oteryn_web::ratelimit::ClientSource,
    parts: axum::http::request::Parts,
    Form(input): Form<Input>,
) -> Result<Response, StatusCode> {
    let (lang, target) = sudo_target(&parts.uri, lang)?;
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
    let mut tx = service
        .pool
        .begin()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if matches!(target, SudoTarget::SanctionReview(..)) {
        oteryn_db::mutation_budget(&mut tx)
            .await
            .map_err(unavailable)?;
    }
    let Some((id, password)) = credentials::authenticated(&mut tx, &hash)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    else {
        return Err(StatusCode::UNAUTHORIZED);
    };
    if !service.enabled
        && let SudoTarget::Account(return_to, ..) = target
    {
        check_closure_sudo(&mut *tx, return_to, intake, id).await?;
    }
    let confirmed = credentials::verify(input.current_password, password)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if matches!(target, SudoTarget::SanctionReview(..)) {
        let context = parts
            .extensions
            .get::<CheckContext>()
            .ok_or(StatusCode::FORBIDDEN)?;
        let authority = parts
            .extensions
            .get::<MutationAuthorization>()
            .ok_or(StatusCode::FORBIDDEN)?;
        if id != context.account {
            return Err(StatusCode::FORBIDDEN);
        }
        authority
            .check_in(&mut tx, *context, Permission::GameSanctionRead)
            .await
            .map_err(|error| match error {
                oteryn_admin::rbac::Error::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::FORBIDDEN,
            })?;
    }
    if !confirmed {
        tx.rollback()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        return refuse_to(&session, &target.confirmation_path(lang)).await;
    }
    let until = credentials::record_sudo_confirmation(&mut tx, id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let rotation = session::rotate_in_transaction(&session, &mut tx, until)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    tx.commit()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    session::apply_rotation(&session, rotation).await;
    Ok(redirect(&target.destination(lang)))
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
async fn refuse(
    lang: Language,
    session: &BrowserSession,
    path: &str,
) -> Result<Response, StatusCode> {
    refuse_to(session, &format!("/{}/{path}", lang.code())).await
}

async fn refuse_to(session: &BrowserSession, path: &str) -> Result<Response, StatusCode> {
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
