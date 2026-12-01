//! Composition adapter, compiled by the binary to keep identity independent of web.
use crate::login_http::{
    TurnstileAdmission, TurnstileForm, record_password_submission, submission_source,
};
use crate::staff_host::{self, StaffHost};
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{ConnectInfo, OriginalUri, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use fluent_bundle::{FluentBundle, FluentResource};
use oteryn_identity::{
    abuse::turnstile::{Verifier, Widget},
    login::Credentials,
    mfa::{Authenticated, Mfa},
    recovery_key::{FEATURE as RECOVERY_FEATURE, FeatureFlags},
};
use oteryn_notify::{Email, EmailSender, SmtpSender};
use oteryn_web::{
    Language,
    chrome::TurnstileCsp,
    ratelimit::{Denial, Keys, NamedPolicy, RateLimiter},
    session::{self, BrowserSession, PrivilegeChange, SessionKey, SessionLayer},
};
use serde::Deserialize;
use sqlx::PgPool;
use std::{net::SocketAddr, sync::Arc};
pub(crate) const PENDING: SessionKey<String> = SessionKey::new("mfa_pending");
const REFERRAL: SessionKey<String> = SessionKey::new("referral.code");
const FAILED: SessionKey<bool> = SessionKey::new("mfa_failed");
const CHALLENGE_FAILED: SessionKey<bool> = SessionKey::new("mfa_challenge_failed");
const CHALLENGE_PATH: &str = "/mfa/challenge";
const DISABLE_PATH: &str = "/mfa/disable";
const DISABLE_FAILED: SessionKey<bool> = SessionKey::new("mfa_disable_failed");
pub(crate) const GRANT: SessionKey<String> =
    SessionKey::new(oteryn_identity::mfa::SESSION_GRANT_KEY);
const TRUSTED: &str = "__Host-oteryn_mfa_device";
#[derive(Clone)]
struct Context {
    mfa: Mfa,
    limiter: RateLimiter,
    email_sender: Option<Arc<dyn EmailSender>>,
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
pub fn configured(app: Router, pool: PgPool) -> Result<Router, sqlx::Error> {
    if !std::env::var("OTERYN_ACCOUNT_MFA").is_ok_and(|v| v == "true") {
        return Ok(app);
    }
    if !std::env::var("OTERYN_ACCOUNT_LOGIN").is_ok_and(|v| v == "true") {
        return Ok(app);
    }
    let mfa = Mfa::configured(pool.clone())?;
    let mut sessions = SessionLayer::new(pool.clone());
    sessions.csrf.trusted_origins = std::env::var("OTERYN_PUBLIC_ORIGIN")
        .ok()
        .into_iter()
        .collect();
    Ok(compose(app, pool, mfa, sessions))
}
fn compose(app: Router, pool: PgPool, mfa: Mfa, sessions: SessionLayer) -> Router {
    compose_context(
        app,
        Context {
            mfa,
            limiter: RateLimiter::new(pool),
            email_sender: None,
        },
        sessions,
    )
}

fn compose_context(app: Router, context: Context, sessions: SessionLayer) -> Router {
    let mut routes = Router::new();
    for prefix in ["", "/pl", "/en"] {
        routes = routes
            .route(&format!("{prefix}/mfa/login"), get(show_login).post(login))
            .route(
                &format!("{prefix}/mfa/challenge"),
                get(show_challenge).post(challenge),
            )
            .route(&format!("{prefix}/mfa/email"), post(email))
            .route(
                &format!("{prefix}{DISABLE_PATH}"),
                get(show_disable).post(disable),
            )
            .route(&format!("{prefix}/mfa"), get(settings))
            .route(&format!("{prefix}/mfa/enroll"), post(enroll))
            .route(
                &format!("{prefix}/mfa/confirm"),
                post(recovery_codes).layer(Extension(RecoveryAction::Confirm)),
            )
            .route(
                &format!("{prefix}/mfa/recovery-codes"),
                post(recovery_codes).layer(Extension(RecoveryAction::Regenerate)),
            )
            .route(&format!("{prefix}/mfa/devices"), post(remove_device));
    }
    let admin_host = std::env::var("OTERYN_ADMIN_HOST").ok().filter(|host| {
        std::env::var("OTERYN_ADMIN_PANEL").is_ok_and(|flag| flag == "true")
            && host.parse::<axum::http::uri::Authority>().is_ok()
    });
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
            (sessions, admin_host),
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
    // The outer fallback dispatches after rewriting, avoiding duplicate /login route ownership.
    Router::new()
        .fallback_service(oteryn_web::observability::carry_matched_path(app))
        .layer(axum::middleware::from_fn(rewrite_login))
}
async fn mfa_session(
    State((layer, admin_host)): State<(SessionLayer, Option<String>)>,
    mut request: Request,
    next: Next,
) -> Response {
    let mut hosts = request.headers().get_all(header::HOST).iter();
    if let Some(host) = admin_host
        && hosts
            .next()
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case(&host))
        && hosts.next().is_none()
    {
        // The outer router can supply its public CSRF policy via an extension.
        // Keep its other settings while selecting the dedicated host's origin.
        let csrf = request.extensions_mut().get_or_insert(layer.csrf.clone());
        csrf.trusted_origins = vec![format!("https://{}", host.to_ascii_lowercase())];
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
        if request.extensions().get::<StaffHost>().is_some()
            && let Some(query) = request.uri().query()
        {
            login.push('?');
            login.push_str(query);
        }
        return Redirect::temporary(&login).into_response();
    }
    let recovery_off = matches!(path, DISABLE_PATH | "/pl/mfa/disable" | "/en/mfa/disable")
        && !recovery_enabled(request.extensions().get::<FeatureFlags>());
    if ["/login", "/pl/login", "/en/login"].contains(&path) {
        let replacement = path.replace("/login", "/mfa/login");
        if let Ok(uri) = replacement.parse() {
            *request.uri_mut() = uri;
        }
    }
    let mut response = if recovery_off {
        StatusCode::NOT_FOUND.into_response()
    } else {
        next.run(request).await
    };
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
/// After a completed login: the stored OAuth authorize or checkout target
/// (consumed once), otherwise the home page.
async fn home_or_return(
    language: Language,
    session: &BrowserSession,
) -> Result<Response, StatusCode> {
    match crate::login_http::take_return(session)
        .await
        .map_err(unavailable)?
    {
        Some(target) => {
            let mut response = Redirect::to(&target).into_response();
            *response.status_mut() = StatusCode::FOUND;
            Ok(response)
        }
        None => Ok(redirect(language, "/")),
    }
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
    csrf: String,
    mode: &'static str,
    failed: bool,
    recovery_notice: String,
    passkeys_enabled: bool,
    recovery_enabled: bool,
    secret: String,
    codes: Vec<String>,
    devices: Vec<String>,
    turnstile: Widget,
}
impl Page {
    fn new(language: Language, mode: &'static str, staff: bool) -> Self {
        Self {
            lang: language.code(),
            language,
            staff,
            csrf: String::new(),
            mode,
            failed: false,
            recovery_notice: String::new(),
            passkeys_enabled: false,
            recovery_enabled: false,
            secret: String::new(),
            codes: vec![],
            devices: vec![],
            turnstile: Widget::default(),
        }
    }

    fn title(&self) -> String {
        match self.mode {
            "login" | "challenge" if self.staff => staff_host::title(self.language),
            "login" => self.text("shell-login"),
            "disable" => self.text("mfa-disable-title"),
            _ => self.text("mfa-title"),
        }
    }

    fn overview_enabled(&self) -> bool {
        oteryn_identity::navigation::overview_enabled()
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
    let mut response = oteryn_web::render(&page);
    TurnstileCsp::mark(&mut response, &page.turnstile);
    if !page.turnstile.error.is_empty() && response.status() == StatusCode::OK {
        *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
    }
    Ok(response)
}
async fn show_login(
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    OriginalUri(uri): OriginalUri,
    flags: Option<Extension<FeatureFlags>>,
    headers: HeaderMap,
    (Extension(nonce), verifier, rejection): TurnstileForm,
    staff: Option<Extension<StaffHost>>,
) -> Result<Response, StatusCode> {
    let rejected = rejection.is_some();
    if !rejected && let Some(staff) = &staff {
        staff.remember_return(&session).await?;
        if session.account_id().await.is_some() {
            return staff_host::return_after_login(&session).await;
        }
    }
    render_page(
        Page {
            recovery_notice: if rejected {
                String::new()
            } else {
                crate::login_http::take_recovery_notice(&session, language).await?
            },
            passkeys_enabled: staff.is_none()
                && crate::passkeys_http::sign_in_available(&uri, &headers),
            recovery_enabled: recovery_enabled(flags.as_deref()),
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
async fn refusal(
    language: Language,
    session: &BrowserSession,
    path: &str,
) -> Result<Response, StatusCode> {
    let failed_key = match path {
        CHALLENGE_PATH => CHALLENGE_FAILED,
        DISABLE_PATH => DISABLE_FAILED,
        _ => FAILED,
    };
    session.set(failed_key, &true).await.map_err(unavailable)?;
    Ok(redirect(language, path))
}
fn recovery_enabled(flags: Option<&FeatureFlags>) -> bool {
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
) -> Result<Option<String>, StatusCode> {
    let token = session
        .get(PENDING)
        .await
        .map_err(unavailable)?
        .unwrap_or_default();
    Ok(context
        .mfa
        .pending_account(&token)
        .await
        .map_err(unavailable)?
        .map(|_| token))
}
async fn show_challenge(
    State(context): State<Context>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    staff: Option<Extension<StaffHost>>,
) -> Result<Response, StatusCode> {
    if session.account_id().await.is_some() {
        return Ok(redirect(language, "/"));
    }
    if pending(&context, &session).await?.is_none() {
        return Ok(redirect(language, "/login"));
    }
    render_page(Page::new(language, "challenge", staff.is_some()), &session).await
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
fn device_cookie(headers: &HeaderMap) -> Option<String> {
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
async fn validate_rotated_session(
    context: &Context,
    session: &BrowserSession,
    authorization: &oteryn_identity::mfa::SessionAuthorization,
) -> Result<(), StatusCode> {
    let valid = authorization.current(&context.mfa).await;
    if matches!(valid, Ok(true)) {
        return Ok(());
    }
    session::rotate(session, PrivilegeChange::Logout)
        .await
        .map_err(unavailable)?;
    Err(if valid.is_err() {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::UNAUTHORIZED
    })
}
async fn establish(
    context: &Context,
    language: Language,
    session: &BrowserSession,
    auth: Authenticated,
    staff: bool,
) -> Result<Response, StatusCode> {
    let authorization = context
        .mfa
        .authorize_session(&auth)
        .await
        .map_err(unavailable)?
        .ok_or(StatusCode::UNAUTHORIZED)?;
    session
        .set(PENDING, &String::new())
        .await
        .map_err(unavailable)?;
    session::rotate(
        session,
        PrivilegeChange::AuthorizedLogin(auth.account, authorization.generation()),
    )
    .await
    .map_err(unavailable)?;
    if let Err(error) = session.set(GRANT, &auth.grant).await {
        session::rotate(session, PrivilegeChange::Logout)
            .await
            .map_err(unavailable)?;
        return Err(unavailable(error));
    }
    validate_rotated_session(context, session, &authorization).await?;
    crate::sessions_http::complete_login(&context.mfa.pool(), session, auth.account).await?;
    let mut response = if staff {
        staff_host::return_after_login(session).await?
    } else {
        home_or_return(language, session).await?
    };
    if let Some(device) = auth.trusted {
        let value = HeaderValue::from_str(&format!(
            "{TRUSTED}={device}; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age=2592000"
        ))
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    Ok(response)
}
async fn login(
    State(context): State<Context>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    (supplied, peer): (
        Option<Extension<RateLimiter>>,
        Option<Extension<ConnectInfo<SocketAddr>>>,
    ),
    (headers, uri, flags): (HeaderMap, OriginalUri, Option<Extension<FeatureFlags>>),
    (turnstile, admitted, staff): (
        TurnstileForm,
        Option<Extension<TurnstileAdmission>>,
        Option<Extension<StaffHost>>,
    ),
    form: Result<Form<Credentials>, axum::extract::rejection::FormRejection>,
) -> Result<Response, StatusCode> {
    if turnstile.2.is_some() {
        return show_login(
            Extension(language),
            Extension(session),
            uri,
            flags,
            headers,
            turnstile,
            staff,
        )
        .await;
    }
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
    if session.account_id().await.is_some() {
        record_password_submission(&pool, source, None).await?;
        if staff.is_some() {
            return staff_host::return_after_login(&session).await;
        }
        return Ok(redirect(language, "/"));
    }
    let Some(Form(input)) = form.ok().filter(|Form(input)| input.valid()) else {
        record_password_submission(&pool, source, None).await?;
        return refusal(language, &session, "/login").await;
    };
    let email = oteryn_identity::accounts::normalize_email(&input.email);
    keys.email = Some(email.clone());
    if let Err(error) = limiter.check(NamedPolicy::IdentityLogin, &[keys]).await {
        record_password_submission(&pool, source, None).await?;
        return Ok(error.response(language, false));
    }
    let challenge = context.mfa.begin_login(&input).await;
    if !matches!(challenge, Ok(None)) {
        record_password_submission(&pool, source, None).await?;
    }
    if let Some(challenge) = challenge.map_err(unavailable)? {
        // Carry the selected post-login target across the anonymous reset.
        let target = if staff.is_some() {
            staff_host::pending_return(&session).await
        } else {
            crate::login_http::pending_return(&session).await
        }
        .map_err(unavailable)?;
        let referral = if session.account_id().await.is_none() {
            session.get(REFERRAL).await.map_err(unavailable)?
        } else {
            None
        };
        session::rotate(&session, PrivilegeChange::ResetAnonymous)
            .await
            .map_err(unavailable)?;
        if let Some(code) = referral {
            session.set(REFERRAL, &code).await.map_err(unavailable)?;
        }
        if staff.is_some() {
            staff_host::keep_return(&session, target).await
        } else {
            crate::login_http::keep_return(&session, target).await
        }
        .map_err(unavailable)?;
        session
            .set(GRANT, &String::new())
            .await
            .map_err(unavailable)?;
        session
            .set(PENDING, &challenge.token)
            .await
            .map_err(unavailable)?;
        if let Some(device) = device_cookie(&headers)
            && let Some(auth) = context
                .mfa
                .trust(&challenge.token, &device)
                .await
                .map_err(unavailable)?
        {
            return establish(&context, language, &session, auth, staff.is_some()).await;
        }
        return Ok(redirect(language, CHALLENGE_PATH));
    }
    let authorization = context.mfa.password_session(input).await;
    let refused = matches!(authorization, Ok(None));
    if refused {
        crate::login_http::record_failure(&pool).await;
    }
    record_password_submission(&pool, source, refused.then_some(email.as_str())).await?;
    if let Some(authorization) = authorization.map_err(unavailable)? {
        let account = authorization.account;
        session
            .set(GRANT, &String::new())
            .await
            .map_err(unavailable)?;
        session
            .set(PENDING, &String::new())
            .await
            .map_err(unavailable)?;
        session::rotate(
            &session,
            PrivilegeChange::AuthorizedLogin(account, authorization.generation()),
        )
        .await
        .map_err(unavailable)?;
        validate_rotated_session(&context, &session, &authorization).await?;
        crate::sessions_http::complete_login(&context.mfa.pool(), &session, account).await?;
        if staff.is_some() {
            return staff_host::return_after_login(&session).await;
        }
        return home_or_return(language, &session).await;
    }
    refusal(language, &session, "/login").await
}
#[derive(Default, Deserialize)]
#[serde(default)]
struct Input {
    password: String,
    code: String,
    remember: Option<String>,
    device: String,
}
async fn challenge(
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
    if session.account_id().await.is_some() {
        return Ok(redirect(language, "/"));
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
    let Some(token) = pending(&context, &session).await? else {
        return Ok(redirect(language, "/login"));
    };
    let id = context
        .mfa
        .pending_account(&token)
        .await
        .map_err(unavailable)?
        .ok_or(StatusCode::UNAUTHORIZED)?;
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
    if let Some(auth) = context
        .mfa
        .complete(
            &token,
            &input.code,
            input.remember.as_deref() == Some("yes"),
        )
        .await
        .map_err(unavailable)?
    {
        return establish(&context, language, &session, auth, staff.is_some()).await;
    }
    crate::login_http::record_failure(&context.mfa.pool()).await;
    refusal(language, &session, CHALLENGE_PATH).await
}
async fn email(
    State(context): State<Context>,
    supplied: Option<Extension<RateLimiter>>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    if session.account_id().await.is_some() {
        return Ok(redirect(language, "/"));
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
    let Some(token) = pending(&context, &session).await? else {
        return Ok(redirect(language, "/login"));
    };
    let id = context
        .mfa
        .pending_account(&token)
        .await
        .map_err(unavailable)?
        .ok_or(StatusCode::UNAUTHORIZED)?;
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
    // Validate the transport before issuing a code.
    let sender = match &context.email_sender {
        Some(sender) => Arc::clone(sender),
        None => {
            let host =
                std::env::var("OTERYN_SMTP_HOST").map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            let from =
                std::env::var("OTERYN_MAIL_FROM").map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            Arc::new(smtp_sender(&host, from)?)
        }
    };
    // Use a monotonic budget derived from the database clock and leave time to enter
    // the code after SMTP accepts it. A slow inbox can still deliver after the deadline.
    let started = tokio::time::Instant::now();
    let Some(mail) = context.mfa.email_code(&token).await.map_err(unavailable)? else {
        return Ok(redirect(language, "/login"));
    };
    let (subject, body) = challenge_email(language, &mail)?;
    let budget = mail
        .remaining
        .saturating_sub(std::time::Duration::from_secs(15));
    let deadline = started + budget;
    if tokio::time::Instant::now() >= deadline {
        return Ok(redirect(language, "/login"));
    }
    let message = email_message(&mail.recipient, subject, body);
    tokio::time::timeout_at(deadline, sender.send(&message))
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    context
        .mfa
        .email_delivered(&token, &mail.code)
        .await
        .map_err(unavailable)?;
    Ok(redirect(language, CHALLENGE_PATH))
}

fn challenge_email(
    language: Language,
    mail: &oteryn_identity::mfa::EmailCode,
) -> Result<(String, String), StatusCode> {
    let text = Page::new(language, "", false);
    let deadline = mail
        .expires_at
        .to_offset(time::UtcOffset::UTC)
        .replace_nanosecond(0)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .format(&time::format_description::well_known::Rfc3339)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok((
        text.text("mfa-email-subject"),
        format!(
            "{} {}\n\n{}",
            text.text("mfa-email-body"),
            deadline,
            mail.code
        ),
    ))
}

fn smtp_sender(host: &str, from: String) -> Result<SmtpSender, StatusCode> {
    SmtpSender::new(
        host,
        std::env::var("OTERYN_SMTP_USERNAME").map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
        std::env::var("OTERYN_SMTP_PASSWORD").map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
        from,
    )
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

fn email_message(to: &str, subject: String, body: String) -> Email {
    // The markup contains only static translations, a timestamp and a hexadecimal code.
    let html = format!("<p>{}</p>", body.replace("\n\n", "</p><p>"));
    Email {
        id: uuid::Uuid::now_v7(),
        recipient: to.to_owned(),
        subject,
        text: body,
        html,
        unsubscribe: None,
    }
}

#[cfg(test)]
pub(crate) async fn send_email(
    host: &str,
    from: &str,
    to: &str,
    subject: String,
    body: String,
) -> Result<(), StatusCode> {
    smtp_sender(host, from.to_owned())?
        .send(&email_message(to, subject, body))
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}
async fn settings_mode(mfa: &Mfa, id: uuid::Uuid) -> Result<&'static str, StatusCode> {
    Ok(if mfa.enrolled(id).await.map_err(unavailable)? {
        "enabled"
    } else {
        "settings"
    })
}

async fn settings(
    State(context): State<Context>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    staff: Option<Extension<StaffHost>>,
) -> Result<Response, StatusCode> {
    let Some(id) = session.account_id().await else {
        return Ok(redirect(language, "/login"));
    };
    let devices = if session_satisfied(&context.mfa, &session).await {
        context.mfa.devices(id).await.map_err(unavailable)?
    } else {
        vec![]
    };
    render_page(
        Page {
            devices,
            ..Page::new(
                language,
                settings_mode(&context.mfa, id).await?,
                staff.is_some(),
            )
        },
        &session,
    )
    .await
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
#[derive(Clone, Copy)]
enum RecoveryAction {
    Confirm,
    Regenerate,
}

async fn recovery_codes(
    State(context): State<Context>,
    supplied: Option<Extension<RateLimiter>>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    (staff, peer): (
        Option<Extension<StaffHost>>,
        Option<Extension<ConnectInfo<SocketAddr>>>,
    ),
    (headers, Extension(action)): (HeaderMap, Extension<RecoveryAction>),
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
    let actor = oteryn_identity::mutation_actor::MutationActor::browser(
        id,
        session.csrf_token().await.map_err(unavailable)?,
    );
    let codes = match action {
        RecoveryAction::Confirm => {
            context
                .mfa
                .confirm(actor, &input.password, &input.code)
                .await
        }
        RecoveryAction::Regenerate => {
            context
                .mfa
                .regenerate_recovery_codes(actor, &input.password, &input.code)
                .await
        }
    }
    .map_err(unavailable)?;
    if let Some(codes) = codes {
        // The mutation already revoked the session in the transaction. The
        // one-time recovery codes must reach the browser without a second write.
        let mut response = oteryn_web::render(&Page {
            codes,
            ..Page::new(language, "codes", staff.is_some())
        });
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        response.headers_mut().append(
            header::SET_COOKIE,
            HeaderValue::from_static(
                "__Host-oteryn_session=; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age=0",
            ),
        );
        return Ok(response);
    }
    refusal(language, &session, "/mfa").await
}
async fn remove_device(
    State(context): State<Context>,
    supplied: Option<Extension<RateLimiter>>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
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
        &[NamedPolicy::IdentitySecurityMutation],
    )
    .await
    {
        return Ok(*r);
    }
    if !session_satisfied(&context.mfa, &session).await {
        return Err(StatusCode::FORBIDDEN);
    }
    let input = form.map(|v| v.0).unwrap_or_default();
    let removed = context
        .mfa
        .remove_device(
            oteryn_identity::mutation_actor::MutationActor::browser(
                id,
                session
                    .csrf_token()
                    .await
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
            ),
            &input.device,
        )
        .await
        .map_err(unavailable)?;
    if !removed {
        return refusal(language, &session, "/mfa#remembered-devices").await;
    }
    Ok(redirect(language, "/mfa#remembered-devices"))
}
#[cfg(test)]
#[path = "mfa_test_db.rs"]
pub(crate) mod test_db;

#[cfg(test)]
#[path = "mfa_http_tests.rs"]
mod tests;
