use super::{Panel, StaffSession, language, text};
use crate::rbac::{
    AccountStateReader, CheckContext, Error, MutationAuthorization, Permission,
    staff::{self, InvitationKey, InviteError, NewInvitation, PendingInvitation},
};
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{Path, Query, State, rejection::FormRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware,
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use oteryn_web::{
    Language,
    ratelimit::{ClientSource, Denial, Keys, NamedPolicy, RateLimiter},
    session::{BrowserSession, SessionLayer},
};
use serde::Deserialize;
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

pub(super) const PATH: &str = "/admin/roles/invitations";

pub(super) async fn allowed<A: AccountStateReader>(
    panel: &Panel<impl StaffSession, A>,
    actor: CheckContext,
    permission: Permission,
) -> Result<bool, Error> {
    match panel.auth.check(actor, permission).await {
        Ok(()) => Ok(true),
        Err(Error::Denied) => Ok(false),
        Err(error) => Err(error),
    }
}

#[derive(Template)]
#[template(path = "admin/staff_invitations.html", config = "src/web_askama.toml")]
struct ListPage {
    lang: &'static str,
    csrf: String,
    request_key: Uuid,
    roles: Vec<(Uuid, String)>,
    pending: Vec<PendingInvitation>,
    can_create: bool,
    can_list: bool,
    can_revoke: bool,
    notice: Option<&'static str>,
}

impl ListPage {
    fn label(&self, key: &str) -> String {
        text(self.lang, key)
    }
}

#[derive(Deserialize)]
pub(super) struct ListQuery {
    result: Option<String>,
}

pub(super) async fn list<I: StaffSession, A: AccountStateReader>(
    State(panel): State<Arc<Panel<I, A>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> Result<Response, StatusCode> {
    let lang = language(&headers);
    let unavailable = |_| StatusCode::SERVICE_UNAVAILABLE;
    let can_list = allowed(&panel, actor, Permission::ListStaffInvites)
        .await
        .map_err(unavailable)?;
    let can_create = allowed(&panel, actor, Permission::CreateStaffInvite)
        .await
        .map_err(unavailable)?;
    if !can_list && !can_create {
        return Err(StatusCode::FORBIDDEN);
    }
    let can_revoke = can_list
        && allowed(&panel, actor, Permission::RevokeStaffInvite)
            .await
            .map_err(unavailable)?;
    let delivery_unavailable = can_create && issuance_key().is_none();
    let can_create = can_create && !delivery_unavailable;
    let roles = if can_create {
        staff::delegable_roles(&panel.pool, actor.account)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    } else {
        Vec::new()
    };
    let pending = if can_list {
        staff::pending(&panel.pool, actor.account)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    } else {
        Vec::new()
    };
    let csrf = session
        .csrf_token()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let notice = match query.result.as_deref() {
        Some("created") => Some("invite-created"),
        Some("revoked") => Some("invite-revoked"),
        _ if delivery_unavailable => Some("invite-service-unavailable"),
        _ => None,
    };
    Ok(oteryn_web::render(&ListPage {
        lang,
        csrf,
        request_key: Uuid::now_v7(),
        roles,
        pending,
        can_create,
        can_list,
        can_revoke,
        notice,
    }))
}

#[derive(Deserialize)]
pub(super) struct CreateForm {
    request_key: Option<Uuid>,
    email: String,
    role: Uuid,
    days: i32,
}

fn issuance_key() -> Option<InvitationKey> {
    let mail_configured = [
        "OTERYN_SMTP_HOST",
        "OTERYN_SMTP_USERNAME",
        "OTERYN_SMTP_PASSWORD",
        "OTERYN_MAIL_FROM",
        "OTERYN_PUBLIC_ORIGIN",
    ]
    .into_iter()
    .all(|setting| std::env::var_os(setting).is_some_and(|value| !value.is_empty()));
    mail_configured.then(InvitationKey::configured).flatten()
}

pub(super) async fn create<I: StaffSession, A: AccountStateReader>(
    State(panel): State<Arc<Panel<I, A>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(auth): Extension<MutationAuthorization>,
    headers: HeaderMap,
    form: Result<Form<CreateForm>, FormRejection>,
) -> Response {
    let lang = language(&headers);
    let Form(form) = match form {
        Ok(form) => form,
        Err(error) => {
            let status = match error.status() {
                StatusCode::UNPROCESSABLE_ENTITY => StatusCode::BAD_REQUEST,
                status => status,
            };
            return admin_notice(lang, status, "invite-invalid-input");
        }
    };
    let Some(key) = issuance_key() else {
        return admin_notice(
            lang,
            StatusCode::SERVICE_UNAVAILABLE,
            "invite-service-unavailable",
        );
    };
    let input = NewInvitation {
        request_key: form.request_key,
        email: &form.email,
        role: form.role,
        days: form.days,
        locale: lang,
    };
    match staff::create(&panel.pool, &auth, actor, &key, input).await {
        Ok(_) => Redirect::to("/admin/roles/invitations?result=created").into_response(),
        Err(error) => admin_error(lang, error),
    }
}

pub(super) async fn revoke<I: StaffSession, A: AccountStateReader>(
    State(panel): State<Arc<Panel<I, A>>>,
    Extension(actor): Extension<CheckContext>,
    Extension(auth): Extension<MutationAuthorization>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let lang = language(&headers);
    let Ok(id) = id.parse::<Uuid>() else {
        return admin_notice(lang, StatusCode::BAD_REQUEST, "invite-invalid-input");
    };
    match staff::revoke(&panel.pool, &auth, actor, id).await {
        Ok(()) => Redirect::to("/admin/roles/invitations?result=revoked").into_response(),
        Err(error) => admin_error(lang, error),
    }
}

fn admin_error(lang: &'static str, error: InviteError) -> Response {
    let (status, key) = match error {
        InviteError::Rbac(Error::InvalidInput | Error::RoleNotFound) => {
            (StatusCode::BAD_REQUEST, "invite-invalid-input")
        }
        InviteError::Duplicate => (StatusCode::CONFLICT, "invite-duplicate"),
        InviteError::Limit => (StatusCode::TOO_MANY_REQUESTS, "invite-limit"),
        InviteError::Rbac(Error::Denied) => (StatusCode::FORBIDDEN, "invite-forbidden"),
        InviteError::Unavailable => (StatusCode::NOT_FOUND, "invite-unavailable"),
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            "invite-service-unavailable",
        ),
    };
    admin_notice(lang, status, key)
}

fn admin_notice(lang: &'static str, status: StatusCode, key: &str) -> Response {
    (
        status,
        oteryn_web::render(&Notice {
            lang,
            title: text(lang, "invite-title"),
            message: text(lang, key),
        }),
    )
        .into_response()
}

#[derive(Template)]
#[template(
    path = "admin/staff_invitation_notice.html",
    config = "src/web_askama.toml"
)]
struct Notice {
    lang: &'static str,
    title: String,
    message: String,
}
impl Notice {
    fn label(&self, key: &str) -> String {
        text(self.lang, key)
    }
}

