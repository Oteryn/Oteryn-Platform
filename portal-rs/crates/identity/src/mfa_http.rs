//! Composition adapter, compiled by the binary to keep identity independent of web.
use crate::coin_purchases::CheckoutAvailability;
use crate::login_http::{
    AdmittedTurnstileForm, LoginAttempt, LoginSurface, PasswordProof, RecoveryLinks, SignIn,
    TurnstileForm, record_password_submission, submission_source,
};
use crate::staff_host::{self, SharedStaffHost, SharedStaffReturn, StaffHost};
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{ConnectInfo, OriginalUri, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use fluent_bundle::{FluentBundle, FluentResource};
use oteryn_admin::rbac::{SessionProof, durable_session_in};
use oteryn_identity::{
    abuse::turnstile::{Verifier, Widget},
    login::Credentials,
    mfa::{Authenticated, ManagementAction, ManagementResult, Mfa},
    mutation_actor::MutationActor,
    navigation::SudoReturn,
    recovery_key::{FEATURE as RECOVERY_FEATURE, FeatureFlags},
};
use oteryn_web::{
    Language,
    chrome::{ReportReturn, TurnstileCsp},
    ratelimit::{Denial, Keys, NamedPolicy, RateLimiter},
    session::{self, BrowserSession, SessionKey, SessionLayer},
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, types::time::OffsetDateTime};
use std::net::SocketAddr;
pub(crate) const PENDING: SessionKey<String> = SessionKey::new("mfa_pending");
const STAFF_CHALLENGE_RETURN_KEY: &str = "identity.staff_challenge_return";
const STAFF_CHALLENGE_RETURN: SessionKey<String> = SessionKey::new(STAFF_CHALLENGE_RETURN_KEY);
const SHARED_CHALLENGE_RETURN_KEY: &str = "identity.shared_staff_challenge_return";
const SHARED_CHALLENGE_RETURN: SessionKey<String> = SessionKey::new(SHARED_CHALLENGE_RETURN_KEY);
const CHALLENGE_RETURN_KEY: &str = "mfa_return";
const STAFF_RETURN: SessionKey<String> = SessionKey::new("identity.staff_return");
const STEP_UP_PENDING: SessionKey<String> = SessionKey::new("mfa_step_up_pending");
const STEP_UP_COMPLETED: SessionKey<bool> = SessionKey::new("mfa_step_up_completed");
const REFERRAL: SessionKey<String> = SessionKey::new("referral.code");
const FAILED: SessionKey<bool> = SessionKey::new("mfa_failed");
const CHALLENGE_FAILED: SessionKey<bool> = SessionKey::new("mfa_challenge_failed");
const CHALLENGE_PATH: &str = "/mfa/challenge";
const OAUTH_PATH: &str = "/mfa/oauth";
const DISABLE_PATH: &str = "/mfa/disable";
const DISABLE_FAILED: SessionKey<bool> = SessionKey::new("mfa_disable_failed");
pub(crate) const GRANT: SessionKey<String> =
    SessionKey::new(oteryn_identity::mfa::SESSION_GRANT_KEY);
const TRUSTED: &str = "__Host-oteryn_mfa_device";
#[derive(Clone)]
struct Context {
    mfa: Mfa,
    limiter: RateLimiter,
    native_enabled: bool,
}
/// Public adapter for future staff guards. Ambiguous state always denies.
pub async fn session_satisfied(mfa: &Mfa, session: &BrowserSession) -> bool {
    let Some(id) = session.account_id().await else {
        return false;
    };
    let Ok(Some(grant)) = session.get(GRANT).await else {
        return false;
    };
    mfa.satisfied(id, &grant).await.unwrap_or(false)
}
/// A live cookie can skip staff sign-in only while its staff proof is current.
async fn staff_session_current(
    pool: &PgPool,
    session: &BrowserSession,
    account: uuid::Uuid,
) -> Result<bool, StatusCode> {
    let Some(session_hash) = session
        .identity_hash()
        .await
        .and_then(|hash| hash.try_into().ok())
    else {
        return Ok(false);
    };
    let grant = match session.get(GRANT).await {
        Ok(Some(grant)) => grant,
        Ok(None) | Err(sqlx::Error::Decode(_)) => return Ok(false),
        Err(error) => return Err(unavailable(error)),
    };
    let proof = SessionProof {
        session_hash,
        grant_hash: Sha256::digest(grant.as_bytes()).into(),
    };
    let mut tx = oteryn_db::transaction::begin_mutation(pool)
        .await
        .map_err(unavailable)?;
    // Follow the staff mutation lock order: account, then session and MFA rows.
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE")
        .bind(account)
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;
    let current = durable_session_in(&mut tx, account, proof)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    tx.rollback().await.map_err(unavailable)?;
    Ok(current)
}

pub async fn configured(
    app: Router,
    pool: PgPool,
    fallback_routes: Option<&mut String>,
) -> Result<Router, sqlx::Error> {
    let login = oteryn_identity::login::enabled();
    let enabled = std::env::var("OTERYN_ACCOUNT_MFA").as_deref() == Ok("true");
    if !mfa_required(&pool, login, enabled).await? {
        return Ok(app);
    }
    let mfa = Mfa::configured(pool.clone())?;
    let mut sessions = SessionLayer::new(pool.clone());
    sessions.csrf.trusted_origins = oteryn_notify::smtp::configured_public_origin()
        .into_iter()
        .collect();
    let native_enabled = oteryn_gameauth::devices::owner_panel_enabled()
        && std::env::var("OTERYN_ACCOUNT_CREDENTIALS").as_deref() == Ok("true");
    Ok(compose_with_snapshot(
        app,
        pool,
        mfa,
        sessions,
        native_enabled,
        fallback_routes,
    ))
}
async fn mfa_required(pool: &PgPool, login: bool, enabled: bool) -> Result<bool, sqlx::Error> {
    if login && !enabled {
        let enrolled: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM accounts WHERE login_mfa_required AND status <> 'closed')",
        )
        .fetch_one(pool)
        .await?;
        if enrolled {
            return Err(sqlx::Error::Protocol(
                "OTERYN_ACCOUNT_MFA must remain enabled while accounts require MFA".into(),
            ));
        }
    }
    Ok(login && enabled)
}

