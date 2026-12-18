//! Verification, resend and pending signup email correction endpoints.
use crate::{
    AppState, Language,
    ratelimit::{ClientSource, Keys, NamedPolicy, RateLimiter},
    session::{BrowserSession, SessionKey, SupersededVerification},
};
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{State, rejection::FormRejection},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    routing::post,
};
use oteryn_identity::{
    AccountId,
    accounts::{address_available, claim_lock, normalize_email},
    consents::FeatureFlags,
    login, password, reset, verify,
};
use serde::Deserialize;
use sqlx::types::uuid::{Uuid, Variant};
/// Pending referral code set by the community referral link (anonymous browsers).
const REFERRAL: SessionKey<serde_json::Value> = SessionKey::new("referral.code");
const RETURN: SessionKey<serde_json::Value> = SessionKey::new(login::RETURN_KEY);
const CORRECTION_FEATURE: &str = "pending-signup-email-correction";

fn valid_return(target: &str) -> bool {
    if login::authorize_return(target) {
        return true;
    }
    // Match the checkout producer's path and canonical UUIDv7 requirement.
    let Some(order) = target.strip_prefix("/native-account/coin-checkout/") else {
        return false;
    };
    Uuid::parse_str(order).is_ok_and(|id| {
        id.get_version_num() == 7
            && id.get_variant() == Variant::RFC4122
            && id.hyphenated().to_string() == order
    })
}

/// Installed by the portal alongside its delivery admission check.
#[derive(Clone, Copy, Debug)]
pub struct DeliveryAvailable(pub bool);

#[derive(Clone, Copy)]
pub(crate) struct RecoveryActions {
    delivery: bool,
    correction: bool,
    /// Password sign-in, the destination of a native continuation link.
    login: bool,
}

impl<S: Sync> axum::extract::FromRequestParts<S> for RecoveryActions {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &S,
    ) -> Result<Self, Self::Rejection> {
        let delivery = parts
            .extensions
            .get::<DeliveryAvailable>()
            .is_none_or(|value| value.0);
        // Routers composed without the portal's availability decision keep links on.
        let login = parts
            .extensions
            .get::<login::BrowserLogin>()
            .is_none_or(|value| value.0);
        Ok(Self {
            delivery,
            correction: delivery && correction_enabled(parts.extensions.get::<FeatureFlags>()),
            login,
        })
    }
}
pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/verify-email",
            crate::html::get(verification).post(verification),
        )
        .route(
            "/pl/verify-email",
            crate::html::get(verification).post(verification),
        )
        .route(
            "/en/verify-email",
            crate::html::get(verification).post(verification),
        )
        .route(
            "/verify-email/resend",
            crate::html::get(resend_form).merge(post(resend)),
        )
        .route(
            "/pl/verify-email/resend",
            crate::html::get(resend_form).merge(post(resend)),
        )
        .route(
            "/en/verify-email/resend",
            crate::html::get(resend_form).merge(post(resend)),
        )
        .merge(
            Router::new()
                .route(
                    "/verify-email/correct",
                    crate::html::get(correction_form).post(correct),
                )
                .route(
                    "/pl/verify-email/correct",
                    crate::html::get(correction_form).post(correct),
                )
                .route(
                    "/en/verify-email/correct",
                    crate::html::get(correction_form).post(correct),
                )
                .route_layer(axum::middleware::from_fn(gate_correction)),
        )
}
#[derive(Clone, Deserialize)]
struct Token {
    token: Option<String>,
}
#[derive(Template)]
#[template(path = "account/verify.html")]
struct VerifyPage {
    lang: &'static str,
    language: Language,
    key: &'static str,
    authenticated: bool,
    recovery: RecoveryActions,
    native_query: String,
}
impl VerifyPage {
    fn text(&self, key: &str) -> String {
        self.language.text(key)
    }
    fn status_text(&self) -> String {
        if self.key == "verify-invalid" && !self.recovery.delivery {
            // The usual text asks for a new e-mail, which cannot be sent now.
            return self.text("verify-invalid-expired");
        }
        self.text(self.key)
    }

    fn delivery_unavailable(&self) -> String {
        self.text("verify-delivery-unavailable")
    }

