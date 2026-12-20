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
    chrome::{PasskeySignInAvailable, Shell},
    csrf::CsrfConfig,
    staff_host::canonical_authority_for_scheme,
};
use serde::Deserialize;

#[derive(Clone)]
pub(crate) struct StaffHost {
    origin: String,
    destination: Option<String>,
}

/// Marks requests to a public host that also serves the staff panel.
#[derive(Clone, Copy)]
pub(crate) struct SharedStaffHost;

#[derive(Deserialize)]
struct LoginQuery {
    next: String,
}

pub(crate) fn configured(app: Router) -> Result<Router, Box<dyn std::error::Error>> {
    let config = PanelConfig::configured()?;
    let public = std::env::var("OTERYN_PUBLIC_ORIGIN").ok();
    if config.admin_panel
        && shares_public_host(&config.host, public.as_deref())
        && oteryn_identity::navigation::mfa_enabled()
    {
        return Ok(app.layer(middleware::from_fn_with_state(config, shared_boundary)));
    }
    Ok(layer(app, config, public.as_deref()))
}

/// Admin destination requested by this login on a host shared with the public site.
#[derive(Clone)]
pub(crate) struct SharedStaffReturn(Option<String>);

impl SharedStaffReturn {
    pub(crate) fn login_query(&self) -> Option<String> {
        self.destination().and_then(return_query)
    }

    pub(crate) fn destination(&self) -> Option<&str> {
        self.0.as_deref()
    }
}

pub(crate) fn return_query(target: &str) -> Option<String> {
    serde_urlencoded::to_string([("next", target)])
        .ok()
        .map(|query| format!("?{query}"))
}

/// The shared host keeps public sign-in; validated admin destinations survive it.
pub(crate) fn shared_return_path(target: &str) -> Option<&str> {
    oteryn_admin::web::admin_return_path(target)
}

async fn shared_boundary(
    State(config): State<PanelConfig>,
    mut request: Request,
    next: Next,
) -> Response {
    if !config.matches_host(request.headers()) {
        return next.run(request).await;
    }
    if login_flow_path(request.uri().path()) {
        let target = request
            .uri()
            .query()
            .and_then(|query| serde_urlencoded::from_str::<LoginQuery>(query).ok())
            .and_then(|input| shared_return_path(&input.next).map(str::to_owned));
        request.extensions_mut().insert(SharedStaffReturn(target));
    }
    if unlocalized(request.uri().path()) == "/mfa/challenge" {
        request.extensions_mut().insert(SharedStaffHost);
    }
    next.run(request).await
}

/// A panel host shared with the public site keeps the public CSRF origin.
pub(crate) fn shares_configured_public_host(host: &str) -> bool {
    shares_public_host(host, std::env::var("OTERYN_PUBLIC_ORIGIN").ok().as_deref())
}

fn shares_public_host(host: &str, public_origin: Option<&str>) -> bool {
    // Uri discards fragments when parsing, so reject those from the raw origin.
    let Some(origin) = public_origin
        .filter(|origin| !origin.contains('#'))
        .and_then(|origin| origin.parse::<Uri>().ok())
    else {
        return false;
    };
    let Some(scheme) = origin.scheme() else {
        return false;
    };
    // The panel host names an authority; read its default port in the public
    // origin's scheme so both sides normalize the same way.
    origin.path() == "/"
        && origin.query().is_none()
        && origin
            .authority()
            .and_then(|authority| canonical_authority_for_scheme(authority.as_str(), scheme))
            .zip(canonical_authority_for_scheme(host, scheme))
            .is_some_and(|(public, staff)| public == staff)
}

fn layer(app: Router, config: PanelConfig, public_origin: Option<&str>) -> Router {
    if !config.admin_panel {
        return app;
    }
    if shares_public_host(&config.host, public_origin) {
        return app.layer(middleware::from_fn(
            async |mut request: Request, next: Next| {
                request.extensions_mut().insert(SharedStaffHost);
                next.run(request).await
            },
        ));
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
    if auth_path(path)
        || (unlocalized(path) == "/account/sudo"
            && crate::credentials_http::is_sanction_confirmation(request.uri()))
    {
        let destination = if login_flow_path(path) {
            request.uri().query().and_then(|query| {
                serde_urlencoded::from_str::<LoginQuery>(query)
                    .ok()
                    .and_then(|input| {
                        oteryn_admin::web::admin_return_path(&input.next).map(str::to_owned)
                    })
                    .or_else(|| login_path(path).then(|| "/admin".to_owned()))
            })
        } else {
            None
        };
        request.extensions_mut().insert(StaffHost {
            origin: config.csrf_origin(),
            destination,
        });
    } else if !oteryn_admin::web::staff_route_path(path)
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
    login_path(path) || unlocalized(path) == "/mfa/challenge"
}

fn auth_path(path: &str) -> bool {
    let path = unlocalized(path);
    matches!(
        path,
        "/login"
            | "/logout"
            | "/mfa/login"
            | "/mfa/challenge"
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
        if matches!(*request.method(), Method::GET | Method::HEAD)
            && !shell.registry.login
            && crate::passkeys_http::sign_in_available(request.uri(), request.headers())
        {
            request.extensions_mut().insert(PasskeySignInAvailable);
        }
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
    pub(crate) fn login_query(&self) -> String {
        self.destination()
            .and_then(return_query)
            .unwrap_or_default()
    }

    pub(crate) fn destination(&self) -> Option<&str> {
        self.destination.as_deref()
    }
}

pub(crate) fn login_destination(target: Option<&str>) -> Response {
    Redirect::to(
        target
            .and_then(oteryn_admin::web::admin_return_path)
            .unwrap_or("/admin"),
    )
    .into_response()
}

pub(crate) fn title(language: Language) -> String {
    language.text("shell-staff-login")
}

#[cfg(test)]
mod tests;
