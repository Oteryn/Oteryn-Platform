//! Binary composition adapter: keeps identity independent of the web crate.
use crate::{
    coin_purchases::CheckoutAvailability,
    staff_host::{self, SharedStaffHost, StaffHost},
};
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
    routing::post,
};
use fluent_bundle::{FluentBundle, FluentResource};
use oteryn_identity::{
    abuse::turnstile::{Rejection, Verifier, Widget},
    login::{self, Credentials},
};
use oteryn_web::{
    CspNonce, Language,
    chrome::{ReportReturn, TurnstileCsp},
    ratelimit::{Denial, Keys, NamedPolicy, RateLimiter},
    register::SignupAvailable,
    session::{self, BrowserSession, PrivilegeChange, SessionKey, SessionLayer},
};
use sqlx::PgPool;
use std::net::{IpAddr, SocketAddr};

pub fn configured_router(pool: PgPool) -> Router {
    let enabled = login::enabled();
    let mut sessions = SessionLayer::new(pool.clone());
    sessions.csrf.trusted_origins = oteryn_notify::smtp::configured_public_origin()
        .into_iter()
        .collect();
    if let Ok(host) = std::env::var("OTERYN_ADMIN_HOST")
        && !staff_host::shares_configured_public_host(&host)
    {
        let origin = oteryn_admin::web::PanelConfig {
            admin_panel: true,
            host,
        }
        .csrf_origin();
        if !origin.is_empty() {
            sessions.csrf.trusted_origins.push(origin);
        }
    }
    router(pool, enabled, sessions)
}
pub(crate) fn router(pool: PgPool, enabled: bool, sessions: SessionLayer) -> Router {
    let limiter = RateLimiter::new(pool.clone());
    // Existing sessions must be able to sign out across sign-in flag changes.
    let mut routes = Router::new()
        .route("/logout", post(logout))
        .route("/pl/logout", post(logout))
        .route("/en/logout", post(logout));
    if enabled {
        routes = routes
            .route("/login", oteryn_web::html::get(show).post(submit))
            .route("/pl/login", oteryn_web::html::get(show).post(submit))
            .route("/en/login", oteryn_web::html::get(show).post(submit));
    }
    let routes = routes
        .layer(Extension(LoginAvailability(enabled)))
        .route_layer(axum::middleware::from_fn_with_state(
            pool.clone(),
            turnstile_submission,
        ))
        .route_layer(axum::middleware::from_fn_with_state(
            sessions,
            session::middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            limiter,
            oteryn_web::ratelimit::supply,
        ))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(16 * 1024))
        .with_state(pool);
    oteryn_web::ratelimit::finish_routes(routes)
}
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RecoveryLinks {
    pub password: bool,
    pub email: bool,
    pub key: bool,
}

impl RecoveryLinks {
    pub(crate) fn for_login(
        configured: Option<Extension<Self>>,
        flags: Option<&oteryn_identity::recovery_key::FeatureFlags>,
        staff: bool,
    ) -> Self {
        let mut links = configured.map(|Extension(links)| links).unwrap_or_default();
        links.email &= !staff;
        links.key = crate::mfa_http::recovery_enabled(flags);
        links
    }
}

#[derive(Template)]
#[template(
    path = "identity/login.html",
    config = "../../templates/account/login/askama.toml"
)]
struct LoginPage {
    lang: &'static str,
    language: Language,
    staff: bool,
    registration_available: bool,
    csrf: String,
    failed: bool,
    passkeys_enabled: bool,
    native_query: String,
    report_query: String,
    recovery_links: RecoveryLinks,
    recovery_notice: String,
    turnstile: Widget,
}
impl LoginPage {
    fn title(&self) -> String {
        if self.staff {
            staff_host::title(self.language)
        } else {
            self.text("shell-login")
        }
    }