#[cfg(test)]
pub(crate) fn compose(
    app: Router,
    pool: PgPool,
    mfa: Mfa,
    sessions: SessionLayer,
    native_enabled: bool,
) -> Router {
    compose_with_snapshot(app, pool, mfa, sessions, native_enabled, None)
}
fn compose_with_snapshot(
    app: Router,
    pool: PgPool,
    mfa: Mfa,
    sessions: SessionLayer,
    native_enabled: bool,
    fallback_routes: Option<&mut String>,
) -> Router {
    let context = Context {
        mfa,
        limiter: RateLimiter::new(pool),
        native_enabled,
    };
    let mut routes = Router::new();
    let oauth_enabled = oteryn_gameauth::oauth::Config::from_env().enabled;
    for prefix in ["", "/pl", "/en"] {
        routes = routes
            .route(
                &format!("{prefix}/mfa/login"),
                oteryn_web::html::get(show_login).post(login),
            )
            .route(
                &format!("{prefix}/mfa/challenge"),
                oteryn_web::html::get(show_challenge).post(challenge),
            )
            .route(
                &format!("{prefix}{DISABLE_PATH}"),
                get(show_disable).post(disable),
            )
            .route(&format!("{prefix}/mfa"), get(settings))
            .route(&format!("{prefix}/mfa/enroll"), post(enroll))
            .route(&format!("{prefix}/mfa/confirm"), post(confirm))
            .route(
                &format!("{prefix}/mfa/devices"),
                post(change_device).layer(Extension(DeviceAction::Remove)),
            )
            .route(
                &format!("{prefix}/mfa/devices/rename"),
                post(change_device).layer(Extension(DeviceAction::Rename)),
            )
            .route(&format!("{prefix}/mfa/manage"), post(manage))
            .route(
                &format!("{prefix}/mfa/replace/confirm"),
                post(confirm_replacement),
            );
        if context.native_enabled {
            routes = routes.route(&format!("{prefix}/mfa/native-devices"), post(revoke_native));
        }
        if oauth_enabled {
            routes = routes.route(
                &format!("{prefix}{OAUTH_PATH}"),
                oteryn_web::html::get(show_oauth_step_up).post(oauth_step_up),
            );
        }
    }
    let panel = oteryn_admin::web::PanelConfig::configured().unwrap_or_default();
    let panel = (!staff_host::shares_configured_public_host(&panel.host)).then_some(panel);
    let routes = routes
        .route_layer(axum::middleware::from_fn_with_state(
            context.mfa.pool(),
            crate::login_http::turnstile_submission,
        ))
        .route_layer(axum::middleware::from_fn_with_state(
            context.mfa.clone(),
            audit_account_refusal,
        ))
        .route_layer(axum::middleware::from_fn_with_state(
            (sessions, panel),
            mfa_session,
        ))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(16 * 1024))
        .with_state(context);
    let app = app.merge(oteryn_web::ratelimit::finish_routes(routes));
    #[cfg(test)]
    {
        let recorded = crate::record_route_registrations("mfa-fallback", &app);
        assert!(recorded.is_ok(), "MFA route registrations: {recorded:?}");
    }
    let app = if let Some(snapshot) = fallback_routes {
        *snapshot = format!("{app:?}");
        crate::observe_route_matches(app)
    } else {
        app
    };
    // The outer fallback dispatches after rewriting, avoiding duplicate /login route ownership.
    Router::new()
        .fallback_service(oteryn_web::observability::carry_matched_path(app))
        .layer(axum::middleware::from_fn(rewrite_login))
}
async fn mfa_session(
    State((layer, panel)): State<(SessionLayer, Option<oteryn_admin::web::PanelConfig>)>,
    mut request: Request,
    next: Next,
) -> Response {
    if let Some(panel) = panel
        && panel.matches_host(request.headers())
    {
        // Keep the shared CSRF policy's other settings.
        let csrf = request.extensions_mut().get_or_insert(layer.csrf.clone());
        csrf.trusted_origins = vec![panel.csrf_origin()];
    }
    session::middleware(State(layer), request, next).await
}
async fn audit_account_refusal(
    State(mfa): State<Mfa>,
    Extension(session): Extension<BrowserSession>,
    request: Request,
    next: Next,
) -> Response {
    let account = session.account_id().await;
    let response = next.run(request).await;
    let status = response.status();
    if let Some(account) = account
        && response.extensions().get::<TurnstileCsp>().is_none()
        && status != StatusCode::TOO_MANY_REQUESTS
        && (status.is_client_error() || status.is_server_error())
    {
        let _ = mfa.record_http_refusal(account).await;
    }
    response
}

async fn rewrite_login(mut request: Request, next: Next) -> Response {
    let security_request =
        request.uri().path().contains("/mfa") || request.uri().path().ends_with("/login");
    let path = request.uri().path();
    if request.extensions().get::<Verifier>().is_some()
        && matches!(path, "/mfa/login" | "/pl/mfa/login" | "/en/mfa/login")
    {
        // The MFA password entry is an alias of the protected browser login.
        let mut login = path.replace("/mfa/login", "/login");
        if let Some(query) = request.uri().query() {
            login.push('?');
            login.push_str(query);
        }
        return Redirect::temporary(&login).into_response();
    }
    let recovery_off = matches!(path, DISABLE_PATH | "/pl/mfa/disable" | "/en/mfa/disable")
        && !recovery_enabled(request.extensions().get::<FeatureFlags>());
    if ["/login", "/pl/login", "/en/login"].contains(&path) {
        let mut replacement = path.replace("/login", "/mfa/login");
        if let Some(query) = request.uri().query() {
            replacement.push('?');
            replacement.push_str(query);
        }
        if let Ok(uri) = replacement.parse() {
            *request.uri_mut() = uri;
        }
    }
    let staff = request.extensions().get::<StaffHost>();
    let staff_page = staff.is_some();
    let default_staff_destination = staff.and_then(StaffHost::destination) == Some("/admin");
    let staff_query = staff_login_query(staff, request.extensions().get::<SharedStaffReturn>());
    let language = Language::for_request(&request);
    let post = request.method() == Method::POST;
    let mut response = if recovery_off {
        StatusCode::NOT_FOUND.into_response()
    } else {
        next.run(request).await
    };
    if !staff_query.is_empty() {
        if post
            && matches!(
                response.status(),
                StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED
            )
        {
            response = oteryn_web::render_form_refusal(
                response.status(),
                &Page {
                    login_query: staff_query,
                    ..Page::new(language, "restart", staff_page)
                },
            );
        } else if response.status() == StatusCode::FOUND
            && let Some(location) = response.headers_mut().get_mut(header::LOCATION)
            && let Ok(path) = location.to_str()
            && matches!(
                path,
                "/en/login" | "/pl/login" | "/en/mfa/challenge" | "/pl/mfa/challenge"
            )
            && !(default_staff_destination && path.ends_with(CHALLENGE_PATH))
            && let Ok(target) = HeaderValue::from_str(&format!("{path}{staff_query}"))
        {
            *location = target;
        }
    }
    if security_request {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store, private"),
        );
        const CSP: &str =
            "default-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";
        let policy = response
            .extensions()
            .get::<TurnstileCsp>()
            .and_then(|turnstile| HeaderValue::from_str(&turnstile.extend(CSP)).ok())
            .unwrap_or_else(|| HeaderValue::from_static(CSP));
        response
            .headers_mut()
            .insert(header::CONTENT_SECURITY_POLICY, policy);
    }
    response
}
fn redirect(language: Language, path: &str) -> Response {
    let mut response = Redirect::to(&format!("/{}{path}", language.code())).into_response();
    *response.status_mut() = StatusCode::FOUND;
    response
}

fn unavailable(_: sqlx::Error) -> StatusCode {
    StatusCode::SERVICE_UNAVAILABLE
}
#[derive(Template)]
#[template(
    path = "identity/mfa.html",
    config = "../../templates/account/mfa/askama.toml"
)]
struct Page {
    lang: &'static str,
    language: Language,
    staff: bool,
    registration_available: bool,
    csrf: String,
    mode: &'static str,
    failed: bool,
    recovery_notice: String,
    native_query: String,
    report_query: String,
    login_query: String,
    oauth_query: String,
    step_up: bool,
    passkeys_enabled: bool,
    recovery_links: RecoveryLinks,
    secret: String,
    codes: Vec<String>,
    devices: Vec<oteryn_identity::mfa::RememberedBrowser>,
    remaining_codes: i64,
    native_enabled: bool,
    native_devices: Vec<oteryn_gameauth::devices::RememberedFamily>,
    turnstile: Widget,
}
impl Page {
    fn new(language: Language, mode: &'static str, staff: bool) -> Self {
        Self {
            lang: language.code(),
            language,
            staff,
            registration_available: false,
            csrf: String::new(),
            mode,
            failed: false,
            recovery_notice: String::new(),
            native_query: String::new(),
            report_query: String::new(),
            login_query: String::new(),
            oauth_query: String::new(),
            step_up: false,
            passkeys_enabled: false,
            recovery_links: RecoveryLinks::default(),
            secret: String::new(),
            codes: vec![],
            devices: vec![],
            remaining_codes: 0,
            native_enabled: false,
            native_devices: vec![],
            turnstile: Widget::default(),
        }
    }

    fn title(&self) -> String {
        match self.mode {
            "login" | "challenge" if self.staff => staff_host::title(self.language),
            "restart" => self.text("mfa-restart-title"),
            "login" => self.text("shell-login"),
            "disable" => self.text("mfa-disable-title"),
            _ => self.text("mfa-title"),
        }
    }

    fn overview_enabled(&self) -> bool {
        oteryn_identity::navigation::overview_enabled()
    }

    fn recent_auth_path(&self) -> String {
        SudoReturn::Mfa.sudo_path(self.lang)
    }