    fn login_unavailable(&self) -> String {
        self.text("verify-login-unavailable")
    }

    fn correction_title(&self) -> &'static str {
        correction_title(self.language)
    }
}
pub(crate) async fn message(
    language: Language,
    session: &BrowserSession,
    key: &'static str,
    status: StatusCode,
    recovery: RecoveryActions,
) -> Response {
    render_message(
        language,
        key,
        status,
        session.account_id().await.is_some(),
        String::new(),
        recovery,
    )
}

fn render_message(
    language: Language,
    key: &'static str,
    status: StatusCode,
    authenticated: bool,
    native_query: String,
    recovery: RecoveryActions,
) -> Response {
    let page = VerifyPage {
        lang: language.code(),
        language,
        key,
        authenticated,
        recovery,
        native_query,
    };
    let mut response = crate::render(&page);
    *response.status_mut() = status;
    response
}
#[derive(Template)]
#[template(
    ext = "html",
    source = r#"{% extends "layout.html" %}
{% block title %}{{ title }}{% endblock %}
{% block content %}<h1>{{ title }}</h1>
<form method="post" action="/{{ chrome.lang }}/verify-email?token={{ token }}">
<input type="hidden" name="_csrf" value="{{ csrf }}">
{% if refused %}<p role="alert">{{ password_error }}</p>{% endif %}
<label>{{ password_label }} <input type="password" name="password" autocomplete="current-password" maxlength="1024" required></label>
<button class="op-button" type="submit">{{ confirm }}</button></form>{% endblock %}
{% block footer %}
<footer class="wrap foot-bottom">
  <nav class="foot-langs" aria-label="{{ chrome.text("thais-foot-language") }}">
    <a href="/{{ other }}/verify-email?token={{ token }}" lang="{{ other }}" hreflang="{{ other }}">{{ other_label }}</a>
  </nav>
</footer>
{% endblock %}"#
)]
struct Confirmation<'a> {
    chrome: oteryn_ui::Chrome,
    title: String,
    confirm: &'static str,
    password_label: &'static str,
    password_error: &'static str,
    refused: bool,
    other: &'static str,
    other_label: &'static str,
    token: &'a str,
    csrf: String,
}

#[derive(Deserialize)]
struct VerificationForm {
    password: String,
}