    fn text(&self, key: &str) -> String {
        if !key.starts_with("login-") && key != "logout-submit" {
            return self.language.text(key);
        }
        let source = if self.language == Language::En {
            include_str!("../../../templates/account/login/en.ftl")
        } else {
            include_str!("../../../templates/account/login/pl.ftl")
        };
        let resource = match FluentResource::try_new(source.to_owned()) {
            Ok(r) => r,
            Err(_) => return String::new(),
        };
        let Ok(locale) = self.lang.parse::<unic_langid::LanguageIdentifier>() else {
            return String::new();
        };
        let mut bundle = FluentBundle::new(vec![locale]);
        if bundle.add_resource(resource).is_err() {
            return String::new();
        }
        let Some(pattern) = bundle.get_message(key).and_then(|m| m.value()) else {
            return String::new();
        };
        bundle
            .format_pattern(pattern, None, &mut Vec::new())
            .into_owned()
    }
}
async fn page(
    (language, session): (Language, &BrowserSession),
    failed: bool,
    passkeys_enabled: bool,
    recovery_links: RecoveryLinks,
    turnstile: Widget,
    (form_query, report_query): (String, String),
    (staff, signup): LoginSurface,
) -> Result<Response, StatusCode> {
    let page = LoginPage {
        lang: language.code(),
        language,
        staff: staff.is_some(),
        registration_available: signup.is_some_and(|Extension(signup)| signup.0),
        csrf: session
            .csrf_token()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
        failed,
        passkeys_enabled,
        native_query: form_query,
        report_query,
        recovery_links,
        recovery_notice: if turnstile.error.is_empty() {
            take_recovery_notice(session, language).await?
        } else {
            String::new()
        },
        turnstile,
    };
    let mut response = oteryn_web::render(&page);
    TurnstileCsp::mark(&mut response, &page.turnstile);
    if !page.turnstile.error.is_empty() && response.status() == StatusCode::OK {
        *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
    }
    Ok(response)
}
pub(crate) async fn take_recovery_notice(
    session: &BrowserSession,
    language: Language,
) -> Result<String, StatusCode> {
    // Written by the recovery route's browser-session adapter.
    const KEY: SessionKey<String> = SessionKey::new("identity.recovery_key_flash");
    let notice = session
        .get(KEY)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if notice.as_deref() != Some("recovered") {
        return Ok(String::new());
    }
    session
        .set(KEY, &String::new())
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(oteryn_identity::recovery_key_http::confirmation_notice(
        language.code(),
    ))
}
pub(crate) type RecoverySurface = (
    Option<Extension<RecoveryLinks>>,
    Option<Extension<oteryn_identity::recovery_key::FeatureFlags>>,
);

async fn show(
    (Extension(language), Extension(session)): LoginBrowser,
    (uri, checkout): (Uri, CheckoutAvailability),
    (headers, shared, report): (
        HeaderMap,
        Option<Extension<SharedStaffHost>>,
        Option<Extension<ReportReturn>>,
    ),
    Extension(nonce): Extension<CspNonce>,
    verifier: Option<Extension<Verifier>>,
    (links, flags): RecoverySurface,
    (staff, signup): LoginSurface,
) -> Result<Response, StatusCode> {
    let attempt = LoginAttempt::parse(&uri, staff.is_some())?;
    let report = report.as_deref().filter(|_| staff.is_none());
    let target = attempt
        .target(&session)
        .await?
        .or_else(|| report.map(|report| report.path().to_owned()));
    if session.account_id().await.is_some() {
        if let Some(staff) = &staff {
            return Ok(staff_host::login_destination(staff.destination()));
        }
        return signed_in_return(language, &session, target, checkout).await;
    }
    if staff.is_none() {
        remember_character_create(language, &session, &uri).await?;
    }
    if staff.is_none() && target.is_none() {
        remember_staff_return(&session, &uri, shared.is_some()).await?;
    }
    session
        .csrf_token()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let failed = session
        .get(LOGIN_FAILED)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .unwrap_or(false);
    if failed {
        session
            .set(LOGIN_FAILED, &false)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    }
    page(
        (language, &session),
        failed,
        staff.is_none() && crate::passkeys_http::sign_in_available(&uri, &headers),
        RecoveryLinks::for_login(links, flags.as_deref(), staff.is_some()),
        Widget::new(verifier.as_deref(), Some(&nonce.0), false, language.code()),
        (form_query(attempt, staff.as_deref()), report_query(report)),
        (staff, signup),
    )
    .await
}
pub(crate) type LoginSurface = (
    Option<Extension<StaffHost>>,
    Option<Extension<SignupAvailable>>,
);