    fn text(&self, key: &str) -> String {
        let source = if self.language == Language::En {
            include_str!("../../../templates/account/mfa/en.ftl")
        } else {
            include_str!("../../../templates/account/mfa/pl.ftl")
        };
        let Ok(resource) = FluentResource::try_new(source.to_owned()) else {
            return String::new();
        };
        let Ok(locale) = self.lang.parse::<unic_langid::LanguageIdentifier>() else {
            return String::new();
        };
        let mut bundle = FluentBundle::new(vec![locale]);
        if bundle.add_resource(resource).is_err() {
            return String::new();
        }
        let Some(pattern) = bundle.get_message(key).and_then(|m| m.value()) else {
            return self.language.text(key);
        };
        bundle
            .format_pattern(pattern, None, &mut Vec::new())
            .into_owned()
    }
}
async fn render_page(mut page: Page, session: &BrowserSession) -> Result<Response, StatusCode> {
    let failed_key = match page.mode {
        "challenge" => CHALLENGE_FAILED,
        "disable" => DISABLE_FAILED,
        _ => FAILED,
    };
    if page.turnstile.error.is_empty() {
        page.failed = page.failed
            || session
                .get(failed_key)
                .await
                .map_err(unavailable)?
                .unwrap_or(false);
        if page.failed {
            session.set(failed_key, &false).await.map_err(unavailable)?;
        }
    }
    if page.mode != "codes" {
        page.csrf = session.csrf_token().await.map_err(unavailable)?;
    }
    if page.mode == "login" && page.turnstile.error.is_empty() {
        page.recovery_notice =
            crate::login_http::take_recovery_notice(session, page.language).await?;
    }
    let mut response = oteryn_web::render(&page);
    TurnstileCsp::mark(&mut response, &page.turnstile);
    if !page.turnstile.error.is_empty() && response.status() == StatusCode::OK {
        *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
    }
    Ok(response)
}
fn staff_login_query(staff: Option<&StaffHost>, shared: Option<&SharedStaffReturn>) -> String {
    staff.map_or_else(
        || {
            shared
                .and_then(SharedStaffReturn::login_query)
                .unwrap_or_default()
        },
        StaffHost::login_query,
    )
}

type LoginContinuation = (
    Option<Extension<SharedStaffReturn>>,
    Option<Extension<ReportReturn>>,
);

/// The native selection or the staff destination this sign-in form submits with.
fn login_query(
    attempt: LoginAttempt,
    staff: Option<&StaffHost>,
    shared: Option<&SharedStaffReturn>,
) -> String {
    let query = crate::login_http::form_query(attempt, staff);
    if query.is_empty()
        && let Some(shared) = shared.and_then(SharedStaffReturn::login_query)
    {
        return shared;
    }
    query
}
async fn show_login(
    (State(context), Extension(language), checkout): (
        State<Context>,
        Extension<Language>,
        CheckoutAvailability,
    ),
    Extension(session): Extension<BrowserSession>,
    (OriginalUri(uri), headers): (OriginalUri, HeaderMap),
    (links, flags): (
        Option<Extension<RecoveryLinks>>,
        Option<Extension<FeatureFlags>>,
    ),
    (Extension(nonce), verifier, rejection): TurnstileForm,
    (staff, signup): LoginSurface,
    (shared, report): LoginContinuation,
) -> Result<Response, StatusCode> {
    let attempt = LoginAttempt::parse(&uri, staff.is_some())?;
    let native = attempt.resolve(&session).await?;
    let step_up = oauth_step_up_target(native.as_ref())?;
    let current = session.account_id().await;
    if let Some(account) = step_up
        && let Some(current) = current
    {
        if account != current {
            return Err(StatusCode::BAD_REQUEST);
        }
        if session_satisfied(&context.mfa, &session).await {
            return Ok(crate::login_http::login_destination(
                language,
                native.map(|attempt| attempt.target),
            ));
        }
    }
    let shared_target = shared.as_deref().and_then(SharedStaffReturn::destination);
    let report = report
        .as_deref()
        .filter(|_| staff.is_none() && shared_target.is_none());
    let report_query = crate::login_http::report_query(report);
    if staff.is_none() && step_up.is_none() && current.is_some() {
        return crate::login_http::signed_in_return(
            language,
            &session,
            native
                .map(|attempt| attempt.target)
                .or_else(|| shared_target.map(str::to_owned))
                .or_else(|| report.map(|report| report.path().to_owned())),
            checkout,
        )
        .await;
    }
    let rejected = rejection.is_some();
    if !rejected
        && let Some(staff) = &staff
        && let Some(account) = current
        && staff_session_current(&context.mfa.pool(), &session, account).await?
    {
        return Ok(staff_host::login_destination(staff.destination()));
    }
    if !rejected && staff.is_none() && step_up.is_none() {
        crate::login_http::remember_character_create(language, &session, &uri).await?;
    }
    render_page(
        Page {
            native_query: crate::login_http::form_query(attempt, staff.as_deref()),
            login_query: login_query(attempt, staff.as_deref(), shared.as_deref()),
            report_query,
            registration_available: signup.is_some_and(|Extension(signup)| signup.0),
            step_up: step_up.is_some(),
            passkeys_enabled: staff.is_none()
                && step_up.is_none()
                && shared_target.is_none()
                && crate::passkeys_http::sign_in_available(&uri, &headers),
            recovery_links: RecoveryLinks::for_login(links, flags.as_deref(), staff.is_some()),
            turnstile: Widget::new(
                verifier.as_deref(),
                Some(&nonce.0),
                rejected,
                language.code(),
            ),
            ..Page::new(language, "login", staff.is_some())
        },
        &session,
    )
    .await
}

/// The challenge keeps the native selection of the tab that started it, so a
/// second tab's sign-in cannot redirect this tab to the other authorization.
fn challenge_path(attempt: LoginAttempt, report_query: &str) -> String {
    format!("{CHALLENGE_PATH}{}{report_query}", attempt.query())
}
/// The selected native authorization this challenge completes for `account`.
/// A selection this browser can no longer prove falls back to the stored return.
async fn challenge_target(
    attempt: LoginAttempt,
    session: &BrowserSession,
    account: Option<uuid::Uuid>,
) -> Result<Option<String>, StatusCode> {
    let native = match attempt.resolve(session).await {
        Err(StatusCode::BAD_REQUEST) => None,
        resolved => resolved?,
    };
    Ok(native
        .filter(|native| {
            native
                .step_up
                .is_none_or(|owner| account.is_none_or(|account| owner == account))
        })
        .map(|native| native.target))
}
fn oauth_step_up_target(
    native: Option<&session::NativeLogin>,
) -> Result<Option<uuid::Uuid>, StatusCode> {
    match native.and_then(|attempt| attempt.step_up.map(|account| (attempt, account))) {
        Some((attempt, account)) if attempt.target.starts_with("/oauth/authorize?") => {
            Ok(Some(account))
        }
        Some(_) => Err(StatusCode::BAD_REQUEST),
        None => Ok(None),
    }
}
async fn refusal(
    language: Language,
    session: &BrowserSession,
    path: &str,
) -> Result<Response, StatusCode> {
    let failed_key = match path.split_once('?').map_or(path, |(path, _)| path) {
        CHALLENGE_PATH => CHALLENGE_FAILED,
        DISABLE_PATH => DISABLE_FAILED,
        _ => FAILED,
    };
    session.set(failed_key, &true).await.map_err(unavailable)?;
    Ok(redirect(language, path))
}
pub(crate) fn recovery_enabled(flags: Option<&FeatureFlags>) -> bool {
    std::env::var("OTERYN_ACCOUNT_RECOVERY_KEYS").as_deref() == Ok("true")
        || flags.is_some_and(|flags| flags.contains(RECOVERY_FEATURE))
}

async fn show_disable(
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    staff: Option<Extension<StaffHost>>,
) -> Result<Response, StatusCode> {
    if session.account_id().await.is_some() {
        return Ok(redirect(language, "/mfa"));
    }
    render_page(Page::new(language, "disable", staff.is_some()), &session).await
}

#[derive(Deserialize)]
struct DisableInput {
    email: String,
    recovery_key: String,
}

async fn disable(
    State(context): State<Context>,
    supplied: Option<Extension<RateLimiter>>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    form: Result<Form<DisableInput>, axum::extract::rejection::FormRejection>,
) -> Result<Response, StatusCode> {
    if session.account_id().await.is_some() {
        return Ok(redirect(language, "/mfa"));
    }
    let limiter = supplied
        .map(|v| v.0)
        .unwrap_or_else(|| context.limiter.clone());
    // Share the account-recovery source budget, including malformed forms.
    if let Err(response) = charge(
        &limiter,
        peer,
        &headers,
        language,
        (None, None, Some("aggregate-recovery-source".into())),
        &[NamedPolicy::IdentityRecoveryKeyUse],
    )
    .await
    {
        return Ok(*response);
    }
    let Ok(Form(input)) = form else {
        return refusal(language, &session, DISABLE_PATH).await;
    };
    if context
        .mfa
        .disable_with_recovery_key(&input.email, &input.recovery_key)
        .await
        .map_err(unavailable)?
    {
        Ok(redirect(language, "/login"))
    } else {
        refusal(language, &session, DISABLE_PATH).await
    }
}

