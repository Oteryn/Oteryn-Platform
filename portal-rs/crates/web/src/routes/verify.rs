//! Verification, resend and pending signup email correction endpoints.
use crate::{
    AppState, Language,
    ratelimit::{ClientSource, Keys, NamedPolicy, RateLimiter},
    session::{BrowserSession, SessionKey},
};
use askama::Template;
use axum::{
    Extension, Router,
    extract::{FromRequestParts, Request, State},
    http::{Method, StatusCode, header, request::Parts},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use oteryn_identity::{
    AccountId,
    accounts::{address_available, claim_lock, normalize_email},
    consents::FeatureFlags,
    password, reset, verify,
};
use serde::Deserialize;
const FLASH: SessionKey<String> = SessionKey::new("identity.verification_flash");
/// Pending referral code set by the community referral link (anonymous browsers).
const REFERRAL: SessionKey<String> = SessionKey::new("referral.code");
const CORRECTION_FEATURE: &str = "pending-signup-email-correction";
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/verify-email", get(verification).post(verification))
        .route("/pl/verify-email", get(verification).post(verification))
        .route("/en/verify-email", get(verification).post(verification))
        .route("/verify-email/resend", get(resend_form).merge(post(resend)))
        .route(
            "/pl/verify-email/resend",
            get(resend_form).merge(post(resend)),
        )
        .route(
            "/en/verify-email/resend",
            get(resend_form).merge(post(resend)),
        )
        .merge(
            Router::new()
                .route("/verify-email/correct", get(correction_form).post(correct))
                .route(
                    "/pl/verify-email/correct",
                    get(correction_form).post(correct),
                )
                .route(
                    "/en/verify-email/correct",
                    get(correction_form).post(correct),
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
    csrf: String,
    authenticated: bool,
    actions: VerificationActions,
}
impl VerifyPage {
    fn text(&self, key: &str) -> String {
        self.language.text(key)
    }
    fn correction_title(&self) -> &'static str {
        correction_title(self.language)
    }
}
/// Startup readiness of the worker configuration that delivers registration mail.
#[derive(Clone, Copy, Debug)]
pub struct DeliveryAvailable(pub bool);

#[derive(Clone, Copy)]
pub(super) struct VerificationActions {
    delivery: bool,
    correction: bool,
}

impl<S: Sync> FromRequestParts<S> for VerificationActions {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(Self {
            delivery: parts
                .extensions
                .get::<DeliveryAvailable>()
                .is_none_or(|ready| ready.0),
            correction: correction_enabled(&parts.extensions),
        })
    }
}

pub(crate) async fn message(
    language: Language,
    session: &BrowserSession,
    actions: VerificationActions,
    key: &'static str,
    status: StatusCode,
) -> Result<Response, StatusCode> {
    let authenticated = session.account_id().await.is_some();
    let csrf =
        if actions.delivery && authenticated && key != "verify-inbox" && key != "verify-success" {
            session
                .csrf_token()
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        } else {
            String::new()
        };
    Ok(verification_page(
        VerifyPage {
            lang: language.code(),
            language,
            key,
            csrf,
            authenticated,
            actions,
        },
        status,
    ))
}

fn verification_page(page: VerifyPage, status: StatusCode) -> Response {
    let mut response = crate::render(&page);
    if response.status() == StatusCode::OK {
        *response.status_mut() = status;
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

/// Refuse delivery actions before body and session processing. The feature flag
/// takes precedence for correction, independently of mail readiness.
pub fn delivery_refusal(request: &Request, delivery: bool) -> Option<Response> {
    if !matches!(*request.method(), Method::GET | Method::HEAD | Method::POST) {
        return None;
    }
    let path = request.uri().path();
    let operation = path
        .strip_prefix("/en")
        .or_else(|| path.strip_prefix("/pl"))
        .unwrap_or(path);
    if operation == "/verify-email/correct" && !correction_enabled(request.extensions()) {
        return Some(
            (StatusCode::NOT_FOUND, [(header::CACHE_CONTROL, "no-store")]).into_response(),
        );
    }
    if delivery || !matches!(operation, "/verify-email/resend" | "/verify-email/correct") {
        return None;
    }
    let language = crate::surface::path_language(path)
        .unwrap_or_else(|| Language::negotiate(request.headers()));
    let mut response = verification_page(
        VerifyPage {
            lang: language.code(),
            language,
            key: "verify-delivery-unavailable",
            csrf: String::new(),
            authenticated: false,
            actions: VerificationActions {
                delivery: false,
                correction: false,
            },
        },
        StatusCode::SERVICE_UNAVAILABLE,
    );
    response.headers_mut().insert(
        header::CONTENT_LANGUAGE,
        header::HeaderValue::from_static(language.code()),
    );
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_static(crate::chrome::PORTAL_CONTENT_SECURITY_POLICY),
    );
    if request.method() == Method::HEAD {
        *response.body_mut() = axum::body::Body::empty();
    }
    Some(response)
}
#[derive(Template)]
#[template(
    ext = "html",
    source = r#"{% extends "account/register_base.html" %}
{% block title %}{{ title }}{% endblock %}
{% block content %}<h1>{{ title }}</h1>
<form method="post" action="/{{ lang }}/verify-email?token={{ token }}">
<input type="hidden" name="_csrf" value="{{ csrf }}">
<button type="submit">{{ confirm }}</button></form>{% endblock %}"#
)]
struct Confirmation<'a> {
    lang: &'static str,
    language: Language,
    title: String,
    confirm: &'static str,
    token: &'a str,
    csrf: String,
}

