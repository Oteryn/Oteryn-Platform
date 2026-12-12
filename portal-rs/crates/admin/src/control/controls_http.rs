//! SSR forms behind the existing admin host, MFA, RBAC and session CSRF guard.
use super::*;
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{
        MatchedPath, Path, Query, State,
        rejection::{FormRejection, PathRejection},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use std::sync::Arc;

pub(crate) const CONSOLE_STEP_UP: &str = "/console/commands/step-up";

pub fn router<
    A: Authority,
    T: TotpVerifier,
    I: crate::web::StaffSession,
    R: rbac::AccountStateReader + 'static,
>(
    service: Controls<A, T>,
    config: crate::web::PanelConfig,
    identity: I,
    accounts: R,
) -> Router {
    if !service.enabled {
        return Router::new();
    }
    let pool = service.pool.clone();
    crate::web::guarded(
        step_routes()
            .route(
                "/admin/control/approvals/{id}",
                get(approval_page::<A, T>).post(approval_submit::<A, T>),
            )
            .with_state(Arc::new(service)),
        pool,
        config,
        identity,
        accounts,
        rbac::Permission::Access,
    )
}
fn step_routes<A: Authority, T: TotpVerifier>() -> Router<Arc<Controls<A, T>>> {
    Router::new().route(
        "/admin/control/step-up",
        get(step_page::<A, T>).post(step_submit::<A, T>),
    )
}

/// Session authority supports step-up. Approval routes require a router
/// supplied with a target-specific operation authority.
pub fn configured_router(pool: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    configured_router_from(pool, &|key| std::env::var(key).ok())
}

fn configured_router_from(
    pool: PgPool,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Router, Box<dyn std::error::Error>> {
    let legacy = lookup("OTERYN_ADMIN_CONTROL").as_deref() == Some("true");
    let console = lookup("OTERYN_ADMIN_CONSOLE").as_deref() == Some("true")
        && lookup("PORTAL_ADMIN_CONTROL_ENABLED").as_deref() == Some("true");
    if !(legacy || console) || !crate::web::config_from(lookup)?.admin_panel {
        return Ok(Router::new());
    }
    let mut routes = if legacy { step_routes() } else { Router::new() };
    if console {
        routes = routes.route(CONSOLE_STEP_UP, get(step_page).post(step_submit));
    }
    let mfa = oteryn_identity::mfa::Mfa::configured_from(pool.clone(), lookup)?;
    let s = Arc::new(Controls::new(
        pool.clone(),
        SessionAuthority {
            pool: pool.clone(),
            mfa: mfa.clone(),
        },
        mfa,
        true,
    ));
    crate::web::configured_guard_from(routes.with_state(s), pool, rbac::Permission::Access, lookup)
}
#[derive(Clone, Copy)]
struct Locale(&'static str);
impl Locale {
    fn from(h: &HeaderMap) -> Self {
        Self(
            if h.get("accept-language")
                .and_then(|s| s.to_str().ok())
                .is_some_and(|s| s.starts_with("en"))
            {
                "en"
            } else {
                "pl"
            },
        )
    }
    fn text(self, key: &str) -> String {
        let source = if self.0 == "en" { EN } else { PL };
        let Ok(locale) = self.0.parse() else {
            return String::new();
        };
        let Ok(resource) = fluent_bundle::FluentResource::try_new(source.to_owned()) else {
            return String::new();
        };
        let mut bundle = fluent_bundle::FluentBundle::new(vec![locale]);
        if bundle.add_resource(resource).is_err() {
            return String::new();
        }
        bundle
            .get_message(key)
            .and_then(|m| m.value())
            .map(|p| bundle.format_pattern(p, None, &mut vec![]).into_owned())
            .unwrap_or_default()
    }
}
const EN: &str = "step = Confirm with a new TOTP code\ncode = Six-digit authenticator code\nsubmit = Confirm\napproval = Review dry run and approve\nreview = Check the operation, reason and exact preview before approving. A different administrator must approve after their own step-up.\ndigest = Preview digest\noperation = Operation\nreason = Reason\nback = Administration\ndone = Confirmation recorded. Return to the original operation and submit it again.\ninvalid = Invalid input\ndenied = This action is refused\nunavailable = This operation is unavailable\nlimited = Too many attempts. Try again in one minute.\n";
const PL: &str = "step = Potwierdź nowym kodem TOTP\ncode = Sześciocyfrowy kod z aplikacji uwierzytelniającej\nsubmit = Potwierdź\napproval = Sprawdź podgląd i zatwierdź\nreview = Sprawdź operację, powód i dokładny podgląd. Zatwierdza inny administrator po własnym potwierdzeniu TOTP.\ndigest = Skrót podglądu\noperation = Operacja\nreason = Powód\nback = Administracja\ndone = Potwierdzenie zapisane. Wróć do pierwotnej operacji i wyślij ją ponownie.\ninvalid = Nieprawidłowe dane\ndenied = Odmowa wykonania operacji\nunavailable = Ta operacja jest niedostępna\nlimited = Zbyt wiele prób. Spróbuj ponownie za minutę.\n";
#[derive(Template)]
#[template(
    source = "<!doctype html><html lang=\"{{ lang }}\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{{ title }}</title><link rel=\"stylesheet\" href=\"/static/css/tokens.css\"><link rel=\"stylesheet\" href=\"/static/css/components.css\"></head><body class=\"op-theme\"><main class=\"op-panel op-stack\"><h1>{{ title }}</h1>{% if let Some(action) = step_action %}<form class=\"op-stack\" method=\"post\" action=\"{{ action }}\"><input type=\"hidden\" name=\"_csrf\" value=\"{{ csrf }}\"><label for=\"code\">{{ code_label }}</label><input class=\"op-input\" id=\"code\" name=\"code\" type=\"text\" size=\"6\" inputmode=\"numeric\" autocomplete=\"one-time-code\" pattern=\"[0-9]{6}\" minlength=\"6\" maxlength=\"6\" required><button class=\"op-button\" type=\"submit\">{{ submit }}</button></form>{% else %}<p>{{ review }}</p><dl><dt>{{ operation_label }}</dt><dd>{{ operation }}</dd><dt>{{ reason_label }}</dt><dd>{{ reason }}</dd><dt>{{ digest_label }}</dt><dd><code>{% for part in digest_parts %}{{ part }}<wbr>{% endfor %}</code></dd></dl><details class=\"op-disclosure\" open><summary>{{ review }}</summary>{% for line in preview_lines %}<p>{{ line }}</p>{% endfor %}</details><form class=\"op-stack\" method=\"post\"><input type=\"hidden\" name=\"_csrf\" value=\"{{ csrf }}\"><button class=\"op-button\" type=\"submit\">{{ submit }}</button></form>{% endif %}<p><a href=\"/admin\">{{ back }}</a></p></main></body></html>",
    ext = "html"
)]
struct Page {
    lang: &'static str,
    title: String,
    step_action: Option<String>,
    csrf: String,
    code_label: String,
    submit: String,
    review: String,
    operation_label: String,
    operation: String,
    reason_label: String,
    reason: String,
    digest_label: String,
    digest_parts: Vec<String>,
    preview_lines: Vec<String>,
    back: String,
}
impl Page {
    fn new(locale: Locale, csrf: String, step_action: Option<String>) -> Self {
        Self {
            lang: locale.0,
            title: locale.text(if step_action.is_some() {
                "step"
            } else {
                "approval"
            }),
            step_action,
            csrf,
            code_label: locale.text("code"),
            submit: locale.text("submit"),
            review: locale.text("review"),
            operation_label: locale.text("operation"),
            operation: String::new(),
            reason_label: locale.text("reason"),
            reason: String::new(),
            digest_label: locale.text("digest"),
            digest_parts: vec![],
            preview_lines: vec![],
            back: locale.text("back"),
        }
    }
}
async fn step_page<A: Authority, T: TotpVerifier>(
    State(s): State<Arc<Controls<A, T>>>,
    Extension(session): Extension<BrowserSession>,
    path: MatchedPath,
    query: Result<Query<StepRequest>, axum::extract::rejection::QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let Ok(Query(query)) = query else {
        return refusal(Locale::from(&headers), Refusal::InvalidInput);
    };
    let selected = query.selected_locale();
    let locale = selected.unwrap_or_else(|| Locale::from(&headers));
    if query.request_id.get_version_num() != 7 {
        return refusal(locale, Refusal::InvalidInput);
    }
    if let Err(e) = s.authority.staff(&session).await {
        return request_refusal(locale, e, query.request_id);
    }
    match session.csrf_token().await {
        Ok(csrf) => {
            let mut action = format!("{}?request_id={}", path.as_str(), query.request_id);
            if let Some(selected) = selected {
                action.push_str("&lang=");
                action.push_str(selected.0);
            }
            oteryn_web::render(&Page::new(locale, csrf, Some(action)))
        }
        Err(_) => refusal(locale, Refusal::Unavailable),
    }
}
#[derive(Deserialize)]
struct Code {
    code: String,
}
#[derive(Deserialize)]
struct StepRequest {
    request_id: Uuid,
    lang: Option<String>,
}
impl StepRequest {
    fn selected_locale(&self) -> Option<Locale> {
        match self.lang.as_deref() {
            Some("en") => Some(Locale("en")),
            Some("pl") => Some(Locale("pl")),
            _ => None,
        }
    }
}
async fn step_submit<A: Authority, T: TotpVerifier>(
    State(s): State<Arc<Controls<A, T>>>,
    Extension(session): Extension<BrowserSession>,
    query: Result<Query<StepRequest>, axum::extract::rejection::QueryRejection>,
    headers: HeaderMap,
    form: Result<Form<Code>, FormRejection>,
) -> Response {
    let Ok(Query(query)) = query else {
        return refusal(Locale::from(&headers), Refusal::InvalidInput);
    };
    let locale = query
        .selected_locale()
        .unwrap_or_else(|| Locale::from(&headers));
    let Ok(Form(form)) = form else {
        return refusal(locale, Refusal::InvalidInput);
    };
    match s
        .step_up_for_request(&session, query.request_id, &form.code)
        .await
    {
        Ok(_) => message(locale, StatusCode::OK, "done"),
        Err(e) => request_refusal(locale, e, query.request_id),
    }
}
async fn approval_page<A: Authority, T: TotpVerifier>(
    State(s): State<Arc<Controls<A, T>>>,
    Extension(session): Extension<BrowserSession>,
    path: Result<Path<Uuid>, PathRejection>,
    headers: HeaderMap,
) -> Response {
    let locale = Locale::from(&headers);
    let Ok(Path(id)) = path else {
        return refusal(locale, Refusal::InvalidInput);
    };
    let result = async {
        let p = s.preview(id).await?;
        let (actor, op) = s.authorized(&session, &p.operation).await?;
        if op.name != p.operation
            || op.permission != p.permission
            || op.risk != RiskClass::R4
            || actor.admin_id == p.requester
        {
            return Err(Refusal::Denied);
        }
        let mut page = Page::new(locale, session.csrf_token().await?, None);
        page.operation = p.operation;
        page.reason = format!(
            "{}: {} {}",
            p.reason.code,
            p.reason.text,
            p.reason.ticket_ref.unwrap_or_default()
        );
        page.digest_parts = p
            .preview_digest
            .as_bytes()
            .chunks(8)
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        page.preview_lines = serde_json::to_string_pretty(&p.preview)
            .map_err(|_| Refusal::Unavailable)?
            .lines()
            .map(str::to_owned)
            .collect();
        Ok(page)
    }
    .await;
    match result {
        Ok(page) => oteryn_web::render(&page),
        Err(e) => request_refusal(locale, e, id),
    }
}
async fn approval_submit<A: Authority, T: TotpVerifier>(
    State(s): State<Arc<Controls<A, T>>>,
    Extension(session): Extension<BrowserSession>,
    path: Result<Path<Uuid>, PathRejection>,
    headers: HeaderMap,
) -> Response {
    let locale = Locale::from(&headers);
    let Ok(Path(id)) = path else {
        return refusal(locale, Refusal::InvalidInput);
    };
    match s.approve_request(&session, id).await {
        Ok(_) => message(locale, StatusCode::OK, "done"),
        Err(e) => refusal_for_request(&headers, e, id),
    }
}
/// Preserve the target request while obtaining a new proof for a submission.
pub fn refusal_for_request(headers: &HeaderMap, error: Refusal, request_id: Uuid) -> Response {
    request_refusal(Locale::from(headers), error, request_id)
}

fn request_refusal(locale: Locale, error: Refusal, request_id: Uuid) -> Response {
    if error == Refusal::StepUpRequired {
        return Redirect::to(&format!("/admin/control/step-up?request_id={request_id}"))
            .into_response();
    }
    refusal(locale, error)
}
/// Submission handlers reuse this mapping for typed policy refusals.
pub fn refusal_response(headers: &HeaderMap, error: Refusal) -> Response {
    refusal(Locale::from(headers), error)
}
fn refusal(locale: Locale, e: Refusal) -> Response {
    if e == Refusal::StepUpRequired {
        return Redirect::to("/admin/control/step-up").into_response();
    }
    let (status, key) = match e {
        Refusal::Disabled => (StatusCode::NOT_FOUND, "unavailable"),
        Refusal::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
        Refusal::RateLimited => (StatusCode::TOO_MANY_REQUESTS, "limited"),
        Refusal::InvalidInput => (StatusCode::UNPROCESSABLE_ENTITY, "invalid"),
        _ => (StatusCode::FORBIDDEN, "denied"),
    };
    message(locale, status, key)
}
fn message(locale: Locale, status: StatusCode, key: &str) -> Response {
    let title = locale.text(key);
    (status, axum::response::Html(format!("<!doctype html><html lang=\"{}\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{title}</title></head><body><main><h1>{title}</h1><a href=\"/admin\">{}</a></main></body></html>", locale.0, locale.text("back")))).into_response()
}

/// The guarded step-up page resolves current account-bound staff MFA. Operation
/// execution still requires an accepted target-specific catalog authority.
struct SessionAuthority {
    pool: PgPool,
    mfa: oteryn_identity::mfa::Mfa,
}
impl Authority for SessionAuthority {
    async fn staff(&self, session: &BrowserSession) -> Result<Uuid, Refusal> {
        let account = session.account_id().await.ok_or(Refusal::Denied)?;
        let grant = session
            .get(oteryn_web::session::SessionKey::<String>::new(
                oteryn_identity::mfa::SESSION_GRANT_KEY,
            ))
            .await?
            .ok_or(Refusal::Denied)?;
        if !self.mfa.satisfied(account, &grant).await? {
            return Err(Refusal::Denied);
        }
        let auth = rbac::Authorizer::new(
            self.pool.clone(),
            crate::web::PortalIdentity::configured(self.pool.clone()),
        );
        auth.check(
            rbac::CheckContext {
                account,
                require_staff_mfa: true,
                mfa_verified: true,
                session_proof: None,
            },
            rbac::Permission::Access,
        )
        .await
        .map_err(|_| Refusal::Denied)?;
        Ok(account)
    }
    async fn authorize(
        &self,
        _connection: &mut sqlx::PgConnection,
        _: &BrowserSession,
        _: &str,
    ) -> Result<(Identity, Operation), Refusal> {
        Err(Refusal::Unavailable)
    }
    async fn approver(
        &self,
        _connection: &mut sqlx::PgConnection,
        _: Uuid,
        _: &Operation,
    ) -> Result<(), Refusal> {
        Err(Refusal::Unavailable)
    }
}

#[path = "../console/enforcement/step_up.rs"]
pub(crate) mod enforcement_step_up;
#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    #[tokio::test]
    async fn disabled_staff_panel_does_not_require_control_mfa_key()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPool::connect_lazy("postgres://localhost/unused")?;
        for key in [None, Some("invalid")] {
            let config = |name: &str| match name {
                "OTERYN_ADMIN_CONTROL" => Some("true".into()),
                "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
                "OTERYN_MFA_KEY" => key.map(str::to_owned),
                _ => None,
            };
            let disabled = |name: &str| match name {
                "OTERYN_ADMIN_PANEL" => Some("false".into()),
                _ => config(name),
            };
            let app = Router::new()
                .route("/health", get(|| async { StatusCode::OK }))
                .merge(configured_router_from(pool.clone(), &disabled)?);
            for (path, status) in [
                ("/health", StatusCode::OK),
                ("/admin/control/step-up", StatusCode::NOT_FOUND),
            ] {
                let request = Request::get(path)
                    .header("host", "staff.test")
                    .body(Body::empty())?;
                assert_eq!(app.clone().oneshot(request).await?.status(), status);
            }
            assert!(
                configured_router_from(pool.clone(), &|name| match name {
                    "OTERYN_ADMIN_PANEL" => Some("true".into()),
                    _ => config(name),
                })
                .is_err()
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn legacy_and_console_step_up_routes_use_their_own_flags()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPool::connect_lazy("postgres://localhost/unused")?;
        for (legacy, console, transport) in [
            (false, true, true),
            (false, false, true),
            (false, true, false),
            (true, false, false),
            (true, true, true),
        ] {
            let app = configured_router_from(pool.clone(), &|key| match key {
                "OTERYN_ADMIN_CONTROL" => Some(legacy.to_string()),
                "OTERYN_ADMIN_CONSOLE" => Some(console.to_string()),
                "PORTAL_ADMIN_CONTROL_ENABLED" => Some(transport.to_string()),
                "OTERYN_ADMIN_PANEL" => Some("true".into()),
                "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
                "OTERYN_MFA_KEY" => Some("ab".repeat(32)),
                _ => None,
            })?;
            for (path, enabled) in [
                ("/admin/control/step-up", legacy),
                (CONSOLE_STEP_UP, console && transport),
            ] {
                let request = Request::get(format!("{path}?request_id={}", Uuid::now_v7()))
                    .header("host", "staff.test")
                    .body(Body::empty())?;
                let expected = if enabled {
                    StatusCode::SEE_OTHER
                } else {
                    StatusCode::NOT_FOUND
                };
                assert_eq!(
                    app.clone().oneshot(request).await?.status(),
                    expected,
                    "{path}"
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn configured_control_routes_require_authority_for_approval()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPool::connect_lazy("postgres://localhost/unused")?;
        let app = configured_router_from(pool, &|key| match key {
            "OTERYN_ADMIN_CONTROL" | "OTERYN_ADMIN_PANEL" => Some("true".into()),
            "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
            "OTERYN_MFA_KEY" => Some("ab".repeat(32)),
            _ => None,
        })?;
        let step_up = Request::get(format!(
            "/admin/control/step-up?request_id={}",
            Uuid::now_v7()
        ))
        .header("host", "staff.test")
        .body(Body::empty())?;
        assert_eq!(
            app.clone().oneshot(step_up).await?.status(),
            StatusCode::SEE_OTHER
        );
        for method in ["GET", "POST"] {
            let approval = Request::builder()
                .method(method)
                .uri(format!("/admin/control/approvals/{}", Uuid::now_v7()))
                .header("host", "staff.test")
                .body(Body::empty())?;
            assert_eq!(
                app.clone().oneshot(approval).await?.status(),
                StatusCode::NOT_FOUND
            );
        }
        Ok(())
    }
}