pub(super) fn acceptance_router(pool: PgPool, config: super::PanelConfig) -> Router {
    if !config.admin_panel {
        return Router::new();
    }
    let mut layer = SessionLayer::new(pool.clone());
    layer.csrf.trusted_origins =
        trusted_origins(std::env::var("OTERYN_PUBLIC_ORIGIN").ok().as_deref());
    let csrf = layer.csrf.clone();
    Router::new()
        .route("/{lang}/staff-invitation", get(confirm).post(accept))
        .route_layer(middleware::from_fn_with_state(
            layer,
            oteryn_web::session::middleware,
        ))
        .route_layer(Extension(csrf))
        .route_layer(Extension(config.csrf_origin()))
        .route_layer(middleware::map_response(invitation_headers))
        .with_state(pool)
}

/// Compare browser Origin headers with the public origin serialized the same
/// way the browser does, as the public registration forms do.
fn trusted_origins(configured: Option<&str>) -> Vec<String> {
    configured
        .and_then(oteryn_notify::smtp::public_origin)
        .into_iter()
        .collect()
}

async fn invitation_headers(mut response: Response) -> Response {
    for (name, value) in [
        (header::CACHE_CONTROL, "no-store, private"),
        (header::REFERRER_POLICY, "strict-origin"),
        (
            header::CONTENT_SECURITY_POLICY,
            oteryn_web::chrome::PORTAL_CONTENT_SECURITY_POLICY,
        ),
    ] {
        response
            .headers_mut()
            .insert(name, HeaderValue::from_static(value));
    }
    response
}

#[derive(Template)]
#[template(path = "admin/staff_invitation.html", config = "src/web_askama.toml")]
struct Confirmation {
    lang: &'static str,
    message: &'static str,
    token: String,
    csrf: String,
    role: String,
    staff_login: String,
    registration_available: bool,
}
impl Confirmation {
    fn sign_in(&mut self, login: bool, signup: bool) {
        self.registration_available = signup;
        self.message = if !login {
            "invite-login-paused"
        } else if signup {
            "invite-sign-in"
        } else {
            "invite-sign-in-only"
        };
    }

    fn label(&self, key: &str) -> String {
        text(self.lang, key)
    }
    fn response(&self, status: StatusCode) -> Response {
        (status, oteryn_web::render(self)).into_response()
    }
}

#[derive(Deserialize)]
struct Link {
    #[serde(default)]
    token: String,
}

async fn check_link(
    limiter: &RateLimiter,
    source: ClientSource,
    token: &str,
) -> Result<(), Denial> {
    let mut keys = Keys::source(source.0);
    keys.token = Some(token.to_owned());
    limiter
        .check(NamedPolicy::IdentityEmailToken, &[keys])
        .await
}

fn limit_response(page: &Confirmation, denial: Denial) -> Response {
    let language = if page.lang == "en" {
        Language::En
    } else {
        Language::Pl
    };
    denial.response(language, false)
}