impl Confirmation<'_> {
    fn text(&self, key: &str) -> String {
        self.language.text(key)
    }
}
async fn verification(
    State(state): State<AppState>,
    Extension(limiter): Extension<crate::ratelimit::RateLimiter>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    (Extension(query), actions): (Extension<Token>, VerificationActions),
    peer: Option<Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    (method, headers): (axum::http::Method, axum::http::HeaderMap),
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
    if method != axum::http::Method::POST {
        if verify::available(&state.db, token)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        {
            return Ok(crate::render(&Confirmation {
                lang: language.code(),
                language,
                title: language.text("verify-title"),
                confirm: match language {
                    Language::En => "Verify e-mail address",
                    Language::Pl => "Potwierdź adres e-mail",
                },
                token,
                csrf: session
                    .csrf_token()
                    .await
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
            }));
        }
        return message(
            language,
            &session,
            actions,
            "verify-invalid",
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
    }
    let valid = verify::consume(&state.db, token)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if let Some(id) = valid {
        // Carry the native continuation from an anonymous signup session only.
        let oauth_key =
            crate::session::SessionKey::<Option<String>>::new(oteryn_identity::login::RETURN_KEY);
        let oauth = if session.account_id().await.is_none() {
            session
                .get(oauth_key.clone())
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
                .flatten()
                .filter(|target| oteryn_identity::login::authorize_return(target))
        } else {
            None
        };
        let referral = session
            .get(REFERRAL)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if !crate::session::logout_for_verification(&session, id)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        {
            return message(
                language,
                &session,
                actions,
                "verify-success",
                StatusCode::OK,
            )
            .await;
        }
        if let Some(code) = referral {
            session
                .set(REFERRAL, &code)
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        }
        if oauth.is_some() {
            session
                .set(oauth_key, &oauth)
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        }
        session
            .set(FLASH, &language.text("verify-success"))
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        message(
            language,
            &session,
            actions,
            "verify-success",
            StatusCode::OK,
        )
        .await
    } else {
        message(
            language,
            &session,
            actions,
            "verify-invalid",
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await
    }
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
    email: String,
}
async fn resend_form(
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    actions: VerificationActions,
) -> Result<Response, StatusCode> {
    if session.account_id().await.is_none() {
        return Ok(crate::render(&ResendPage {
            lang: language.code(),
            language,
            csrf: session
                .csrf_token()
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
        }));
    }
    message(language, &session, actions, "verify-resend", StatusCode::OK).await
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
    let actor = if let Some(id) = session.account_id().await {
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
        Some(oteryn_identity::mutation_actor::MutationActor::browser(
            id,
            session
                .csrf_token()
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
        ))
    } else {
        let axum::Form(form) = form.map_err(|_| StatusCode::BAD_REQUEST)?;
        sqlx::query_scalar::<_, oteryn_identity::AccountId>(
            "SELECT id FROM accounts WHERE lower(email)=$1 AND status='pending_verification'",
        )
        .bind(oteryn_identity::accounts::normalize_email(&form.email))
        .fetch_optional(&state.db)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map(Into::into)
    };
    if let Some(actor) = actor {
        verify::resend(&state.db, actor)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    }
    Ok(Redirect::to(&format!("/{}/register/check-inbox", language.code())).into_response())
}

fn correction_enabled(extensions: &axum::http::Extensions) -> bool {
    std::env::var("OTERYN_PENDING_SIGNUP_EMAIL_CORRECTION_ENABLED").as_deref() == Ok("true")
        || extensions
            .get::<FeatureFlags>()
            .is_some_and(|flags| flags.contains(CORRECTION_FEATURE))
}

async fn gate_correction(request: Request, next: axum::middleware::Next) -> Response {
    if correction_enabled(request.extensions()) {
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
        || !reset::valid_email(&new_email)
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

/// Remove bearer query material before the HTTP trace layer creates its request span.
/// The parsed value lives only in request memory and is never included in Debug output.
pub async fn protect_token(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if matches!(
        request.uri().path(),
        "/verify-email" | "/pl/verify-email" | "/en/verify-email"
    ) {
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
