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

/// The shared host keeps public login and carries only role confirmation returns.
#[derive(Clone)]
pub(crate) struct SharedStaffReturn(Option<String>);

impl SharedStaffReturn {
    pub(crate) async fn remember(&self, session: &BrowserSession) -> Result<(), sqlx::Error> {
        keep_return(session, self.0.clone()).await
    }

    pub(crate) fn destination(&self) -> Option<&str> {
        self.0.as_deref()
    }
}

fn shared_return_path(target: &str) -> Option<&str> {
    let target = oteryn_admin::web::admin_return_path(target)?;
    let path = target.split_once('?').map_or(target, |(path, _)| path);
    matches!(path, "/en/admin/roles/confirm" | "/pl/admin/roles/confirm").then_some(target)
}

async fn shared_boundary(
    State(config): State<PanelConfig>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if login_flow_path(path) && config.matches_host(request.headers()) {
        let target = login_query(&request)
            .and_then(|input| shared_return_path(&input.next).map(str::to_owned));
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
        let mut destination = if login_flow_path(path) {
            login_query(&request).and_then(|input| {
                oteryn_admin::web::admin_return_path(&input.next).map(str::to_owned)
            })
        } else {
            None
        };
        if destination.is_none()
            && login_path(path)
            && request.method() == Method::GET
            && request.uri().query().is_some()
        {
            destination = Some("/admin".to_owned());
        }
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

fn login_flow_path(path: &str) -> bool {
    login_path(path) || matches!(unlocalized(path), "/mfa/challenge" | "/mfa/email")
}

fn login_query(request: &Request) -> Option<LoginQuery> {
    serde_urlencoded::from_str(request.uri().query()?).ok()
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

    pub(crate) async fn remember_return(&self, session: &BrowserSession) -> Result<(), StatusCode> {
        if self.destination.is_some() {
            session
                .set(RETURN, &self.destination)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        }
        Ok(())
    }
}

pub(crate) fn return_query(target: Option<&str>) -> String {
    target
        .and_then(|target| serde_urlencoded::to_string([("next", target)]).ok())
        .map_or_else(String::new, |query| format!("?{query}"))
}

pub(crate) fn validate_return(target: &str, dedicated: bool) -> Option<&str> {
    if dedicated {
        oteryn_admin::web::admin_return_path(target)
    } else {
        shared_return_path(target)
    }
}

/// Carry the staff-only target across the rotation that starts an MFA challenge.
pub(crate) async fn pending_return(
    session: &BrowserSession,
) -> Result<Option<String>, sqlx::Error> {
    Ok(session.get(RETURN).await?.flatten())
}

pub(crate) async fn keep_return(
    session: &BrowserSession,
    target: Option<String>,
) -> Result<(), sqlx::Error> {
    if target.is_some() {
        session.set(RETURN, &target).await?;
    }
    Ok(())
}

async fn take_return(session: &BrowserSession) -> Result<Option<String>, StatusCode> {
    let target = pending_return(session)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if target.is_some() {
        session
            .set(RETURN, &None)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    }
    Ok(target)
}

pub(crate) async fn take_shared_return(
    session: &BrowserSession,
) -> Result<Option<String>, StatusCode> {
    Ok(take_return(session)
        .await?
        .filter(|target| shared_return_path(target).is_some()))
}

pub(crate) async fn return_after_login(session: &BrowserSession) -> Result<Response, StatusCode> {
    let target = take_return(session).await?;
    Ok(Redirect::to(
        target
            .as_deref()
            .and_then(oteryn_admin::web::admin_return_path)
            .unwrap_or("/admin"),
    )
    .into_response())
}

pub(crate) fn title(language: Language) -> String {
    language.text("shell-staff-login")
}

#[cfg(test)]
mod tests;