async fn verification(
    State(state): State<AppState>,
    Extension(limiter): Extension<crate::ratelimit::RateLimiter>,
    (Extension(language), chrome): (Extension<Language>, Option<Extension<oteryn_ui::Chrome>>),
    Extension(session): Extension<BrowserSession>,
    (Extension(query), superseded, recovery): (
        Extension<Token>,
        Option<Extension<SupersededVerification>>,
        RecoveryActions,
    ),
    peer: Option<Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    (method, headers, form): (
        axum::http::Method,
        axum::http::HeaderMap,
        Result<Form<VerificationForm>, FormRejection>,
    ),
) -> Result<Response, StatusCode> {
    let Some(Extension(axum::extract::ConnectInfo(peer))) = peer else {
        return Ok(crate::ratelimit::Denial::Unavailable.response(language, false));
    };
    let source = match limiter.trusted_proxies.client_ip(peer, &headers) {
        Ok(source) => source,
        Err(error) => return Ok(error.response(language, false)),
    };
    if let Err(error) = limiter
        .check(
            crate::ratelimit::NamedPolicy::IdentityVerificationSource,
            &[crate::ratelimit::Keys::source(source)],
        )
        .await
    {
        return Ok(error.response(language, false));
    }
    let token = query.token.as_deref().unwrap_or_default();
    let submitted = method == axum::http::Method::POST;
    let replace_legacy_session = submitted
        && session.account_id().await.is_some()
        && session
            .get(SessionKey::<String>::new(
                oteryn_identity::login::RETURN_KEY,
            ))
            .await
            .ok()
            .flatten()
            .is_some_and(|target| oteryn_identity::login::authorize_return(&target));
    let mut verified = None;
    if submitted
        && let Ok(Form(form)) = form
        && !form.password.is_empty()
        && form.password.len() <= 1024
        && token.len() == 64
        && token.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        // A valid link permits a password check. Share its budget across
        // browsers, locales and client addresses.
        let mut keys = Keys::source(source);
        keys.credential = Some(token.to_owned());
        if let Err(error) = limiter
            .check(NamedPolicy::IdentityVerificationPassword, &[keys])
            .await
        {
            return Ok(error.response(language, false));
        }
        verified = verify::consume(&state.db, token, &form.password)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    }
    let Some(id) = verified else {
        if !verify::available(&state.db, token)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        {
            return Ok(message(
                language,
                &session,
                "verify-invalid",
                StatusCode::UNPROCESSABLE_ENTITY,
                recovery,
            )
            .await);
        }
        if superseded.is_some() {
            return Ok(crate::session::session_changed(language == Language::En));
        }
        let (confirm, password_label, password_error, other, other_label) = match language {
            Language::En => (
                "Verify e-mail address",
                "Account password",
                "Enter the correct account password to continue.",
                "pl",
                "Polski",
            ),
            Language::Pl => (
                "Potwierdź adres e-mail",
                "Hasło do konta",
                "Wpisz poprawne hasło do konta, aby kontynuować.",
                "en",
                "English",
            ),
        };
        let lang = language.code();
        let mut chrome = chrome.map_or_else(
            || {
                oteryn_ui::Registry::default().chrome(
                    lang,
                    "/verify-email",
                    oteryn_ui::Account::Anonymous,
                )
            },
            |Extension(chrome)| chrome,
        );
        chrome.lang = lang.to_owned();
        let mut response = crate::render(&Confirmation {
            chrome,
            title: language.text("verify-title"),
            confirm,
            password_label,
            password_error,
            refused: submitted,
            other,
            other_label,
            token,
            csrf: session
                .csrf_token()
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
        });
        if submitted && response.status() == StatusCode::OK {
            *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
        }
        return Ok(response);
    };
    // Activation has committed. Browser session storage cannot change the result.
    let native_query = match refresh_verified_session(&session, id, replace_legacy_session).await {
        Ok(query) => query,
        Err(_) => {
            tracing::warn!("verification browser session cleanup or continuation failed");
            String::new()
        }
    };
    Ok(render_message(
        language,
        "verify-success",
        StatusCode::OK,
        false,
        native_query,
        recovery,
    ))
}

async fn refresh_verified_session(
    session: &BrowserSession,
    id: AccountId,
    replace_legacy_session: bool,
) -> Result<String, sqlx::Error> {
    let Some(mut data) =
        crate::session::logout_for_verification(session, id, replace_legacy_session).await?
    else {
        return Ok(String::new());
    };
    if let Some(code) = data.remove("referral.code") {
        session.set(REFERRAL, &code).await?;
    }
    let id_text = id.to_string();
    let mut signups = data
        .remove("native_signups")
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default();
    let mut target = None;
    signups.retain(|signup| {
        if signup["account"].as_str() != Some(&id_text) {
            return true;
        }
        target = signup["target"]
            .as_str()
            .filter(|target| oteryn_identity::login::authorize_return(target))
            .map(str::to_owned);
        false
    });
    if !signups.is_empty() {
        session
            .set(SessionKey::new("native_signups"), &signups)
            .await?;
    }
    if let Some(attempts) = data.remove("native_login_attempts") {
        session
            .set(SessionKey::new("native_login_attempts"), &attempts)
            .await?;
    } else {
        // Compatibility for a signup started before selectors were issued.
        for key in [
            oteryn_identity::login::NATIVE_RETURN_KEY,
            oteryn_identity::login::RETURN_KEY,
        ] {
            if let Some(value) = data
                .get(key)
                .and_then(|value| value.as_str())
                .filter(|target| valid_return(target))
            {
                if key == login::RETURN_KEY {
                    session.set(RETURN, &serde_json::json!(value)).await?;
                } else {
                    session.set(SessionKey::new(key), &value).await?;
                }
                break;
            }
        }
    }
    let native_query = if let Some(target) = target {
        session
            .set(
                SessionKey::new(oteryn_identity::login::NATIVE_RETURN_KEY),
                &target,
            )
            .await?;
        let selector = sqlx::types::Uuid::now_v7();
        session.store_native_login(selector, &target, None).await?;
        format!("?native_login={selector}")
    } else {
        String::new()
    };
    Ok(native_query)
}