async fn pending(
    context: &Context,
    session: &BrowserSession,
    staff: bool,
) -> Result<Option<(String, uuid::Uuid, bool)>, StatusCode> {
    let token = session
        .get(PENDING)
        .await
        .map_err(unavailable)?
        .unwrap_or_default();
    if !staff
        && session
            .get(STAFF_CHALLENGE_RETURN)
            .await
            .map_err(unavailable)?
            .is_some()
    {
        return Ok(None);
    }
    let step_up = session.get(STEP_UP_PENDING).await.map_err(unavailable)?;
    if step_up
        .as_ref()
        .is_some_and(|challenge| challenge != &token)
    {
        return Err(StatusCode::CONFLICT);
    }
    Ok(context
        .mfa
        .pending_account(&token)
        .await
        .map_err(unavailable)?
        .map(|account| (token, account, step_up.is_some())))
}
async fn retry_challenge_login(
    language: Language,
    session: &BrowserSession,
    shared_host: bool,
    report: Option<&ReportReturn>,
) -> Result<Response, StatusCode> {
    let query = if shared_host
        && session
            .get(PENDING)
            .await
            .map_err(unavailable)?
            .is_some_and(|token| !token.is_empty())
    {
        session
            .get(SHARED_CHALLENGE_RETURN)
            .await
            .map_err(unavailable)?
            .as_deref()
            .and_then(staff_host::shared_return_path)
            .and_then(staff_host::return_query)
    } else {
        None
    };
    Ok(redirect(
        language,
        &format!(
            "/login{}",
            query.unwrap_or_else(|| crate::login_http::report_query(report))
        ),
    ))
}

type ChallengeSurface = (
    Option<Extension<StaffHost>>,
    Option<Extension<SharedStaffHost>>,
);

async fn show_challenge(
    (State(context), checkout): (State<Context>, CheckoutAvailability),
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    (staff, shared_host): ChallengeSurface,
    (shared, report): LoginContinuation,
    OriginalUri(uri): OriginalUri,
) -> Result<Response, StatusCode> {
    let attempt = LoginAttempt::parse(&uri, staff.is_some())?;
    let report = report
        .as_deref()
        .filter(|_| staff.is_none() && shared.is_none());
    let Some((_, _, step_up)) = pending(&context, &session, staff.is_some()).await? else {
        if let Some(account) = session.account_id().await {
            return signed_in_challenge(language, &session, attempt, (account, checkout), report)
                .await;
        }
        return retry_challenge_login(language, &session, shared_host.is_some(), report).await;
    };
    if step_up && staff.is_some() {
        return Err(StatusCode::NOT_FOUND);
    }
    let native_query = attempt.query();
    let mut login_query = String::new();
    if native_query.is_empty() && (staff.is_some() || shared.is_some()) {
        login_query = staff_login_query(staff.as_deref(), shared.as_deref());
        if login_query.is_empty() {
            let mut target = session
                .get(if staff.is_some() {
                    STAFF_CHALLENGE_RETURN
                } else {
                    SHARED_CHALLENGE_RETURN
                })
                .await
                .map_err(unavailable)?;
            if target.is_none() {
                target = session.get(STAFF_RETURN).await.map_err(unavailable)?;
            }
            login_query = target
                .as_deref()
                .and_then(staff_host::shared_return_path)
                .filter(|target| staff.is_none() || *target != "/admin")
                .and_then(staff_host::return_query)
                .unwrap_or_default();
        }
    }
    render_page(
        Page {
            step_up,
            native_query,
            login_query,
            report_query: crate::login_http::report_query(report),
            ..Page::new(language, "challenge", staff.is_some())
        },
        &session,
    )
    .await
}
/// A tab whose challenge another tab already completed continues to its own
/// selected authorization; other signed-in challenge requests go home.
async fn signed_in_challenge(
    language: Language,
    session: &BrowserSession,
    attempt: LoginAttempt,
    (account, checkout): (uuid::Uuid, CheckoutAvailability),
    report: Option<&ReportReturn>,
) -> Result<Response, StatusCode> {
    match challenge_target(attempt, session, Some(account))
        .await?
        .or_else(|| report.map(|report| report.path().to_owned()))
    {
        Some(target) => {
            crate::login_http::signed_in_return(language, session, Some(target), checkout).await
        }
        None => Ok(redirect(language, "/")),
    }
}
fn legacy_oauth_target(
    uri: &Uri,
    staff: Option<Extension<StaffHost>>,
) -> Result<String, StatusCode> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct OAuthReturn {
        oauth_return: String,
    }

    if staff.is_some() {
        return Err(StatusCode::NOT_FOUND);
    }
    let input: OAuthReturn = serde_urlencoded::from_str(uri.query().unwrap_or_default())
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let target = input.oauth_return;
    if !target.starts_with("/oauth/authorize?")
        || !oteryn_identity::login::authorize_return(&target)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(target)
}

async fn show_oauth_step_up(
    State(context): State<Context>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    uri: Uri,
    staff: Option<Extension<StaffHost>>,
) -> Result<Response, StatusCode> {
    let target = legacy_oauth_target(&uri, staff)?;
    if session.account_id().await.is_none() {
        let query = serde_urlencoded::to_string([("oauth_return", &target)])
            .map_err(|_| StatusCode::BAD_REQUEST)?;
        let key = SessionKey::<Option<String>>::new(oteryn_identity::login::RETURN_KEY);
        session.set(key, &Some(target)).await.map_err(unavailable)?;
        return Ok(crate::login_http::login_destination(
            language,
            Some(format!("/{}/login?{query}", language.code())),
        ));
    }
    if session_satisfied(&context.mfa, &session).await {
        return Ok(crate::login_http::login_destination(language, Some(target)));
    }
    oauth_step_up_page(language, &session, &target, false).await
}

async fn oauth_step_up_page(
    language: Language,
    session: &BrowserSession,
    target: &str,
    failed: bool,
) -> Result<Response, StatusCode> {
    let query = serde_urlencoded::to_string([("oauth_return", target)])
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let mut response = render_page(
        Page {
            oauth_query: format!("?{query}"),
            failed,
            ..Page::new(language, "oauth", false)
        },
        session,
    )
    .await?;
    if failed && response.status() == StatusCode::OK {
        *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
    }
    Ok(response)
}

async fn oauth_step_up(
    State(context): State<Context>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    (peer, supplied): (
        Option<Extension<ConnectInfo<SocketAddr>>>,
        Option<Extension<RateLimiter>>,
    ),
    (headers, uri, staff): (HeaderMap, Uri, Option<Extension<StaffHost>>),
    form: Result<Form<Input>, axum::extract::rejection::FormRejection>,
) -> Result<Response, StatusCode> {
    let target = legacy_oauth_target(&uri, staff)?;
    let account = session.account_id().await.ok_or(StatusCode::UNAUTHORIZED)?;
    let limiter = supplied.as_deref().unwrap_or(&context.limiter);
    if let Err(response) = charge(
        limiter,
        peer,
        &headers,
        language,
        (None, Some(account.to_string()), None),
        &[
            NamedPolicy::IdentityMfaChallengeSource,
            NamedPolicy::IdentityMfaChallenge,
            NamedPolicy::IdentityMfaChallengeIdentity,
        ],
    )
    .await
    {
        return Ok(*response);
    }
    let input = form.map(|form| form.0).unwrap_or_default();
    // The attempt is counted. A closed connection would lose it before the code
    // is checked, so check it on a connection that answers now.
    let mut tx = oteryn_db::begin_tested(&context.mfa.pool())
        .await
        .map_err(unavailable)?;
    oteryn_db::admin_delivery::lock_authority_writer(&mut tx)
        .await
        .map_err(unavailable)?;
    let grant = context
        .mfa
        .refresh_browser_grant_in(&mut tx, account, &input.code)
        .await
        .map_err(unavailable)?;
    if !session.live_in(&mut tx).await.map_err(unavailable)? {
        tx.rollback().await.map_err(unavailable)?;
        return Err(StatusCode::UNAUTHORIZED);
    }
    let Some(grant) = grant else {
        tx.commit().await.map_err(unavailable)?;
        return oauth_step_up_page(language, &session, &target, true).await;
    };
    let rotation = session::rotate_in_transaction(&session, &mut tx, None)
        .await
        .map_err(unavailable)?;
    let hash = rotation.identity_hash();
    sqlx::query("UPDATE web_sessions SET data=jsonb_set(data,ARRAY[$2],to_jsonb($3::text)), updated_at=clock_timestamp() WHERE id_hash=$1")
        .bind(&hash)
        .bind(oteryn_identity::mfa::SESSION_GRANT_KEY)
        .bind(grant)
        .execute(&mut *tx)
        .await.map_err(unavailable)?;
    if !oteryn_db::live_browser_session(&mut tx, account, &hash)
        .await
        .map_err(unavailable)?
    {
        tx.rollback().await.map_err(unavailable)?;
        return Err(StatusCode::UNAUTHORIZED);
    }
    tx.commit().await.map_err(unavailable)?;
    session::apply_rotation(&session, rotation).await;
    Ok(crate::login_http::login_destination(language, Some(target)))
}