type LoginBrowser = (Extension<Language>, Extension<BrowserSession>);

pub(crate) type TurnstileForm = (
    Extension<CspNonce>,
    Option<Extension<Verifier>>,
    Option<Extension<Rejection>>,
);

pub(crate) type AdmittedTurnstileForm = (TurnstileForm, Option<Extension<TurnstileAdmission>>);

#[derive(Clone, Copy)]
pub(crate) struct TurnstileAdmission;

type PasswordRequest = (
    Extension<RateLimiter>,
    Option<Extension<ConnectInfo<SocketAddr>>>,
    HeaderMap,
    Uri,
    Option<Extension<ReportReturn>>,
);

async fn submit(
    (State(pool), checkout): (State<PgPool>, CheckoutAvailability),
    (Extension(language), Extension(session)): LoginBrowser,
    (Extension(limiter), peer, headers, uri, report): PasswordRequest,
    ((Extension(nonce), verifier, rejection), admitted): AdmittedTurnstileForm,
    (links, flags): RecoverySurface,
    (staff, signup): LoginSurface,
    form: Result<Form<Credentials>, axum::extract::rejection::FormRejection>,
) -> Result<Response, StatusCode> {
    let attempt = LoginAttempt::parse(&uri, staff.is_some())?;
    let report = report.as_deref().filter(|_| staff.is_none());
    let query = format!(
        "{}{}",
        form_query(attempt, staff.as_deref()),
        report_query(report)
    );
    if rejection.is_some() {
        attempt.target(&session).await?;
        return page(
            (language, &session),
            false,
            staff.is_none() && crate::passkeys_http::sign_in_available(&uri, &headers),
            RecoveryLinks::for_login(links, flags.as_deref(), staff.is_some()),
            Widget::new(verifier.as_deref(), Some(&nonce.0), true, language.code()),
            (form_query(attempt, staff.as_deref()), report_query(report)),
            (staff, signup),
        )
        .await;
    }
    let source = match submission_source(&limiter, peer, &headers) {
        Ok(ip) => ip,
        Err(e) => return Ok(e.response(language, false)),
    };
    let mut keys = Keys::source(source);
    if admitted.is_none()
        && let Err(e) = limiter
            .check(NamedPolicy::IdentityLoginSource, &[keys.clone()])
            .await
    {
        record_password_submission(&pool, source, None).await?;
        return Ok(e.response(language, false));
    }
    let target = attempt
        .target(&session)
        .await?
        .or_else(|| report.map(|report| report.path().to_owned()));
    let Some(Form(input)) = form.ok().filter(|Form(input)| input.valid()) else {
        record_password_submission(&pool, source, None).await?;
        return refuse(language, &session, &query).await;
    };
    keys.email = Some(oteryn_identity::accounts::normalize_email(&input.email));
    if session.account_id().await.is_some() {
        record_password_submission(&pool, source, None).await?;
        if let Some(staff) = &staff {
            return Ok(staff_host::login_destination(staff.destination()));
        }
        return signed_in_return(language, &session, target, checkout).await;
    }
    let charge = match limiter.reserve_login(&keys).await {
        Ok(charge) => charge,
        Err(error) => {
            record_password_submission(&pool, source, None).await?;
            return Ok(error.response(language, false));
        }
    };
    let email = input.email.clone();
    let account = match login::authenticate_authorized(&pool, input).await {
        Ok(account) => account,
        Err(error) => {
            limiter.release_unanswered_login(charge, &error).await;
            record_password_submission(&pool, source, None).await?;
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
    };
    let refused = account.is_none().then_some(email.as_str());
    let recorded = record_password_submission(&pool, source, refused).await;
    if let Some(proof) = account {
        if let Err(error) = limiter.accept_login_password(charge).await {
            return Ok(error.response(language, false));
        }
        recorded?;
        establish(
            &pool,
            language,
            &session,
            proof,
            staff.as_deref(),
            (target, checkout, report),
        )
        .await
    } else {
        recorded?;
        record_failure(&pool).await;
        refuse(language, &session, &query).await
    }
}

/// Runs inside the browser CSRF layers, before the password or recovery handler.
pub(crate) async fn turnstile_submission(
    State(pool): State<PgPool>,
    mut request: Request,
    next: Next,
) -> Response {
    let login = matches!(
        request.uri().path(),
        "/login" | "/pl/login" | "/en/login" | "/mfa/login" | "/pl/mfa/login" | "/en/mfa/login"
    );
    let forgot = matches!(
        request.uri().path(),
        "/forgot-password" | "/pl/forgot-password" | "/en/forgot-password"
    );
    if request.method() == Method::POST
        && (login || forgot)
        && let Some(verifier) = request.extensions().get::<Verifier>().cloned()
    {
        let Some(limiter) = request.extensions().get::<RateLimiter>() else {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        };
        let peer = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .copied()
            .map(Extension);
        let source = match submission_source(limiter, peer, request.headers()) {
            Ok(ip) => ip,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        };
        let policy = if login {
            NamedPolicy::IdentityLoginSource
        } else {
            NamedPolicy::IdentityPasswordRecoverySource
        };
        if let Err(error) = limiter.check(policy, &[Keys::source(source)]).await {
            if login && let Err(status) = record_password_submission(&pool, source, None).await {
                return status.into_response();
            }
            let language = request
                .extensions()
                .get::<Language>()
                .copied()
                .unwrap_or_else(|| {
                    if request.uri().path().starts_with("/en/") {
                        Language::En
                    } else {
                        Language::Pl
                    }
                });
            return error.response(language, false);
        }
        request.extensions_mut().insert(TurnstileAdmission);
        match verifier.verify_submission(&mut request, source).await {
            Ok(()) => {}
            Err(Rejection::Invalid) => {
                request.extensions_mut().insert(Rejection::Invalid);
            }
            Err(Rejection::Unavailable) if login => {
                tracing::warn!(
                    "Turnstile verification unavailable; using existing login rate limits"
                );
            }
            Err(Rejection::Unavailable) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }
    next.run(request).await
}

pub(crate) fn submission_source(
    limiter: &RateLimiter,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: &HeaderMap,
) -> Result<IpAddr, Denial> {
    let Some(Extension(ConnectInfo(peer))) = peer else {
        return Err(Denial::Unavailable);
    };
    limiter.trusted_proxies.client_ip(peer, headers)
}

/// Every password submission counts for its source. A credential refusal also
/// counts for the identity. The shared recorder is a no-op with the flag off.
pub(crate) async fn record_password_submission(
    pool: &PgPool,
    source: IpAddr,
    refused_email: Option<&str>,
) -> Result<(), StatusCode> {
    oteryn_gameauth::oauth::challenge::record_sign_in(
        pool,
        refused_email.unwrap_or_default(),
        source,
        refused_email.is_some(),
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

/// Count credential refusals without storing any account or network identifiers.
pub(crate) async fn record_failure(pool: &PgPool) {
    let increment = sqlx::query(
        "INSERT INTO dashboard_login_failures (day, failures)
         VALUES ((statement_timestamp() AT TIME ZONE 'UTC')::date, 1)
         ON CONFLICT (day) DO UPDATE SET failures=dashboard_login_failures.failures+1",
    )
    .execute(pool);
    match tokio::time::timeout(std::time::Duration::from_millis(250), increment).await {
        Ok(Ok(_)) => (),
        Ok(Err(error)) => tracing::warn!(%error, "sign-in statistics unavailable"),
        Err(_) => tracing::warn!("sign-in statistics write timed out"),
    }
}

/// The proof remains immutable while credential mutations may commit before rotation;
/// the sign-in rechecks it under the account lock.
async fn establish(
    pool: &PgPool,
    language: Language,
    session: &BrowserSession,
    proof: login::Authorization,
    staff: Option<&StaffHost>,
    (target, checkout, report): (Option<String>, CheckoutAvailability, Option<&ReportReturn>),
) -> Result<Response, StatusCode> {
    let data = serde_json::Map::from_iter([(LOGIN_FAILED.name().to_owned(), false.into())]);
    let returns = staff.is_none().then_some((target, checkout));
    let signed_in = sign_in(
        pool,
        session,
        PasswordProof::Account(&proof),
        &data,
        returns,
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let SignIn::Completed(target) = signed_in else {
        session
            .retire_with(LOGIN_FAILED, true)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        return Ok(redirect(&format!(
            "/{}/login{}{}",
            language.code(),
            form_query(LoginAttempt::default(), staff),
            report_query(report)
        )));
    };
    Ok(recorded_response(match staff {
        Some(staff) => staff_host::login_destination(staff.destination()),
        None => login_destination(language, target),
    }))
}

/// The sign-in record committed with the session, so the observer adds none.
pub(super) fn recorded_response(mut response: Response) -> Response {
    response
        .extensions_mut()
        .insert(crate::sessions_http::LoginRecorded);
    response
}

/// The password check that a sign-in repeats under the account lock.
#[derive(Clone, Copy)]
pub(super) enum PasswordProof<'a> {
    Account(&'a login::Authorization),
    MfaAware(&'a oteryn_identity::mfa::SessionAuthorization),
}

impl PasswordProof<'_> {
    fn subject(self) -> (uuid::Uuid, i64) {
        match self {
            Self::Account(proof) => (proof.account, proof.generation),
            Self::MfaAware(proof) => (proof.account, proof.generation()),
        }
    }

    async fn current_in(self, connection: &mut sqlx::PgConnection) -> Result<bool, sqlx::Error> {
        match self {
            Self::Account(proof) => proof.current(connection).await,
            Self::MfaAware(proof) => proof.password_current_in(connection).await,
        }
    }
}

pub(super) enum SignIn {
    /// Session, sign-in record and consumed destination are durable.
    Completed(Option<String>),
    /// The account changed since the password check; nobody was signed in. A
    /// fresh guest session may already be stored, so the caller retires it.
    Stale,
}

/// Where a public sign-in continues. A staff sign-in keeps its stored slots.
pub(super) type Returns = Option<(Option<String>, CheckoutAvailability)>;

/// Issue the session of a verified password. One transaction rotates the guest
/// session, rechecks the proof under the account lock, consumes the stored
/// destination and writes the sign-in record: a failure of any part signs
/// nobody in. A lost connection repeats it once.
pub(super) async fn sign_in(
    pool: &PgPool,
    session: &BrowserSession,
    proof: PasswordProof<'_>,
    data: &serde_json::Map<String, serde_json::Value>,
    returns: Returns,
) -> Result<SignIn, sqlx::Error> {
    match try_sign_in(pool, session, proof, data, returns.clone()).await {
        Err(error) if oteryn_db::reconnected(pool, &error).await => {
            try_sign_in(pool, session, proof, data, returns).await
        }
        result => result,
    }
}

async fn try_sign_in(
    pool: &PgPool,
    session: &BrowserSession,
    proof: PasswordProof<'_>,
    data: &serde_json::Map<String, serde_json::Value>,
    returns: Returns,
) -> Result<SignIn, sqlx::Error> {
    let (account, generation) = proof.subject();
    let (mut tx, rotation) = match session::begin_sign_in(session, account, generation, data).await
    {
        Err(sqlx::Error::RowNotFound) => {
            // Verification may delete the guest session that CSRF admitted.
            // ResetAnonymous starts fresh only when the old guest was deleted.
            // A surviving rotated or expired row fails that check.
            session::rotate(session, PrivilegeChange::ResetAnonymous).await?;
            session::begin_sign_in(session, account, generation, data).await?
        }
        started => started?,
    };
    // The transaction holds the account row, so the answer stays true until it ends.
    if !proof.current_in(&mut tx).await? {
        tx.rollback().await?;
        return Ok(SignIn::Stale);
    }
    let hash = rotation.identity_hash();
    let target = match returns {
        Some((target, checkout)) => selected_return(&mut tx, &hash, target, checkout).await?,
        None => None,
    };
    oteryn_identity::sessions::Sessions { pool: pool.clone() }
        .record_login_in(&mut tx, &oteryn_identity::sessions::Actor { account, hash })
        .await
        .map_err(|error| match error.downcast::<sqlx::Error>() {
            Ok(error) => *error,
            Err(_) => sqlx::Error::Protocol("sign-in record refused".into()),
        })?;
    if let Err(error) = tx.commit().await {
        // The commit may have succeeded without an answer. Its session is then
        // the one to deliver; otherwise the caller may repeat the sign-in.
        if !oteryn_db::reconnected(pool, &error).await || !rotation.committed(pool).await? {
            return Err(error);
        }
    }
    session::apply_rotation(session, rotation).await;
    Ok(SignIn::Completed(target))
}
#[derive(Clone, Copy)]
struct LoginAvailability(bool);

async fn logout(
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    Extension(login): Extension<LoginAvailability>,
    staff: Option<Extension<StaffHost>>,
) -> Result<Response, StatusCode> {
    let authenticated = session.account_id().await.is_some();
    if authenticated {
        match session::rotate(&session, PrivilegeChange::LogoutUnlessRotated).await {
            Ok(()) => (),
            Err(sqlx::Error::RowNotFound) => {
                let message = match language {
                    Language::En => {
                        "Your session changed. Reload the page with the sign-out form and try again."
                    }
                    Language::Pl => {
                        "Sesja się zmieniła. Odśwież stronę z formularzem wylogowania i spróbuj ponownie."
                    }
                };
                return Ok((StatusCode::CONFLICT, message).into_response());
            }
            Err(_) => return Err(StatusCode::SERVICE_UNAVAILABLE),
        }
    }
    if login.0 && (!authenticated || staff.is_some()) {
        return Ok(redirect(&format!("/{}/login", language.code())));
    }
    Ok(redirect(&format!("/{}/", language.code())))
}

#[cfg(test)]
pub(crate) fn test_login_router(pool: PgPool) -> Router {
    router(pool.clone(), true, SessionLayer::new(pool))
}

#[cfg(test)]
#[path = "login_http_tests.rs"]
pub(super) mod tests;

const LOGIN_FAILED: SessionKey<bool> = SessionKey::new("login_failed");
const RETURN: SessionKey<Option<String>> = SessionKey::new(login::RETURN_KEY);
const NATIVE_RETURN: SessionKey<Option<String>> = SessionKey::new(login::NATIVE_RETURN_KEY);

/// Consume the first eligible fallback for a plain sign-in.
async fn take_return(
    connection: &mut sqlx::PgConnection,
    session_hash: &[u8],
    checkout: CheckoutAvailability,
) -> Result<Option<String>, sqlx::Error> {
    if let Some(target) = session::take_data(&mut *connection, session_hash, RETURN)
        .await?
        .flatten()
        .filter(|t| accepted_return(t, checkout))
    {
        return Ok(Some(target));
    }
    Ok(session::take_data(connection, session_hash, NATIVE_RETURN)
        .await?
        .flatten()
        .filter(|t| login::authorize_return(t)))
}
/// A saved checkout page is a return only where this instance serves checkout.
fn accepted_return(target: &str, checkout: CheckoutAvailability) -> bool {
    login::authorize_return(target)
        || oteryn_admin::web::admin_return_path(target).is_some()
        || checkout_return(target, checkout)
        || create_return(target)
        || login::weekly_report_return(target)
}

pub(crate) fn report_query(report: Option<&ReportReturn>) -> String {
    report.map(ReportReturn::query).unwrap_or_default()
}

/// A public host that also serves the staff panel keeps a validated admin
/// destination across sign-in; other values fall back to the default page.
pub(crate) async fn remember_staff_return(
    session: &BrowserSession,
    uri: &Uri,
    shared: bool,
) -> Result<(), StatusCode> {
    #[derive(serde::Deserialize)]
    struct StaffReturn {
        next: String,
    }

    if shared
        && let Some(Ok(query)) = uri.query().map(serde_urlencoded::from_str::<StaffReturn>)
        && let Some(target) = oteryn_admin::web::admin_return_path(&query.next)
        && session.account_id().await.is_none()
    {
        session
            .set(RETURN, &Some(target.to_owned()))
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    }
    Ok(())
}

pub(crate) async fn remember_character_create(
    language: Language,
    session: &BrowserSession,
    uri: &Uri,
) -> Result<(), StatusCode> {
    if uri.query() == Some(oteryn_characters::create_web::LOGIN_CONTINUATION) {
        let target = format!("/{}/account/characters/new", language.code());
        if create_return(&target) {
            session
                .set(RETURN, &Some(target))
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        }
    }
    Ok(())
}

fn create_return(target: &str) -> bool {
    matches!(
        target,
        "/en/account/characters/new" | "/pl/account/characters/new"
    ) && oteryn_characters::create_web::Settings::configured().exchange_ready()
}

fn checkout_return(target: &str, checkout: CheckoutAvailability) -> bool {
    checkout.0 && oteryn_payments::coin::is_checkout_return(target)
}

pub(crate) async fn pending_return(
    session: &BrowserSession,
    checkout: CheckoutAvailability,
) -> Result<(Option<String>, Option<&'static str>), sqlx::Error> {
    if let Some(target) = session
        .get(RETURN)
        .await?
        .flatten()
        .filter(|t| accepted_return(t, checkout))
    {
        return Ok((Some(target), Some(login::RETURN_KEY)));
    }
    let target = session
        .get(NATIVE_RETURN)
        .await?
        .flatten()
        .filter(|t| login::authorize_return(t));
    let key = target.as_ref().map(|_| login::NATIVE_RETURN_KEY);
    Ok((target, key))
}

pub(crate) fn mfa_return(
    data: &serde_json::Value,
    checkout: CheckoutAvailability,
) -> (Option<String>, Option<&'static str>) {
    if let Some(bound) = data.get("mfa_return") {
        let target = bound.as_str().filter(|target| {
            accepted_return(target, checkout) || login::report_return_section(target).is_some()
        });
        // A different tab may have replaced the fallback since the challenge started.
        let key = [login::RETURN_KEY, login::NATIVE_RETURN_KEY]
            .into_iter()
            .find(|key| {
                target.is_some()
                    && data["mfa_return_source"].as_str() == Some(*key)
                    && data[*key].as_str() == target
            });
        return (target.map(str::to_owned), key);
    }
    // Challenges started before the destination was bound use their original slots.
    if let Some(target) = data["mfa_native_return"]
        .as_str()
        .filter(|t| login::authorize_return(t))
    {
        return (Some(target.to_owned()), None);
    }
    for key in [login::RETURN_KEY, login::NATIVE_RETURN_KEY] {
        if let Some(target) = data[key].as_str().filter(|target| {
            login::authorize_return(target)
                || (key == login::RETURN_KEY && accepted_return(target, checkout))
        }) {
            return (Some(target.to_owned()), Some(key));
        }
    }
    (None, None)
}
/// A selector issued by a validated native OAuth request and scoped to its browser.
#[derive(Clone, Copy, Default, serde::Deserialize)]
pub(crate) struct LoginAttempt {
    native_login: Option<uuid::Uuid>,
}

impl LoginAttempt {
    pub(crate) fn parse(uri: &Uri, staff: bool) -> Result<Self, StatusCode> {
        if staff {
            return Ok(Self::default());
        }
        serde_urlencoded::from_str(uri.query().unwrap_or_default())
            .map_err(|_| StatusCode::BAD_REQUEST)
    }

    pub(crate) async fn target(
        self,
        session: &BrowserSession,
    ) -> Result<Option<String>, StatusCode> {
        match self.resolve(session).await? {
            Some(attempt) if attempt.step_up.is_some() => Err(StatusCode::SERVICE_UNAVAILABLE),
            attempt => Ok(attempt.map(|attempt| attempt.target)),
        }
    }

    pub(crate) async fn resolve(
        self,
        session: &BrowserSession,
    ) -> Result<Option<session::NativeLogin>, StatusCode> {
        match self.native_login {
            Some(id) => session.checked_native_login(id).await.map(Some),
            None => Ok(None),
        }
    }

    pub(crate) fn query(self) -> String {
        self.native_login
            .map_or_else(String::new, |id| format!("?native_login={id}"))
    }
}

/// Resolve the native selection before considering a separate pending checkout.
async fn selected_return(
    connection: &mut sqlx::PgConnection,
    session_hash: &[u8],
    target: Option<String>,
    checkout: CheckoutAvailability,
) -> Result<Option<String>, sqlx::Error> {
    match target {
        Some(target) => {
            session::clear_native_login_return(connection, session_hash, &target).await?;
            Ok(Some(target))
        }
        None => take_return(connection, session_hash, checkout).await,
    }
}

/// [`selected_return`] for a sign-in that is already committed. A lost
/// connection repeats it once. If only the answer was lost, the destination is
/// already used up and the repeat continues with the next stored one, or none.
pub(crate) async fn committed_return(
    pool: &PgPool,
    session_hash: &[u8],
    target: Option<String>,
    checkout: CheckoutAvailability,
) -> Result<Option<String>, sqlx::Error> {
    match pooled_return(pool, session_hash, target.clone(), checkout).await {
        Err(error) if oteryn_db::reconnected(pool, &error).await => {
            pooled_return(pool, session_hash, target, checkout).await
        }
        selected => selected,
    }
}

async fn pooled_return(
    pool: &PgPool,
    session_hash: &[u8],
    target: Option<String>,
    checkout: CheckoutAvailability,
) -> Result<Option<String>, sqlx::Error> {
    let mut connection = pool.acquire().await?;
    selected_return(&mut connection, session_hash, target, checkout).await
}

pub(crate) async fn signed_in_return(
    language: Language,
    session: &BrowserSession,
    target: Option<String>,
    checkout: CheckoutAvailability,
) -> Result<Response, StatusCode> {
    let target = match target {
        Some(target) => Some(target),
        None => session
            .take_signed_in_return(oteryn_payments::coin::CHECKOUT_PATH)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            .filter(|target| checkout_return(target, checkout)),
    };
    Ok(login_destination(language, target))
}

pub(crate) fn form_query(attempt: LoginAttempt, staff: Option<&StaffHost>) -> String {
    staff.map_or_else(|| attempt.query(), StaffHost::login_query)
}

pub(crate) fn login_destination(language: Language, target: Option<String>) -> Response {
    redirect(&target.unwrap_or_else(|| format!("/{}/", language.code())))
}

// Laravel browser forms use a redirect and a generic flash error on refusal.
fn redirect(path: &str) -> Response {
    let mut response = Redirect::to(path).into_response();
    *response.status_mut() = StatusCode::FOUND;
    response
}
async fn refuse(
    language: Language,
    session: &BrowserSession,
    query: &str,
) -> Result<Response, StatusCode> {
    session
        .set(LOGIN_FAILED, &true)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(redirect(&format!("/{}/login{query}", language.code())))
}