#[derive(Template)]
#[template(
    ext = "html",
    source = r#"{% extends "account/register_base.html" %}
{% block title %}{{ self.text("verify-resend") }}{% endblock %}
{% block content %}
<h1>{{ self.text("verify-resend") }}</h1>
<form method="post" action="/{{ lang }}/verify-email/resend">
<input type="hidden" name="_csrf" value="{{ csrf }}">
<label>{{ self.text("register-email") }} <input type="email" name="email" autocomplete="email" maxlength="254" required></label>
<button type="submit">{{ self.text("verify-resend") }}</button>
</form>
{% endblock %}"#
)]
struct ResendPage {
    lang: &'static str,
    language: Language,
    csrf: String,
}
impl ResendPage {
    fn text(&self, key: &str) -> String {
        self.language.text(key)
    }
}
#[derive(Deserialize)]
struct ResendForm {
    email: Option<String>,
}
async fn resend_form(
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
) -> Result<Response, StatusCode> {
    Ok(crate::render(&ResendPage {
        lang: language.code(),
        language,
        csrf: session
            .csrf_token()
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
    }))
}
async fn resend(
    State(state): State<AppState>,
    Extension(limiter): Extension<crate::ratelimit::RateLimiter>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    peer: Option<Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    headers: axum::http::HeaderMap,
    form: Result<axum::Form<ResendForm>, axum::extract::rejection::FormRejection>,
) -> Result<Response, StatusCode> {
    let Some(Extension(axum::extract::ConnectInfo(peer))) = peer else {
        return Ok(crate::ratelimit::Denial::Unavailable.response(language, false));
    };
    let source = match limiter.trusted_proxies.client_ip(peer, &headers) {
        Ok(source) => source,
        Err(error) => return Ok(error.response(language, false)),
    };
    let mut keys = crate::ratelimit::Keys::source(source);
    if let Err(error) = limiter
        .check(
            crate::ratelimit::NamedPolicy::IdentityRegistration,
            std::slice::from_ref(&keys),
        )
        .await
    {
        return Ok(error.response(language, false));
    }
    let account = session.account_id().await;
    if let Some(id) = account {
        keys.account = Some(id.to_string());
        if let Err(error) = limiter
            .check(
                crate::ratelimit::NamedPolicy::IdentitySecurityMutation,
                &[keys],
            )
            .await
        {
            return Ok(error.response(language, false));
        }
    }
    let email = match form {
        Ok(axum::Form(form)) => form.email,
        Err(axum::extract::rejection::FormRejection::InvalidFormContentType(_))
            if account.is_some() =>
        {
            None
        }
        Err(_) => return Err(StatusCode::BAD_REQUEST),
    };
    if let Some(email) = email {
        let email = normalize_email(&email);
        if reset::valid_email(&email) {
            verify::resend_to_email(&state.db, &email)
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        }
    } else if let Some(id) = account {
        let binding = session
            .csrf_token()
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let actor = oteryn_identity::mutation_actor::MutationActor::browser(id, binding);
        verify::resend(&state.db, actor)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    } else {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(Redirect::to(&format!("/{}/register/check-inbox", language.code())).into_response())
}

fn correction_enabled(flags: Option<&FeatureFlags>) -> bool {
    std::env::var("OTERYN_PENDING_SIGNUP_EMAIL_CORRECTION_ENABLED").as_deref() == Ok("true")
        || flags.is_some_and(|flags| flags.contains(CORRECTION_FEATURE))
}

async fn gate_correction(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if correction_enabled(request.extensions().get::<FeatureFlags>()) {
        next.run(request).await
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

fn correction_title(language: Language) -> &'static str {
    match language {
        Language::En => "Correct your signup email",
        Language::Pl => "Popraw adres e-mail podany przy rejestracji",
    }
}

#[derive(Template)]
#[template(path = "account/correct-email.html")]
struct CorrectionPage {
    lang: &'static str,
    language: Language,
    csrf: String,
    failed: bool,
    title: &'static str,
    old_email_label: &'static str,
    new_email_label: &'static str,
    error: &'static str,
}

impl CorrectionPage {
    fn text(&self, key: &str) -> String {
        self.language.text(key)
    }
}

#[derive(Deserialize)]
struct CorrectionForm {
    email: String,
    new_email: String,
    password: String,
}

async fn correction_page(
    language: Language,
    session: &BrowserSession,
    failed: bool,
) -> Result<Response, StatusCode> {
    let (old_email_label, new_email_label, error) = match language {
        Language::En => (
            "Email entered at signup",
            "Corrected email address",
            "We couldn’t correct the address. Check both addresses and your signup password.",
        ),
        Language::Pl => (
            "Adres e-mail podany przy rejestracji",
            "Poprawny adres e-mail",
            "Nie udało się zmienić adresu. Sprawdź oba adresy i hasło podane przy rejestracji.",
        ),
    };
    let mut response = crate::render(&CorrectionPage {
        lang: language.code(),
        language,
        csrf: session
            .csrf_token()
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
        failed,
        title: correction_title(language),
        old_email_label,
        new_email_label,
        error,
    });
    if failed && response.status() == StatusCode::OK {
        *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
    }
    Ok(response)
}

async fn correction_form(
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
) -> Result<Response, StatusCode> {
    correction_page(language, &session, false).await
}

async fn correct(
    State(state): State<AppState>,
    Extension(limiter): Extension<RateLimiter>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    source: Result<ClientSource, StatusCode>,
    form: Result<axum::Form<CorrectionForm>, axum::extract::rejection::FormRejection>,
) -> Result<Response, StatusCode> {
    let mut keys = Keys::source(source?.0);
    if let Err(error) = limiter
        .check(
            NamedPolicy::IdentityAnonymousSource,
            std::slice::from_ref(&keys),
        )
        .await
    {
        return Ok(error.response(language, false));
    }
    let axum::Form(form) = form.map_err(|_| StatusCode::BAD_REQUEST)?;
    let email = normalize_email(&form.email);
    let new_email = normalize_email(&form.new_email);
    if !reset::valid_email(&email)
        || !oteryn_identity::register::valid_verification_email(&new_email)
        || email == new_email
        || form.password.is_empty()
        || form.password.len() > 256
    {
        return correction_page(language, &session, true).await;
    }
    // Login and correction both check the same password without an authenticated session.
    keys.email = Some(email.clone());
    if let Err(error) = limiter.check(NamedPolicy::IdentityLogin, &[keys]).await {
        return Ok(error.response(language, false));
    }
    if !correct_pending_email(&state.db, &email, &new_email, form.password)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    {
        return correction_page(language, &session, true).await;
    }
    Ok(Redirect::to(&format!("/{}/register/check-inbox", language.code())).into_response())
}

async fn correct_pending_email(
    pool: &sqlx::PgPool,
    email: &str,
    new_email: &str,
    password: String,
) -> Result<bool, sqlx::Error> {
    // Staff-directed reverification and prior address changes leave a permanent hold marker.
    let account: Option<(AccountId, String)> = sqlx::query_as(
        "SELECT id,password_hash FROM accounts WHERE lower(email)=$1
         AND status='pending_verification' AND email_verified_at IS NULL
         AND email_change_blocked_until='-infinity' AND NOT login_mfa_required",
    )
    .bind(email)
    .fetch_optional(pool)
    .await?;
    let account = tokio::task::spawn_blocking(move || match account {
        Some((id, hash)) => Ok(password::verify(&password, &hash).then_some((id, hash))),
        // Spend the same policy-cost work for absent and ineligible accounts.
        None => password::hash(&password).map(|_| None),
    })
    .await
    .map_err(|_| sqlx::Error::Protocol("password verifier unavailable".into()))?
    .map_err(sqlx::Error::Protocol)?;
    let Some((id, hash)) = account else {
        return Ok(false);
    };

    let mut tx = pool.begin().await?;
    if std::env::var("PORTAL_ADMIN_DELIVERY_DISPOSITIONS_ENABLED").as_deref() == Ok("true") {
        oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
    }
    claim_lock(&mut tx, new_email).await?;
    if !address_available(&mut tx, None, new_email).await? {
        return Ok(false);
    }
    // The update takes the same account lock as token consumption and resend.
    // Recheck the address, password and eligibility after acquiring that lock.
    let locale: Option<String> = sqlx::query_scalar(
        "UPDATE accounts SET email=$4,updated_at=now()
         WHERE id=$1 AND lower(email)=$2 AND password_hash=$3
         AND status='pending_verification' AND email_verified_at IS NULL
         AND email_change_blocked_until='-infinity' AND NOT login_mfa_required
         RETURNING locale",
    )
    .bind(id)
    .bind(email)
    .bind(hash)
    .bind(new_email)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(locale) = locale else {
        return Ok(false);
    };
    // Revoke reset links sent before the correction, even if the address is later reused.
    sqlx::query(
        "UPDATE account_password_resets SET used_at=now(),updated_at=now()
         WHERE account_id=$1 AND used_at IS NULL",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    verify::issue(&mut tx, id, &locale).await?;
    tx.commit().await?;
    Ok(true)
}

pub(crate) fn is_verification_path(path: &str) -> bool {
    matches!(
        path,
        "/verify-email" | "/pl/verify-email" | "/en/verify-email"
    )
}

/// Remove bearer query material before the HTTP trace layer creates its request span.
/// The parsed value lives only in request memory and is never included in Debug output.
pub async fn protect_token(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if is_verification_path(request.uri().path()) {
        let query = serde_urlencoded::from_str::<Token>(request.uri().query().unwrap_or_default())
            .unwrap_or(Token { token: None });
        request.extensions_mut().insert(query);
        let path = request.uri().path().to_owned();
        if let Ok(uri) = path.parse() {
            *request.uri_mut() = uri;
        }
    }
    next.run(request).await
}

#[cfg(test)]
#[path = "verify_budget_tests.rs"]
mod budget_tests;

#[cfg(test)]
#[test]
fn r2_expired_anonymous_verification_offers_resend() -> Result<(), askama::Error> {
    for language in [Language::En, Language::Pl] {
        let mut page = VerifyPage {
            lang: language.code(),
            language,
            key: "verify-invalid",
            authenticated: false,
            recovery: RecoveryActions {
                delivery: true,
                correction: false,
                login: true,
            },
            native_query: String::new(),
        };
        let resend = format!("href=\"/{}/verify-email/resend\"", language.code());
        let html = page.render()?;
        assert!(html.contains(&resend));
        assert!(!html.contains(&format!("href=\"/{}/login\"", language.code())));
        page.key = "verify-success";
        assert!(!page.render()?.contains(&resend));
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn verification_page_offers_only_available_continuations() -> Result<(), askama::Error> {
    for language in [Language::En, Language::Pl] {
        let lang = language.code();
        let mut page = VerifyPage {
            lang,
            language,
            key: "verify-invalid",
            authenticated: false,
            recovery: RecoveryActions {
                delivery: false,
                correction: false,
                login: false,
            },
            native_query: "?native_login=x".into(),
        };
        let html = page.render()?;
        assert!(!html.contains(&format!("href=\"/{lang}/verify-email/resend\"")));
        assert!(!html.contains(&format!("href=\"/{lang}/verify-email/correct\"")));
        assert!(!html.contains(&format!("href=\"/{lang}/login")));
        assert!(html.contains(&page.delivery_unavailable()));
        assert!(html.contains(&page.login_unavailable()));
        // The expired-link text must not point at a resend that is not offered.
        assert!(html.contains(&page.status_text()));
        assert_ne!(page.status_text(), page.text("verify-invalid"));

        page.recovery = RecoveryActions {
            delivery: true,
            correction: true,
            login: true,
        };
        let html = page.render()?;
        assert!(html.contains(&format!("href=\"/{lang}/verify-email/resend\"")));
        assert!(html.contains(&format!("href=\"/{lang}/verify-email/correct\"")));
        assert!(html.contains(&format!("href=\"/{lang}/login?native_login=x\"")));
        assert!(!html.contains(&page.delivery_unavailable()));
        assert!(!html.contains(&page.login_unavailable()));
    }
    Ok(())
}
