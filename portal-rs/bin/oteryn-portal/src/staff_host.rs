//! The dedicated browser host exposes only the staff console and its dependencies.
use axum::{
    Router,
    extract::{Request, State},
    http::{Method, StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
};
use oteryn_admin::web::PanelConfig;
use oteryn_web::{
    Language,
    chrome::Shell,
    csrf::CsrfConfig,
    session::{BrowserSession, SessionKey},
    staff_host::canonical_authority_for_scheme,
};
use serde::Deserialize;

const RETURN: SessionKey<Option<String>> = SessionKey::new("identity.staff_return");

#[derive(Clone)]
pub(crate) struct StaffHost {
    origin: String,
    destination: Option<String>,
}

/// The panel shares an authority with the player portal. Only an explicit
/// admin return should change the public MFA login's destination.
#[derive(Clone, Copy)]
pub(crate) struct SharedStaffHost;

#[derive(Deserialize)]
struct LoginQuery {
    next: String,
}

pub(crate) fn configured(app: Router) -> Result<Router, Box<dyn std::error::Error>> {
    let config = PanelConfig::configured()?;
    let public = std::env::var("OTERYN_PUBLIC_ORIGIN").ok();
    Ok(layer(app, config, public.as_deref()))
}

fn shares_public_host(host: &str, public_origin: Option<&str>) -> bool {
    // Uri discards fragments when parsing, so reject those from the raw origin.
    let Some(origin) = public_origin
        .filter(|origin| !origin.contains('#'))
        .and_then(|origin| origin.parse::<Uri>().ok())
    else {
        return false;
    };
    origin.path() == "/"
        && origin.query().is_none()
        && origin
            .authority()
            .zip(origin.scheme())
            .and_then(|(authority, scheme)| {
                canonical_authority_for_scheme(authority.as_str(), scheme)
            })
            .is_some_and(|authority| authority.eq_ignore_ascii_case(host))
}

fn layer(app: Router, config: PanelConfig, public_origin: Option<&str>) -> Router {
    if !config.admin_panel {
        return app;
    }
    if shares_public_host(&config.host, public_origin) {
        return app.layer(middleware::from_fn_with_state(config, shared_boundary));
    }
    app.layer(middleware::from_fn_with_state(config, boundary))
}

async fn shared_boundary(
    State(config): State<PanelConfig>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if (login_path(path) || unlocalized(path) == "/mfa/challenge")
        && config.matches_host(request.headers())
    {
        request.extensions_mut().insert(SharedStaffHost);
    }
    next.run(request).await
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
        let destination = if login_path(path) && request.method() == Method::GET {
            request
                .uri()
                .query()
                .map(|query| requested_return(query).unwrap_or_else(|| "/admin".to_owned()))
        } else {
            None
        };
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

fn requested_return(query: &str) -> Option<String> {
    let input: LoginQuery = serde_urlencoded::from_str(query).ok()?;
    oteryn_admin::web::admin_return_path(&input.next).map(str::to_owned)
}

impl SharedStaffHost {
    pub(crate) async fn remember_return(
        &self,
        session: &BrowserSession,
        query: &str,
    ) -> Result<(), sqlx::Error> {
        session.set(RETURN, &requested_return(query)).await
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

pub(crate) async fn take_return(session: &BrowserSession) -> Result<Option<String>, sqlx::Error> {
    let target = pending_return(session).await?;
    if target.is_some() {
        session.set(RETURN, &None).await?;
    }
    Ok(target.filter(|target| oteryn_admin::web::admin_return_path(target).is_some()))
}

pub(crate) async fn return_after_login(session: &BrowserSession) -> Result<Response, StatusCode> {
    let target = take_return(session)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Redirect::to(target.as_deref().unwrap_or("/admin")).into_response())
}

pub(crate) fn title(language: Language) -> String {
    language.text("shell-staff-login")
}

#[cfg(test)]
mod tests;