async fn charge(
    limiter: &RateLimiter,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: &HeaderMap,
    language: Language,
    scopes: (Option<String>, Option<String>, Option<String>),
    policies: &[NamedPolicy],
) -> Result<(), Box<Response>> {
    let Some(Extension(ConnectInfo(peer))) = peer else {
        return Err(Box::new(Denial::Unavailable.response(language, false)));
    };
    let source = limiter
        .trusted_proxies
        .client_ip(peer, headers)
        .map_err(|e| Box::new(e.response(language, false)))?;
    let (account, pending, email) = scopes;
    let mut keys = Keys::source(source);
    keys.account = account;
    keys.pending_account = pending;
    keys.email = email;
    for policy in policies {
        limiter
            .check(*policy, &[keys.clone()])
            .await
            .map_err(|e| Box::new(e.response(language, false)))?;
    }
    Ok(())
}
pub(crate) fn device_cookie(headers: &HeaderMap) -> Option<String> {
    let mut values = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|v| v.trim().split_once('='))
        .filter(|(k, _)| *k == TRUSTED)
        .map(|(_, v)| v.to_owned());
    let first = values.next()?;
    if values.next().is_some() {
        None
    } else {
        Some(first)
    }
}
async fn establish(
    context: &Context,
    language: Language,
    session: &BrowserSession,
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    challenge: &str,
    auth: Authenticated,
    (staff, shared_host, selected, checkout): (bool, bool, Option<String>, CheckoutAvailability),
) -> Result<Response, StatusCode> {
    let (rotation, data) =
        session::finish_mfa_in(session, &mut tx, auth.account, challenge, &auth.grant)
            .await
            .map_err(unavailable)?;
    let mut response = if staff {
        staff_host::login_destination(
            data[STAFF_CHALLENGE_RETURN_KEY]
                .as_str()
                .or_else(|| data[STAFF_RETURN.name()].as_str()),
        )
    } else {
        let chosen = selected.is_some();
        let (target, key) = match selected {
            // The tab's own selection wins over slots another tab may have replaced.
            Some(selected) => (Some(selected), None),
            None => crate::login_http::mfa_return(&data, checkout),
        };
        if let Some(key) = key {
            rotation
                .remove_data(&mut tx, key)
                .await
                .map_err(unavailable)?;
        }
        if let Some(target) = target
            .as_deref()
            .filter(|target| chosen || data["mfa_native_return"].as_str() == Some(*target))
        {
            for key in [
                oteryn_identity::login::RETURN_KEY,
                oteryn_identity::login::NATIVE_RETURN_KEY,
            ] {
                if data[key].as_str() == Some(target) {
                    rotation
                        .remove_data(&mut tx, key)
                        .await
                        .map_err(unavailable)?;
                }
            }
        }
        // Only the shared staff host stores a staff return for a public sign-in.
        let explicit_staff = data[SHARED_CHALLENGE_RETURN_KEY]
            .as_str()
            .and_then(staff_host::shared_return_path)
            .map(str::to_owned);
        let legacy_staff = data[STAFF_RETURN.name()]
            .as_str()
            .filter(|_| shared_host)
            .and_then(staff_host::shared_return_path)
            .map(str::to_owned);
        let destination = if chosen {
            target
        } else {
            explicit_staff.or(target).or(legacy_staff)
        };
        crate::login_http::login_destination(language, destination)
    };
    if let Some(device) = auth.trusted {
        let value = HeaderValue::from_str(&format!(
            "{TRUSTED}={device}; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age=2592000"
        ))
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    oteryn_identity::sessions::Sessions {
        pool: context.mfa.pool(),
    }
    .record_login_in(
        &mut tx,
        &oteryn_identity::sessions::Actor {
            account: auth.account,
            hash: rotation.identity_hash(),
        },
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    session::commit_rotation(session, tx, rotation)
        .await
        .map_err(unavailable)?;
    response
        .extensions_mut()
        .insert(crate::sessions_http::LoginRecorded);
    Ok(response)
}
type LoginRequest = (
    Option<Extension<RateLimiter>>,
    Option<Extension<ConnectInfo<SocketAddr>>>,
    HeaderMap,
    OriginalUri,
    crate::login_http::RecoverySurface,
);
async fn login(
    (State(context), checkout): (State<Context>, CheckoutAvailability),
    (Extension(language), (shared, report)): (Extension<Language>, LoginContinuation),
    Extension(session): Extension<BrowserSession>,
    (supplied, peer, headers, uri, (links, flags)): LoginRequest,
    (turnstile, admitted): AdmittedTurnstileForm,
    (staff, signup): LoginSurface,
    form: Result<Form<Credentials>, axum::extract::rejection::FormRejection>,
) -> Result<Response, StatusCode> {
    if turnstile.2.is_some() {
        return show_login(
            (State(context), Extension(language), checkout),
            Extension(session),
            (uri, headers),
            (links, flags),
            turnstile,
            (staff, signup),
            (shared, report),
        )
        .await;
    }
    let attempt = LoginAttempt::parse(&uri.0, staff.is_some())?;
    let limiter = supplied
        .map(|v| v.0)
        .unwrap_or_else(|| context.limiter.clone());
    let source = match submission_source(&limiter, peer, &headers) {
        Ok(ip) => ip,
        Err(error) => return Ok(error.response(language, false)),
    };
    let pool = context.mfa.pool();
    let mut keys = Keys::source(source);
    if admitted.is_none()
        && let Err(error) = limiter
            .check(NamedPolicy::IdentityLoginSource, &[keys.clone()])
            .await
    {
        record_password_submission(&pool, source, None).await?;
        return Ok(error.response(language, false));
    }
    let native = attempt.resolve(&session).await?;
    let step_up = oauth_step_up_target(native.as_ref())?;
    let native_target = native.map(|attempt| attempt.target);
    let shared_target = shared.as_deref().and_then(SharedStaffReturn::destination);
    let report = report
        .as_deref()
        .filter(|_| staff.is_none() && shared_target.is_none());
    let report_query = crate::login_http::report_query(report);
    let retry = format!(
        "/login{}{report_query}",
        login_query(attempt, staff.as_deref(), shared.as_deref())
    );
    let current = session.account_id().await;
    // A stale staff session is replaced by the new sign-in, never used as its actor.
    let staff_current = match (&staff, current) {
        (Some(_), Some(account)) => staff_session_current(&pool, &session, account).await?,
        _ => true,
    };
    if current.is_some() && current != step_up && staff_current {
        record_password_submission(&pool, source, None).await?;
        if let Some(staff) = &staff {
            return Ok(staff_host::login_destination(staff.destination()));
        }
        if step_up.is_some() {
            return Err(StatusCode::BAD_REQUEST);
        }
        return crate::login_http::signed_in_return(
            language,
            &session,
            native_target
                .or_else(|| shared_target.map(str::to_owned))
                .or_else(|| report.map(|report| report.path().to_owned())),
            checkout,
        )
        .await;
    }
    let Some(Form(input)) = form.ok().filter(|Form(input)| input.valid()) else {
        record_password_submission(&pool, source, None).await?;
        return refusal(language, &session, &retry).await;
    };
    let email = oteryn_identity::accounts::normalize_email(&input.email);
    keys.email = Some(email.clone());
    // Read session state before the attempt is counted.
    let actor = if let Some(account) = current.filter(|_| staff_current) {
        Some(MutationActor::browser(
            account,
            session.csrf_token().await.map_err(unavailable)?,
        ))
    } else {
        None
    };
    // Read guest state before MFA waits for the account lock: a concurrent
    // email verification can retire the guest row during that wait.
    let guest_return = match (&staff, &native_target, shared_target, report) {
        (None, None, None, Some(report)) => (Some(report.path().to_owned()), None),
        (None, None, None, None) => crate::login_http::pending_return(&session, checkout)
            .await
            .map_err(unavailable)?,
        _ => (None, None),
    };
    let referral = session.get(REFERRAL).await.map_err(unavailable)?;
    let charge = match limiter.reserve_login(&keys).await {
        Ok(charge) => charge,
        Err(error) => {
            record_password_submission(&pool, source, None).await?;
            return Ok(error.response(language, false));
        }
    };
    let challenge = match context.mfa.begin_login_for(&input, actor.as_ref()).await {
        Ok(challenge) => challenge,
        Err(error) => {
            limiter.release_unanswered_login(charge, &error).await;
            record_password_submission(&pool, source, None).await?;
            return Err(unavailable(error));
        }
    };
    let recorded = match &challenge {
        None if step_up.is_some() => {
            crate::login_http::record_failure(&pool).await;
            record_password_submission(&pool, source, Some(&email)).await
        }
        None => Ok(()),
        Some(_) => record_password_submission(&pool, source, None).await,
    };
    if let Some(challenge) =
        challenge.filter(|challenge| step_up.is_none_or(|account| challenge.account == account))
    {
        if let Err(error) = limiter.accept_login_password(charge).await {
            return Ok(error.response(language, false));
        }
        recorded?;
        let mut data = serde_json::Map::new();
        if let Some(staff) = &staff {
            let target = staff.destination().unwrap_or("/admin");
            data.insert(STAFF_CHALLENGE_RETURN_KEY.into(), target.into());
        } else {
            if native_target.is_none()
                && let Some(target) = shared_target
            {
                data.insert(SHARED_CHALLENGE_RETURN_KEY.into(), target.into());
            }
            let (target, key) = match native_target {
                Some(target) => {
                    data.insert("mfa_native_return".into(), target.clone().into());
                    (Some(target), None)
                }
                None => guest_return,
            };
            data.insert(CHALLENGE_RETURN_KEY.into(), target.into());
            if let Some(key) = key {
                data.insert("mfa_return_source".into(), key.into());
            }
        }
        if let Some(code) = referral {
            data.insert("referral.code".into(), code.into());
        }
        data.insert("mfa_pending".into(), challenge.token.clone().into());
        if step_up.is_some() {
            data.insert("mfa_step_up_pending".into(), challenge.token.clone().into());
        }
        // Discard the stale authenticated cookie before asking for a fresh factor.
        let replace_account = if staff.is_some() { current } else { step_up };
        session::rotate_for_mfa(&session, data, replace_account)
            .await
            .map_err(unavailable)?;
        if replace_account.is_none()
            && let Some(device) = device_cookie(&headers)
        {
            // Nothing has run in this transaction yet, so it can start again.
            let begun = match pool.begin().await {
                Err(error) => match oteryn_db::reconnected(&pool, &error).await {
                    Some(connection) => sqlx::Transaction::begin(connection, None).await,
                    None => Err(error),
                },
                begun => begun,
            };
            let mut tx = begun.map_err(unavailable)?;
            oteryn_db::admin_delivery::lock_authority_writer(&mut tx)
                .await
                .map_err(unavailable)?;
            if let Some(auth) = context
                .mfa
                .trust_in(&mut tx, &challenge.token, &device)
                .await
                .map_err(unavailable)?
            {
                return establish(
                    &context,
                    language,
                    &session,
                    tx,
                    &challenge.token,
                    auth,
                    (staff.is_some(), shared.is_some(), None, checkout),
                )
                .await;
            }
            tx.commit().await.map_err(unavailable)?;
        }
        return Ok(redirect(language, &challenge_path(attempt, &report_query)));
    }
    recorded?;
    if step_up.is_some() {
        return refusal(language, &session, &retry).await;
    }
    let authorization = match context.mfa.password_session(input).await {
        Ok(authorization) => authorization,
        Err(error) => {
            limiter.release_unanswered_login(charge, &error).await;
            record_password_submission(&pool, source, None).await?;
            return Err(unavailable(error));
        }
    };
    let refused = authorization.is_none();
    if refused {
        crate::login_http::record_failure(&pool).await;
    }
    let recorded =
        record_password_submission(&pool, source, refused.then_some(email.as_str())).await;
    if let Some(authorization) = authorization {
        if let Err(error) = limiter.accept_login_password(charge).await {
            return Ok(error.response(language, false));
        }
        recorded?;
        let data = serde_json::Map::from_iter(
            [GRANT.name(), PENDING.name()].map(|key| (key.to_owned(), "".into())),
        );
        let returns = staff.is_none().then(|| {
            let target = native_target
                .or_else(|| shared_target.map(str::to_owned))
                .or_else(|| report.map(|report| report.path().to_owned()));
            (target, checkout)
        });
        let signed_in = crate::login_http::sign_in(
            &pool,
            &session,
            PasswordProof::MfaAware(&authorization),
            &data,
            returns,
        )
        .await
        .map_err(unavailable)?;
        let SignIn::Completed(target) = signed_in else {
            session.retire(None).await.map_err(unavailable)?;
            return Err(StatusCode::UNAUTHORIZED);
        };
        return Ok(crate::login_http::recorded_response(match &staff {
            Some(staff) => staff_host::login_destination(staff.destination()),
            None => crate::login_http::login_destination(language, target),
        }));
    }
    refusal(language, &session, &retry).await
}
#[derive(Default, Deserialize)]
#[serde(default)]
struct Input {
    password: String,
    code: String,
    remember: Option<String>,
    step_up: String,
}
async fn challenge(
    (State(context), checkout): (State<Context>, CheckoutAvailability),
    (supplied, peer): (
        Option<Extension<RateLimiter>>,
        Option<Extension<ConnectInfo<SocketAddr>>>,
    ),
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    (staff, shared_host): ChallengeSurface,
    (headers, OriginalUri(uri), report): (HeaderMap, OriginalUri, Option<Extension<ReportReturn>>),
    form: Result<Form<Input>, axum::extract::rejection::FormRejection>,
) -> Result<Response, StatusCode> {
    let attempt = LoginAttempt::parse(&uri, staff.is_some())?;
    let report = report.as_deref().filter(|_| staff.is_none());
    let report_query = crate::login_http::report_query(report);
    if let Some(account) = session.account_id().await {
        if session.get(STEP_UP_COMPLETED).await.map_err(unavailable)? == Some(true) {
            return Err(StatusCode::UNPROCESSABLE_ENTITY);
        }
        return signed_in_challenge(language, &session, attempt, (account, checkout), report).await;
    }
    let limiter = supplied
        .map(|v| v.0)
        .unwrap_or_else(|| context.limiter.clone());
    if let Err(r) = charge(
        &limiter,
        peer,
        &headers,
        language,
        (None, None, None),
        &[NamedPolicy::IdentityMfaChallengeSource],
    )
    .await
    {
        return Ok(*r);
    }
    let Some((token, id, step_up)) = pending(&context, &session, staff.is_some()).await? else {
        return retry_challenge_login(language, &session, shared_host.is_some(), report).await;
    };
    if step_up && staff.is_some() {
        return Err(StatusCode::NOT_FOUND);
    }
    // Read the destination before counting: it does not depend on the code.
    let selected = challenge_target(attempt, &session, Some(id)).await?;
    if let Err(r) = charge(
        &limiter,
        peer,
        &headers,
        language,
        (None, Some(id.to_string()), None),
        &[
            NamedPolicy::IdentityMfaChallenge,
            NamedPolicy::IdentityMfaChallengeIdentity,
        ],
    )
    .await
    {
        return Ok(*r);
    }
    let input = form.map(|v| v.0).unwrap_or_default();
    // The attempt is counted. A closed connection would lose it before the code
    // is checked, so check it on a connection that answers now.
    let mut tx = oteryn_db::begin_tested(&context.mfa.pool())
        .await
        .map_err(unavailable)?;
    oteryn_db::admin_delivery::lock_authority_writer(&mut tx)
        .await
        .map_err(unavailable)?;
    let auth = if step_up {
        context
            .mfa
            .complete_step_up_in(&mut tx, &token, &input.code)
            .await
    } else {
        context
            .mfa
            .complete_in(
                &mut tx,
                &token,
                &input.code,
                input.remember.as_deref() == Some("yes"),
            )
            .await
    }
    .map_err(unavailable)?;
    if let Some(auth) = auth {
        return establish(
            &context,
            language,
            &session,
            tx,
            &token,
            auth,
            (staff.is_some(), shared_host.is_some(), selected, checkout),
        )
        .await;
    }
    tx.commit().await.map_err(unavailable)?;
    crate::login_http::record_failure(&context.mfa.pool()).await;
    if step_up {
        let mut response = render_page(
            Page {
                step_up,
                failed: true,
                native_query: attempt.query(),
                ..Page::new(language, "challenge", false)
            },
            &session,
        )
        .await?;
        if response.status() == StatusCode::OK {
            *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
        }
        return Ok(response);
    }
    refusal(language, &session, &challenge_path(attempt, &report_query)).await
}
async fn settings_mode(mfa: &Mfa, id: uuid::Uuid) -> Result<&'static str, StatusCode> {
    Ok(if mfa.enrolled(id).await.map_err(unavailable)? {
        "enabled"
    } else {
        "settings"
    })
}

async fn settings(
    headers: HeaderMap,
    State(context): State<Context>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    staff: Option<Extension<StaffHost>>,
) -> Result<Response, StatusCode> {
    let Some(id) = session.account_id().await else {
        return Ok(redirect(language, "/login"));
    };
    let devices = if let Some(grant) = session.get(GRANT).await.map_err(unavailable)? {
        Mfa::remembered_browsers(
            &context.mfa.pool(),
            id,
            &grant,
            device_cookie(&headers).as_deref(),
        )
        .await
        .map_err(unavailable)?
        .unwrap_or_default()
    } else {
        vec![]
    };
    let mut page = Page {
        devices,
        ..Page::new(
            language,
            settings_mode(&context.mfa, id).await?,
            staff.is_some(),
        )
    };
    if page.mode == "enabled" {
        page.remaining_codes = context.mfa.remaining_codes(id).await.map_err(unavailable)?;
    }
    // The native-device controls require the public revocation and sudo routes.
    if context.native_enabled && !page.staff {
        page.native_enabled = true;
        page.native_devices =
            oteryn_gameauth::devices::remembered_for_owner(&context.mfa.pool(), id)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    }
    render_page(page, &session).await
}

async fn enroll(
    State(context): State<Context>,
    supplied: Option<Extension<RateLimiter>>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    (staff, peer): (
        Option<Extension<StaffHost>>,
        Option<Extension<ConnectInfo<SocketAddr>>>,
    ),
    headers: HeaderMap,
    form: Result<Form<Input>, axum::extract::rejection::FormRejection>,
) -> Result<Response, StatusCode> {
    let limiter = supplied
        .map(|v| v.0)
        .unwrap_or_else(|| context.limiter.clone());
    let Some(id) = session.account_id().await else {
        return Ok(redirect(language, "/login"));
    };
    if let Err(r) = charge(
        &limiter,
        peer,
        &headers,
        language,
        (Some(id.to_string()), None, None),
        &[NamedPolicy::IdentityMfaEnrollment],
    )
    .await
    {
        return Ok(*r);
    }
    let input = form.map(|v| v.0).unwrap_or_default();
    if let Some(enrollment) = context
        .mfa
        .enroll(
            oteryn_identity::mutation_actor::MutationActor::browser(
                id,
                session
                    .csrf_token()
                    .await
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
            ),
            &input.password,
        )
        .await
        .map_err(unavailable)?
    {
        return render_page(
            Page {
                secret: enrollment.secret,
                ..Page::new(language, "enrollment", staff.is_some())
            },
            &session,
        )
        .await;
    }
    refusal(language, &session, "/mfa").await
}
async fn confirm(
    State(context): State<Context>,
    supplied: Option<Extension<RateLimiter>>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    (staff, peer): (
        Option<Extension<StaffHost>>,
        Option<Extension<ConnectInfo<SocketAddr>>>,
    ),
    headers: HeaderMap,
    form: Result<Form<Input>, axum::extract::rejection::FormRejection>,
) -> Result<Response, StatusCode> {
    let limiter = supplied
        .map(|v| v.0)
        .unwrap_or_else(|| context.limiter.clone());
    let Some(id) = session.account_id().await else {
        return Ok(redirect(language, "/login"));
    };
    if let Err(r) = charge(
        &limiter,
        peer,
        &headers,
        language,
        (Some(id.to_string()), None, None),
        &[NamedPolicy::IdentityMfaEnrollment],
    )
    .await
    {
        return Ok(*r);
    }
    let input = form.map(|v| v.0).unwrap_or_default();
    if let Some(codes) = context
        .mfa
        .confirm_with_step_up(
            oteryn_identity::mutation_actor::MutationActor::browser(
                id,
                session
                    .csrf_token()
                    .await
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
            ),
            &input.password,
            &input.code,
            &input.step_up,
        )
        .await
        .map_err(unavailable)?
    {
        // The transaction already revoked the session. Deliver the codes
        // without a cookie write that could race with a later sign-in.
        return Ok(oteryn_web::render(&Page {
            codes,
            ..Page::new(language, "codes", staff.is_some())
        }));
    }
    refusal(language, &session, "/mfa").await
}
#[derive(Deserialize)]
struct DeviceForm {
    device: String,
    label: Option<String>,
}

#[derive(Clone, Copy)]
enum DeviceAction {
    Rename,
    Remove,
}

async fn change_device(
    (State(context), Extension(action)): (State<Context>, Extension<DeviceAction>),
    supplied: Option<Extension<RateLimiter>>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    form: Result<Form<DeviceForm>, axum::extract::rejection::FormRejection>,
) -> Result<Response, StatusCode> {
    let limiter = supplied
        .map(|v| v.0)
        .unwrap_or_else(|| context.limiter.clone());
    let Some(id) = session.account_id().await else {
        return Ok(redirect(language, "/login"));
    };
    if let Err(r) = charge(
        &limiter,
        peer,
        &headers,
        language,
        (Some(id.to_string()), None, None),
        &[NamedPolicy::IdentitySecurityMutation],
    )
    .await
    {
        return Ok(*r);
    }
    let Some(grant) = session.get(GRANT).await.map_err(unavailable)? else {
        return Err(StatusCode::FORBIDDEN);
    };
    let Form(input) = form.map_err(|_| StatusCode::BAD_REQUEST)?;
    let actor = MutationActor::browser(id, session.csrf_token().await.map_err(unavailable)?);
    let mut tx = oteryn_db::transaction::begin_mutation(&context.mfa.pool())
        .await
        .map_err(unavailable)?;
    oteryn_db::admin_delivery::lock_authority_writer(&mut tx)
        .await
        .map_err(unavailable)?;
    if matches!(action, DeviceAction::Rename) {
        let label = input.label.ok_or(StatusCode::BAD_REQUEST)?;
        if !Mfa::rename_device(&mut tx, actor, &grant, &input.device, &label)
            .await
            .map_err(unavailable)?
        {
            tx.rollback().await.map_err(unavailable)?;
            return refusal(language, &session, "/mfa#remembered-devices").await;
        }
        tx.commit().await.map_err(unavailable)?;
        return Ok(redirect(language, "/mfa#remembered-devices"));
    }
    if !context
        .mfa
        .satisfied_in_transaction(&mut tx, id, &grant)
        .await
        .map_err(unavailable)?
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let removed = match context
        .mfa
        .remove_device_in_transaction(&mut tx, actor, &input.device)
        .await
    {
        Err(sqlx::Error::RowNotFound) => {
            tx.rollback().await.map_err(unavailable)?;
            return refusal(language, &session, "/mfa#remembered-devices").await;
        }
        result => result.map_err(unavailable)?,
    };
    if !removed {
        tx.commit().await.map_err(unavailable)?;
        return refusal(language, &session, "/mfa#remembered-devices").await;
    }
    if !session.live_in(&mut tx).await.map_err(unavailable)? {
        tx.rollback().await.map_err(unavailable)?;
        return refusal(language, &session, "/mfa#remembered-devices").await;
    }
    let rotation = session::rotate_in_transaction(&session, &mut tx, None)
        .await
        .map_err(unavailable)?;
    if !oteryn_db::live_browser_session(&mut tx, id, &rotation.identity_hash())
        .await
        .map_err(unavailable)?
    {
        tx.rollback().await.map_err(unavailable)?;
        return refusal(language, &session, "/mfa#remembered-devices").await;
    }
    tx.commit().await.map_err(unavailable)?;
    session::apply_rotation(&session, rotation).await;
    Ok(redirect(language, "/mfa#remembered-devices"))
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    Replace,
    Remove,
    RotateCodes,
}

#[derive(Deserialize)]
struct ManagementInput {
    action: Operation,
    password: String,
    code: String,
}

#[derive(Deserialize)]
struct ConfirmationInput {
    password: String,
    code: String,
}

struct SecurityRequest {
    language: Language,
    staff: bool,
    session: BrowserSession,
    id: uuid::Uuid,
}

impl axum::extract::FromRequestParts<Context> for SecurityRequest {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        context: &Context,
    ) -> Result<Self, Response> {
        let language = *parts
            .extensions
            .get::<Language>()
            .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
        let session = parts
            .extensions
            .get::<BrowserSession>()
            .cloned()
            .ok_or_else(|| StatusCode::FORBIDDEN.into_response())?;
        let id = session
            .account_id()
            .await
            .ok_or_else(|| StatusCode::FORBIDDEN.into_response())?;
        let limiter = parts
            .extensions
            .get::<RateLimiter>()
            .unwrap_or(&context.limiter);
        charge(
            limiter,
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .copied()
                .map(Extension),
            &parts.headers,
            language,
            (Some(id.to_string()), None, None),
            &[NamedPolicy::IdentitySecurityMutation],
        )
        .await
        .map_err(|response| *response)?;
        Ok(Self {
            staff: parts.extensions.get::<StaffHost>().is_some(),
            language,
            session,
            id,
        })
    }
}

