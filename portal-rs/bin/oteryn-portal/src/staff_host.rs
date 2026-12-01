//! The dedicated browser host exposes only the staff console and its dependencies.
use axum::{
    Router,
    extract::{Request, State},
    http::{Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
};
use oteryn_admin::web::PanelConfig;
use oteryn_web::{
    Language,
    chrome::Shell,
    csrf::CsrfConfig,
    session::{BrowserSession, SessionKey},
};
use serde::Deserialize;

const RETURN: SessionKey<Option<String>> = SessionKey::new("identity.staff_return");

#[derive(Clone)]
pub(crate) struct StaffHost {
    origin: String,
    destination: Option<String>,
}

#[derive(Deserialize)]
struct LoginQuery {
    next: String,
}

pub(crate) fn configured(app: Router) -> Result<Router, Box<dyn std::error::Error>> {
    let config = PanelConfig::configured()?;
    let public = std::env::var("OTERYN_PUBLIC_ORIGIN").ok();
    if shares_public_host(&config.host, public.as_deref()) {
        if !oteryn_identity::navigation::mfa_enabled() {
            return Ok(app);
        }
        return Ok(app.layer(middleware::from_fn_with_state(config, shared_boundary)));
    }
    Ok(layer(app, config))
}

fn shares_public_host(host: &str, public_origin: Option<&str>) -> bool {
    public_origin
        .and_then(|origin| origin.split_once("://"))
        .map(|(_, authority)| authority.trim_end_matches('/'))
        .is_some_and(|authority| !host.is_empty() && authority.eq_ignore_ascii_case(host))
}

/// Validated destination from this login request on the shared host.
#[derive(Clone)]
pub(crate) struct SharedStaffReturn(Option<String>);

impl SharedStaffReturn {
    pub(crate) fn destination(&self) -> Option<&str> {
        self.0.as_deref()
    }
}

fn login_destination(request: &Request) -> Option<String> {
    if !login_path(request.uri().path())
        || !matches!(*request.method(), Method::GET | Method::HEAD | Method::POST)
    {
        return None;
    }
    let input: LoginQuery = serde_urlencoded::from_str(request.uri().query()?).ok()?;
    oteryn_admin::web::admin_return_path(&input.next).map(str::to_owned)
}

pub(crate) fn login_suffix(destination: Option<&str>) -> String {
    if let Some(destination) = destination
        && let Ok(query) = serde_urlencoded::to_string([("next", destination)])
    {
        return format!("/login?{query}");
    }
    "/login".to_owned()
}

async fn shared_boundary(
    State(config): State<PanelConfig>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if (login_path(path) || matches!(unlocalized(path), "/mfa/challenge" | "/mfa/email"))
        && config.matches_host(request.headers())
    {
        let target = login_destination(&request);
        request.extensions_mut().insert(SharedStaffReturn(target));
    }
    next.run(request).await
}

fn layer(app: Router, config: PanelConfig) -> Router {
    if !config.admin_panel {
        return app;
    }
    app.layer(middleware::from_fn_with_state(config, boundary))
}

async fn boundary(State(config): State<PanelConfig>, mut request: Request, next: Next) -> Response {
    if !config.matches_host(request.headers()) {
        return next.run(request).await;
    }
    let path = request.uri().path();
    if matches!(path, "/" | "/en/" | "/pl/" | "/en" | "/pl")
        && matches!(*request.method(), Method::GET | Method::HEAD)
    {
        return Redirect::to("/admin").into_response();
    }
    if auth_path(path) {
        let destination = login_destination(&request);
        request.extensions_mut().insert(StaffHost {
            origin: config.csrf_origin(),
            destination,
        });
    } else if !under(unlocalized(path), "/admin")
        && !under(unlocalized(path), "/console")
        && !path.starts_with("/static/")
        && path != "/favicon.ico"
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    next.run(request).await
}

fn under(path: &str, root: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|tail| tail.starts_with('/'))
}

fn unlocalized(path: &str) -> &str {
    path.strip_prefix("/en")
        .or_else(|| path.strip_prefix("/pl"))
        .filter(|tail| tail.starts_with('/'))
        .unwrap_or(path)
}

fn login_path(path: &str) -> bool {
    matches!(unlocalized(path), "/login" | "/mfa/login")
}

fn auth_path(path: &str) -> bool {
    let path = unlocalized(path);
    matches!(
        path,
        "/login"
            | "/logout"
            | "/mfa/login"
            | "/mfa/challenge"
            | "/mfa/email"
            | "/mfa/disable"
            | "/mfa"
            | "/mfa/enroll"
            | "/mfa/confirm"
            | "/mfa/devices"
            | "/mfa/manage"
            | "/mfa/replace/confirm"
            | "/forgot-password"
            | "/recovery-key"
    ) || under(path, "/reset-password")
}

pub(crate) async fn shell(
    State(shell): State<Shell>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(staff) = request.extensions().get::<StaffHost>() else {
        return oteryn_content::discovery::shell(State(shell), request, next).await;
    };
    let origin = staff.origin.clone();
    // This runs inside the shared browser configuration and before session CSRF checks.
    request
        .extensions_mut()
        .get_or_insert_default::<CsrfConfig>()
        .trusted_origins = vec![origin];
    next.run(request).await
}

impl StaffHost {
    pub(crate) fn destination(&self) -> Option<&str> {
        self.destination.as_deref()
    }
}

// Written only to the freshly rotated session, before publishing the challenge
// token. Login GETs and retries never write a destination into an existing challenge.
pub(crate) async fn keep_return(
    session: &BrowserSession,
    target: Option<&str>,
) -> Result<(), sqlx::Error> {
    if let Some(target) = target {
        session.set(RETURN, &Some(target.to_owned())).await?;
    }
    Ok(())
}

pub(crate) async fn pending_return(session: &BrowserSession) -> Result<Option<String>, StatusCode> {
    let target = session
        .get(RETURN)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .flatten();
    Ok(target.filter(|path| oteryn_admin::web::admin_return_path(path).is_some()))
}

pub(crate) async fn take_return(session: &BrowserSession) -> Result<Option<String>, StatusCode> {
    let target = pending_return(session).await?;
    if target.is_some() {
        session
            .set(RETURN, &None)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    }
    Ok(target)
}

pub(crate) fn return_after_login(target: Option<&str>) -> Response {
    Redirect::to(target.unwrap_or("/admin")).into_response()
}

pub(crate) fn title(language: Language) -> String {
    language.text("shell-staff-login")
}

#[cfg(test)]
mod tests;
