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
    staff_host::{PublicOrigin, canonical_authority},
};
use serde::Deserialize;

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
    Ok(layer(app, config, public.as_deref()))
}

fn public_http_origin(value: &str) -> Option<Uri> {
    // Uri discards fragments when parsing.
    if value.contains('#') {
        return None;
    }
    let origin = value.parse::<Uri>().ok()?;
    (matches!(origin.scheme_str(), Some("https" | "http"))
        && origin.path() == "/"
        && origin.query().is_none()
        && canonical_authority(origin.authority()?.as_str()).is_some())
    .then_some(origin)
}

fn shares_public_host(host: &str, public_origin: Option<&str>) -> bool {
    public_origin
        .and_then(public_http_origin)
        .and_then(|origin| canonical_authority(origin.authority()?.as_str()))
        .is_some_and(|authority| authority.eq_ignore_ascii_case(host))
}

fn layer(app: Router, config: PanelConfig, public_origin: Option<&str>) -> Router {
    if !config.admin_panel || shares_public_host(&config.host, public_origin) {
        return app;
    }
    let origin = public_origin
        .filter(|value| public_http_origin(value).is_some())
        .unwrap_or("http://localhost:3000");
    app.layer(middleware::from_fn_with_state(
        (
            config,
            PublicOrigin(origin.trim_end_matches('/').to_owned()),
        ),
        boundary,
    ))
}

async fn boundary(
    State((config, public_origin)): State<(PanelConfig, PublicOrigin)>,
    mut request: Request,
    next: Next,
) -> Response {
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
        let destination = if login_path(path) {
            request.uri().query().and_then(|query| {
                let input = serde_urlencoded::from_str::<LoginQuery>(query).ok()?;
                oteryn_admin::web::admin_return_path(&input.next).map(str::to_owned)
            })
        } else {
            None
        };
        request.extensions_mut().insert(StaffHost {
            origin: config.csrf_origin(),
            destination,
        });
    } else if !staff_stylesheet(request.method(), path)
        && !under(unlocalized(path), "/admin")
        && !under(unlocalized(path), "/console")
        && !path.starts_with("/static/")
        && path != "/favicon.ico"
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    request.extensions_mut().insert(public_origin);
    next.run(request).await
}

// These module-owned stylesheets are shared with the public routes.
fn staff_stylesheet(method: &Method, path: &str) -> bool {
    matches!(*method, Method::GET | Method::HEAD)
        && matches!(path, "/forum-assets/forum.css" | "/events/calendar.css")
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

/// The form action carries the tab's own validated destination, including on retry.
pub(crate) fn login_query(staff: Option<&StaffHost>) -> String {
    staff
        .and_then(StaffHost::destination)
        .and_then(|target| serde_urlencoded::to_string([("next", target)]).ok())
        .map_or_else(String::new, |query| format!("?{query}"))
}

pub(crate) fn return_after_login(target: Option<&str>) -> Response {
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