impl SecurityRequest {
    async fn actor(&self) -> Result<MutationActor, StatusCode> {
        Ok(MutationActor::browser(
            self.id,
            self.session.csrf_token().await.map_err(unavailable)?,
        ))
    }

    async fn proof_refusal(
        &self,
        status: StatusCode,
        mode: &'static str,
    ) -> Result<Response, StatusCode> {
        let page = Page {
            failed: true,
            csrf: self.session.csrf_token().await.map_err(unavailable)?,
            ..Page::new(self.language, mode, self.staff)
        };
        Ok(oteryn_web::render_form_refusal(status, &page))
    }

    async fn codes(&self, codes: Vec<String>) -> Result<Response, StatusCode> {
        session::clear_revoked_session(&self.session).await;
        Ok(oteryn_web::render(&Page {
            codes,
            ..Page::new(self.language, "codes", self.staff)
        }))
    }
}

fn validate_proof(password: &str, code: &str) -> Result<(), StatusCode> {
    if password.is_empty()
        || password.len() > 1024
        || code.len() != 6
        || !code.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(())
}

async fn manage(
    State(context): State<Context>,
    request: SecurityRequest,
    Form(input): Form<ManagementInput>,
) -> Result<Response, StatusCode> {
    if let Err(status) = validate_proof(&input.password, &input.code) {
        return request.proof_refusal(status, "management-refused").await;
    }
    let action = match input.action {
        Operation::Replace => ManagementAction::Replace,
        Operation::Remove => ManagementAction::Remove,
        Operation::RotateCodes => ManagementAction::RotateCodes,
    };
    let Some(result) = context
        .mfa
        .manage(request.actor().await?, &input.password, &input.code, action)
        .await
        .map_err(unavailable)?
    else {
        return request
            .proof_refusal(StatusCode::FORBIDDEN, "management-refused")
            .await;
    };
    match result {
        ManagementResult::Replacement(secret) => {
            render_page(
                Page {
                    secret,
                    ..Page::new(request.language, "replacement", request.staff)
                },
                &request.session,
            )
            .await
        }
        ManagementResult::Removed => {
            session::clear_revoked_session(&request.session).await;
            Ok(redirect(request.language, "/login"))
        }
        ManagementResult::Codes(codes) => request.codes(codes).await,
    }
}

