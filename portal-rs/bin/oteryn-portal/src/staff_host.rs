//! The dedicated browser host exposes only the staff console and its dependencies.
use axum::{
    Router,
    extract::{Request, State},
    http::{Method, StatusCode, uri::Authority},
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
        // The panel on the public host is not a dedicated staff host.
        return Ok(app);
    }
    Ok(layer(app, config))
}

fn shares_public_host(host: &str, public_origin: Option<&str>) -> bool {
    let Some((scheme, public)) = public_origin.and_then(|origin| origin.split_once("://")) else {
        return false;
    };
    let default_port = if scheme.eq_ignore_ascii_case("https") {
        443
    } else if scheme.eq_ignore_ascii_case("http") {
        80
    } else {
        return false;
    };
    let public = public.strip_suffix('/').unwrap_or(public);
    authority_with_port(host, default_port)
        .zip(authority_with_port(public, default_port))
        .is_some_and(|((staff, staff_port), (public, public_port))| {
            staff_port == public_port && staff.eq_ignore_ascii_case(public)
        })
}

fn authority_with_port(authority: &str, default_port: u16) -> Option<(&str, u16)> {
    if authority.contains('@') {
        return None;
    }
    let parsed: Authority = authority.parse().ok()?;
    let (host, suffix) = authority.split_at_checked(parsed.host().len())?;
    if host.is_empty() {
        return None;
    }
    if suffix.is_empty() {
        return Some((host, default_port));
    }
    let port = suffix.strip_prefix(':')?;
    if !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((host, port.parse().ok()?))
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
        let destination = if login_path(path) && request.method() == Method::GET {
            request.uri().query().map(|query| {
                serde_urlencoded::from_str::<LoginQuery>(query)
                    .ok()
                    .and_then(|input| {
                        oteryn_admin::web::admin_return_path(&input.next).map(str::to_owned)
                    })
                    .unwrap_or_else(|| "/admin".to_owned())
            })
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

pub(crate) async fn return_after_login(session: &BrowserSession) -> Result<Response, StatusCode> {
    let target = pending_return(session)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if target.is_some() {
        session
            .set(RETURN, &None)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    }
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
