//! Composition adapter, compiled by the binary to keep identity independent of web.
use crate::login_http::{
    AdmittedTurnstileForm, LoginAttempt, LoginSurface, TurnstileForm, record_password_submission,
    submission_source,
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
    mfa::{
        Authenticated, Mfa,
        completion::{Delivery, Factor, Receipt},
    },
    recovery_key::{FEATURE as RECOVERY_FEATURE, FeatureFlags},
};
use oteryn_web::{
    Language,
    chrome::TurnstileCsp,
    ratelimit::{Denial, Keys, NamedPolicy, RateLimiter},
    session::{self, BrowserSession, PrivilegeChange, SessionKey, SessionLayer},
};
use serde::Deserialize;
use sqlx::PgPool;
use std::net::SocketAddr;
pub(crate) const PENDING: SessionKey<String> = SessionKey::new("mfa_pending");
const CHALLENGE_RETURN_KEY: &str = "mfa_return";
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
pub async fn configured(app: Router, pool: PgPool) -> Result<Router, sqlx::Error> {
    let login = oteryn_identity::login::enabled();
    let enabled = std::env::var("OTERYN_ACCOUNT_MFA").as_deref() == Ok("true");
    if !mfa_required(&pool, login, enabled).await? {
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

fn compose(app: Router, pool: PgPool, mfa: Mfa, sessions: SessionLayer) -> Router {
    let context = Context {
        mfa,
        limiter: RateLimiter::new(pool),
    };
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
            .route(&format!("{prefix}/mfa/confirm"), post(confirm))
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
    step_up: bool,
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
            registration_available: false,
            csrf: String::new(),
            mode,
            failed: false,
            recovery_notice: String::new(),
            native_query: String::new(),
            step_up: false,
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
    (staff, signup): LoginSurface,
) -> Result<Response, StatusCode> {
    let attempt = LoginAttempt::parse(&uri, staff.is_some())?;
    let native = attempt.resolve(&session).await?;
    let step_up = native.as_ref().and_then(|attempt| attempt.step_up);
    if staff.is_none() && step_up.is_none() && session.account_id().await.is_some() {
        return crate::login_http::signed_in_return(
            language,
            &session,
            native.map(|attempt| attempt.target),
        )
        .await;
    }
    let rejected = rejection.is_some();
    if !rejected
        && let Some(staff) = &staff
        && session.account_id().await.is_some()
    {
        return Ok(staff_host::login_destination(staff.destination()));
    }
    render_page(
        Page {
            native_query: crate::login_http::form_query(attempt, staff.as_deref()),
            registration_available: signup.is_some_and(|Extension(signup)| signup.0),
            recovery_notice: if rejected {
                String::new()
            } else {
                crate::login_http::take_recovery_notice(&session, language).await?
            },
            step_up: step_up.is_some(),
            passkeys_enabled: staff.is_none()
                && step_up.is_none()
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
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    challenge: &str,
    auth: Authenticated,
    delivery: Delivery<'_>,
) -> Result<Response, StatusCode> {
    let (rotation, data) =
        session::finish_mfa_in(session, &mut tx, auth.account, challenge, &auth.grant)
            .await
            .map_err(unavailable)?;
    let target = if delivery.staff {
        data["identity.staff_return"].as_str().map(str::to_owned)
    } else {
        let (target, key) = crate::login_http::mfa_return(&data);
        if let Some(key) = key {
            rotation
                .remove_data(&mut tx, key)
                .await
                .map_err(unavailable)?;
        }
        if let Some(target) = target
            .as_deref()
            .filter(|target| data["mfa_native_return"].as_str() == Some(*target))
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
        target
    };
    let mut response = if delivery.staff {
        staff_host::login_destination(target.as_deref())
    } else {
        crate::login_http::login_destination(language, target.clone())
    };
    let receipt = Receipt {
        session: rotation.token().to_owned(),
        device: auth.trusted,
        target,
    };
    set_device_cookie(&mut response, receipt.device.as_deref())?;
    context
        .mfa
        .save_completion(&mut tx, auth.account, &delivery, &receipt)
        .await
        .map_err(unavailable)?;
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
    tx.commit().await.map_err(unavailable)?;
    session::apply_rotation(session, rotation).await;
    response
        .extensions_mut()
        .insert(crate::sessions_http::LoginRecorded);
    Ok(response)
}
fn set_device_cookie(response: &mut Response, device: Option<&str>) -> Result<(), StatusCode> {
    if let Some(device) = device {
        let value = HeaderValue::from_str(&format!(
            "{TRUSTED}={device}; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age=2592000"
        ))
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    Ok(())
}

async fn redeliver(
    context: &Context,
    language: Language,
    session: &BrowserSession,
    challenge: &str,
    delivery: &Delivery<'_>,
) -> Result<Option<Response>, StatusCode> {
    let browser_hash = session
        .identity_hash()
        .await
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let Some(receipt) = context
        .mfa
        .replay_completion(challenge, &browser_hash, delivery)
        .await
        .map_err(unavailable)?
    else {
        return Ok(None);
    };
    let mut response = if delivery.staff {
        staff_host::login_destination(receipt.target.as_deref())
    } else {
        let target = receipt.target.filter(|target| {
            if oteryn_payments::coin::is_checkout_return(target) {
                oteryn_payments::coin::CoinSettings::from_lookup(|key| std::env::var(key).ok())
                    .enabled
            } else {
                crate::login_http::accepted_return(target)
            }
        });
        crate::login_http::login_destination(language, target)
    };
    set_device_cookie(&mut response, receipt.device.as_deref())?;
    response.headers_mut().append(
        header::SET_COOKIE,
        session::authentication_cookie(&receipt.session).map_err(unavailable)?,
    );
    response
        .extensions_mut()
        .insert(crate::sessions_http::LoginRecorded);
    Ok(Some(response))
}

type LoginRequest = (
    Option<Extension<RateLimiter>>,
    Option<Extension<ConnectInfo<SocketAddr>>>,
    HeaderMap,
    OriginalUri,
    Option<Extension<FeatureFlags>>,
);
async fn login(
    State(context): State<Context>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    (supplied, peer, headers, uri, flags): LoginRequest,
    (turnstile, admitted): AdmittedTurnstileForm,
    (staff, signup): LoginSurface,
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
            (staff, signup),
        )
        .await;
    }
    let attempt = LoginAttempt::parse(&uri.0, staff.is_some())?;
    let retry = format!(
        "/login{}",
        crate::login_http::form_query(attempt, staff.as_deref())
    );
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
    let step_up = native.as_ref().and_then(|attempt| attempt.step_up);
    let native_target = native.map(|attempt| attempt.target);
    let current = session.account_id().await;
    if current.is_some() && current != step_up {
        record_password_submission(&pool, source, None).await?;
        if let Some(staff) = &staff {
            return Ok(staff_host::login_destination(staff.destination()));
        }
        if step_up.is_some() {
            return Err(StatusCode::BAD_REQUEST);
        }
        return crate::login_http::signed_in_return(language, &session, native_target).await;
    }
    let Some(Form(input)) = form.ok().filter(|Form(input)| input.valid()) else {
        record_password_submission(&pool, source, None).await?;
        return refusal(language, &session, &retry).await;
    };
    let email = oteryn_identity::accounts::normalize_email(&input.email);
    keys.email = Some(email.clone());
    if let Err(error) = limiter.check(NamedPolicy::IdentityLogin, &[keys]).await {
        record_password_submission(&pool, source, None).await?;
        return Ok(error.response(language, false));
    }
    let challenge = context.mfa.begin_login(&input).await;
    match &challenge {
        Ok(None) if step_up.is_some() => {
            crate::login_http::record_failure(&pool).await;
            record_password_submission(&pool, source, Some(&email)).await?;
        }
        Ok(None) => {}
        _ => record_password_submission(&pool, source, None).await?,
    }
    if let Some(challenge) = challenge
        .map_err(unavailable)?
        .filter(|challenge| step_up.is_none_or(|account| challenge.account == account))
    {
        let mut data = serde_json::Map::new();
        if let Some(staff) = &staff {
            if let Some(target) = staff.destination() {
                data.insert("identity.staff_return".into(), target.into());
            }
        } else {
            let (target, key) = match native_target {
                Some(target) => {
                    data.insert("mfa_native_return".into(), target.clone().into());
                    (Some(target), None)
                }
                None => crate::login_http::pending_return(&session)
                    .await
                    .map_err(unavailable)?,
            };
            data.insert(CHALLENGE_RETURN_KEY.into(), target.into());
            if let Some(key) = key {
                data.insert("mfa_return_source".into(), key.into());
            }
        }
        if let Some(code) = session.get(REFERRAL).await.map_err(unavailable)? {
            data.insert("referral.code".into(), code.into());
        }
        data.insert("mfa_pending".into(), challenge.token.clone().into());
        let device = (step_up.is_none())
            .then(|| device_cookie(&headers))
            .flatten();
        let binding = session.mfa_delivery_binding().await;
        let delivery = device
            .as_deref()
            .zip(binding.as_ref())
            .map(|(device, (source, _))| Delivery {
                source,
                factor: Factor::Device(device),
                staff: staff.is_some(),
            });
        if let (Some(delivery), Some((_, true))) = (&delivery, &binding)
            && let Some(response) =
                redeliver(&context, language, &session, &challenge.token, delivery).await?
        {
            return Ok(response);
        }
        session::rotate_for_mfa(&session, data, step_up)
            .await
            .map_err(unavailable)?;
        if let Some(delivery) = delivery
            && let Factor::Device(device) = delivery.factor
        {
            let mut tx = pool.begin().await.map_err(unavailable)?;
            if let Some(auth) = context
                .mfa
                .trust_in(&mut tx, &challenge.token, device)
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
                    delivery,
                )
                .await;
            }
            tx.commit().await.map_err(unavailable)?;
        }
        return Ok(redirect(language, CHALLENGE_PATH));
    }
    if step_up.is_some() {
        return refusal(language, &session, &retry).await;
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
        if let Some(staff) = &staff {
            return Ok(staff_host::login_destination(staff.destination()));
        }
        return crate::login_http::complete_return(language, &session, native_target).await;
    }
    refusal(language, &session, &retry).await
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
    let (source, restarting) = session
        .mfa_delivery_binding()
        .await
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let delivery = Delivery {
        source: &source,
        factor: Factor::Code(&input.code),
        staff: staff.is_some(),
    };
    if restarting
        && let Some(response) = redeliver(&context, language, &session, &token, &delivery).await?
    {
        return Ok(response);
    }
    let pool = context.mfa.pool();
    let mut tx = pool.begin().await.map_err(unavailable)?;
    if let Some(auth) = context
        .mfa
        .complete_in(
            &mut tx,
            &token,
            &input.code,
            input.remember.as_deref() == Some("yes"),
        )
        .await
        .map_err(unavailable)?
    {
        return establish(&context, language, &session, tx, &token, auth, delivery).await;
    }
    tx.commit().await.map_err(unavailable)?;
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
    // SMTP must be configured before creating a fallback code; no browser response contains it.
    let host = std::env::var("OTERYN_SMTP_HOST").map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let from = std::env::var("OTERYN_MAIL_FROM").map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let Some(deadline) = session.usable_until().await.map_err(unavailable)? else {
        return Err(StatusCode::CONFLICT);
    };
    let Some((to, code)) = context
        .mfa
        .email_code_until(&token, Some(deadline))
        .await
        .map_err(unavailable)?
    else {
        return Ok(redirect(language, CHALLENGE_PATH));
    };
    let text = Page::new(language, "", false);
    let subject = text.text("mfa-email-subject");
    let body = format!("{}\n\n{code}", text.text("mfa-email-body"));
    send_email(&host, &from, &to, subject, body).await?;
    context
        .mfa
        .email_delivered(&token, &code)
        .await
        .map_err(unavailable)?;
    Ok(redirect(language, CHALLENGE_PATH))
}

pub(crate) async fn send_email(
    host: &str,
    from: &str,
    to: &str,
    subject: String,
    body: String,
) -> Result<(), StatusCode> {
    use lettre::AsyncTransport;
    let smtp = oteryn_notify::smtp::transport(
        host,
        std::env::var("OTERYN_SMTP_USERNAME").map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
        std::env::var("OTERYN_SMTP_PASSWORD").map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
    )
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let message = lettre::Message::builder()
        .from(from.parse().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?)
        .to(to.parse().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?)
        .subject(subject)
        .body(body)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    smtp.send(message)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(())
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
        .confirm(
            oteryn_identity::mutation_actor::MutationActor::browser(
                id,
                session
                    .csrf_token()
                    .await
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
            ),
            &input.password,
            &input.code,
        )
        .await
        .map_err(unavailable)?
    {
        // Confirmation already revoked the session in the transaction. The
        // one-time recovery codes must reach the browser without a second write.
        let mut response = oteryn_web::render(&Page {
            codes,
            ..Page::new(language, "codes", staff.is_some())
        });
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

#[cfg(test)]
#[path = "mfa_http_delivery_tests.rs"]
mod delivery_tests;