async fn confirm_replacement(
    State(context): State<Context>,
    request: SecurityRequest,
    Form(input): Form<ConfirmationInput>,
) -> Result<Response, StatusCode> {
    if let Err(status) = validate_proof(&input.password, &input.code) {
        return request.proof_refusal(status, "replacement").await;
    }
    let Some(codes) = context
        .mfa
        .confirm_replacement(request.actor().await?, &input.password, &input.code)
        .await
        .map_err(unavailable)?
    else {
        return request
            .proof_refusal(StatusCode::FORBIDDEN, "replacement")
            .await;
    };
    request.codes(codes).await
}

#[derive(Deserialize)]
struct NativeInput {
    family: uuid::Uuid,
}

async fn revoke_native(
    State(context): State<Context>,
    request: SecurityRequest,
    Form(input): Form<NativeInput>,
) -> Result<Response, StatusCode> {
    if !context.native_enabled {
        return Err(StatusCode::NOT_FOUND);
    }
    let hash = request
        .session
        .identity_hash()
        .await
        .ok_or(StatusCode::FORBIDDEN)?;
    let mut tx = context.mfa.pool().begin().await.map_err(unavailable)?;
    oteryn_db::admin_delivery::lock_authority_writer(&mut tx)
        .await
        .map_err(unavailable)?;
    let active: Option<uuid::Uuid> = sqlx::query_scalar("SELECT id FROM accounts WHERE id=$1 AND status='active' AND email_verified_at IS NOT NULL FOR UPDATE")
        .bind(request.id).fetch_optional(&mut *tx).await.map_err(unavailable)?;
    if active.is_none() {
        return Err(StatusCode::FORBIDDEN);
    }
    let until: Option<OffsetDateTime> = sqlx::query_scalar("SELECT sudo_until FROM web_sessions WHERE id_hash=$1 AND account_id=$2 AND sudo_until>clock_timestamp() AND sudo_until<=clock_timestamp()+interval '15 minutes' AND least(idle_expires_at,absolute_expires_at)>clock_timestamp()")
        .bind(hash).bind(request.id).fetch_optional(&mut *tx).await.map_err(unavailable)?;
    let until = until.ok_or(StatusCode::FORBIDDEN)?;
    let revoked =
        oteryn_gameauth::devices::revoke_remembered_for_owner(&mut tx, request.id, input.family)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if !revoked {
        return Err(StatusCode::FORBIDDEN);
    }
    oteryn_identity::native_devices::expire_unused_tickets(&mut tx, request.id, input.family)
        .await
        .map_err(unavailable)?;
    sqlx::query("INSERT INTO audit_log(actor,action,target,before,after,request_id) VALUES($1,'account.native_device.revoked',$2,'{\"revoked\":false}','{\"revoked\":true}',$3)")
        .bind(request.id).bind(input.family.to_string()).bind(uuid::Uuid::now_v7())
        .execute(&mut *tx).await.map_err(unavailable)?;
    if !request
        .session
        .live_in(&mut tx)
        .await
        .map_err(unavailable)?
    {
        tx.rollback().await.map_err(unavailable)?;
        return Err(StatusCode::FORBIDDEN);
    }
    let rotation = session::rotate_in_transaction(&request.session, &mut tx, until)
        .await
        .map_err(unavailable)?;
    if !oteryn_db::live_browser_session(&mut tx, request.id, &rotation.identity_hash())
        .await
        .map_err(unavailable)?
    {
        tx.rollback().await.map_err(unavailable)?;
        return Err(StatusCode::FORBIDDEN);
    }
    tx.commit().await.map_err(unavailable)?;
    session::apply_rotation(&request.session, rotation).await;
    Ok(redirect(request.language, "/mfa"))
}

#[cfg(test)]
pub(crate) use crate::identity_test_db as test_db;

#[cfg(test)]
#[path = "mfa_http_tests.rs"]
mod tests;