fn confirmation(lang: &str) -> Result<Confirmation, StatusCode> {
    let lang = match lang {
        "pl" => "pl",
        "en" => "en",
        _ => return Err(StatusCode::NOT_FOUND),
    };
    Ok(Confirmation {
        lang,
        message: "invite-unavailable",
        token: String::new(),
        csrf: String::new(),
        role: String::new(),
        staff_login: String::new(),
        registration_available: false,
    })
}

async fn confirm(
    State(pool): State<PgPool>,
    Extension(session): Extension<BrowserSession>,
    Extension(limiter): Extension<RateLimiter>,
    source: ClientSource,
    Path(lang): Path<String>,
    Query(link): Query<Link>,
    onboarding: Option<Extension<oteryn_web::register::OnboardingAvailability>>,
) -> Result<Response, StatusCode> {
    let mut page = confirmation(&lang)?;
    let onboarding = oteryn_web::register::OnboardingAvailability::or_available(onboarding);
    let login = onboarding.login;
    if link.token.is_empty() {
        return Ok(page.response(StatusCode::OK));
    }
    if !staff::valid_token(&link.token) {
        return Ok(page.response(StatusCode::NOT_FOUND));
    }
    let Some(account) = session.account_id().await else {
        page.sign_in(login, onboarding.signup());
        return Ok(page.response(StatusCode::OK));
    };
    if let Err(denial) = check_link(&limiter, source, &link.token).await {
        return Ok(limit_response(&page, denial));
    }
    let (role, enrolled) = match staff::preview(&pool, account, &link.token).await {
        Ok(preview) => preview,
        Err(error) => {
            return Ok(accept_error(page, error, login));
        }
    };
    if !enrolled {
        return Ok(accept_error(page, InviteError::Mfa, login));
    }
    page.token = link.token;
    page.role = role;
    page.message = "invite-confirm";
    page.csrf = session
        .csrf_token()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(page.response(StatusCode::OK))
}

async fn accept(
    State(pool): State<PgPool>,
    (Extension(staff_origin), Extension(session)): (Extension<String>, Extension<BrowserSession>),
    Extension(limiter): Extension<RateLimiter>,
    source: ClientSource,
    Path(lang): Path<String>,
    onboarding: Option<Extension<oteryn_web::register::OnboardingAvailability>>,
    Form(link): Form<Link>,
) -> Result<Response, StatusCode> {
    let mut page = confirmation(&lang)?;
    let onboarding = oteryn_web::register::OnboardingAvailability::or_available(onboarding);
    let login = onboarding.login;
    let (Some(account), Some(session_hash)) =
        (session.account_id().await, session.identity_hash().await)
    else {
        page.sign_in(login, onboarding.signup());
        return Ok(page.response(StatusCode::UNAUTHORIZED));
    };
    if !staff::valid_token(&link.token) {
        return Ok(page.response(StatusCode::NOT_FOUND));
    }
    if let Err(denial) = check_link(&limiter, source, &link.token).await {
        return Ok(limit_response(&page, denial));
    }
    match staff::accept(&pool, account, &session_hash, &link.token).await {
        Ok(()) => {
            if !login {
                page.message = "invite-accepted-paused";
                return Ok(page.response(StatusCode::OK));
            }
            page.message = "invite-accepted";
            page.staff_login = format!("{staff_origin}/{lang}/login");
            Ok(page.response(StatusCode::OK))
        }
        Err(error) => Ok(accept_error(page, error, login)),
    }
}

fn accept_error(mut page: Confirmation, error: InviteError, login: bool) -> Response {
    let status = match error {
        InviteError::Mfa => {
            page.message = if login {
                "invite-mfa"
            } else {
                "invite-mfa-paused"
            };
            StatusCode::FORBIDDEN
        }
        InviteError::Unavailable => StatusCode::NOT_FOUND,
        _ => {
            page.message = "invite-service-unavailable";
            StatusCode::SERVICE_UNAVAILABLE
        }
    };
    page.response(status)
}

#[cfg(test)]
mod origin_tests {
    use super::trusted_origins;

    #[test]
    fn invitation_csrf_trusts_the_browser_serialized_public_origin() {
        for (configured, browser) in [
            (
                "https://PORTAL.example.test:443/",
                "https://portal.example.test",
            ),
            ("https://portal.example.test", "https://portal.example.test"),
            (
                "https://portal.example.test:8443/",
                "https://portal.example.test:8443",
            ),
            ("http://localhost:80/", "http://localhost"),
        ] {
            assert_eq!(trusted_origins(Some(configured)), [browser], "{configured}");
        }
        for invalid in [
            "ftp://portal.example.test",
            "https://user@portal.example.test",
            "https://portal.example.test/path",
            "https://portal.example.test/#fragment",
        ] {
            assert!(trusted_origins(Some(invalid)).is_empty(), "{invalid}");
        }
        assert!(trusted_origins(None).is_empty());
    }
}
