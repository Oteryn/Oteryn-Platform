//! Localized registration forms; session middleware enforces CSRF before extraction.
use crate::{
    AppState, CspNonce, Language,
    chrome::TurnstileCsp,
    session::{self, BrowserSession, PrivilegeChange},
};
use askama::Template;
use axum::{
    Extension, Router,
    extract::{ConnectInfo, RawForm, Request, State, rejection::RawFormRejection},
    http::{Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use oteryn_characters::{
    commands::{Sex, Vocation},
    create_web::{Creation, Settings, World},
};
use oteryn_identity::{
    abuse::turnstile::{Rejection, Verifier, Widget},
    consents::ConsentConfig,
    register::{self, Registration},
};
use std::{collections::BTreeMap, net::SocketAddr, time::Duration};

#[path = "register_character.rs"]
mod character;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/register", get(show).post(submit))
        .route("/pl/register", get(show).post(submit))
        .route("/en/register", get(show).post(submit))
        .route("/register/check-inbox", get(inbox))
        .route("/pl/register/check-inbox", get(inbox))
        .route("/en/register/check-inbox", get(inbox))
}
#[derive(Template)]
#[template(path = "account/register.html")]
struct RegisterPage {
    lang: &'static str,
    language: Language,
    csrf: String,
    config: ConsentConfig,
    email: String,
    errors: BTreeMap<&'static str, String>,
    character: Option<CharacterPage>,
    character_invalid: bool,
    turnstile: Widget,
}
impl RegisterPage {
    fn text(&self, key: &str) -> String {
        self.language.text(key)
    }
    fn error(&self, field: &str) -> &str {
        self.errors.get(field).map_or("", String::as_str)
    }
    fn sexes(&self) -> [(&'static str, &'static str); 2] {
        Sex::ALL.map(|sex| {
            let label = match (self.lang, sex) {
                ("pl", Sex::Female) => "Kobieta",
                ("pl", Sex::Male) => "Mężczyzna",
                (_, Sex::Female) => "Female",
                (_, Sex::Male) => "Male",
            };
            (sex.wire(), label)
        })
    }
    fn vocations(&self) -> [(&'static str, &'static str); 5] {
        Vocation::ALL.map(|vocation| {
            let label = match (self.lang, vocation) {
                ("pl", Vocation::Knight) => "Rycerz",
                ("pl", Vocation::Paladin) => "Paladyn",
                ("pl", Vocation::Sorcerer) => "Czarodziej",
                ("pl", Vocation::Druid) => "Druid",
                ("pl", Vocation::Monk) => "Mnich",
                _ => vocation.wire(),
            };
            (vocation.wire(), label)
        })
    }
}

struct CharacterPage {
    fields: character::Fields,
    worlds: Vec<World>,
}

async fn character_page(
    creation: &Creation,
    fields: character::Fields,
) -> Result<CharacterPage, character::Error> {
    let worlds = creation
        .worlds()
        .await
        .map_err(|_| character::Error::Unavailable)?;
    if worlds.is_empty() {
        return Err(character::Error::Unavailable);
    }
    Ok(CharacterPage { fields, worlds })
}

#[derive(Template)]
#[template(path = "account/register_paused.html")]
struct PausedPage {
    lang: &'static str,
    language: Language,
}
impl PausedPage {
    fn text(&self, key: &str) -> String {
        self.language.text(key)
    }
}

/// Marks the localized pause page for the shared error renderer.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PausedRegistration;

fn paused(language: Language) -> Response {
    let page = PausedPage {
        lang: language.code(),
        language,
    };
    let mut response = crate::render(&page);
    if response.status() == StatusCode::OK {
        *response.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
        response.extensions_mut().insert(PausedRegistration);
    }
    response
}

#[derive(Clone, Copy)]
struct AccountOverview(bool);

fn signed_in_destination(
    language: Language,
    overview: Option<Extension<AccountOverview>>,
) -> Response {
    if overview.is_some_and(|Extension(overview)| overview.0) {
        Redirect::to("/account").into_response()
    } else {
        Redirect::to(&format!("/{}", language.code())).into_response()
    }
}

type RegisterSettings = (
    Option<Extension<ConsentConfig>>,
    Option<Extension<Settings>>,
    Option<Extension<AccountOverview>>,
);

/// Signup admission for the form and live availability on pages offering signup.
#[derive(Clone, Copy, Debug)]
pub struct SignupAvailable(pub bool);

/// Resolve signup offers before the shell and module handlers render them.
pub fn with_signup_offers(app: Router, pool: sqlx::PgPool) -> Router {
    app.layer(middleware::from_fn_with_state(pool, signup_offers))
}

async fn signup_offers(
    State(pool): State<sqlx::PgPool>,
    mut request: Request,
    next: Next,
) -> Response {
    if request
        .extensions()
        .get::<SignupAvailable>()
        .is_some_and(|signup| signup.0)
        && offers_signup(&request)
    {
        let lang = crate::surface::path_language(request.uri().path())
            .unwrap_or_else(|| Language::negotiate(request.headers()));
        let config = request
            .extensions()
            .get::<ConsentConfig>()
            .cloned()
            .unwrap_or_default();
        let settings = request
            .extensions()
            .get::<Settings>()
            .cloned()
            .unwrap_or_default();
        // Keep the rest of the page available even when registration reads stall.
        let available = tokio::time::timeout(Duration::from_millis(500), async {
            oteryn_identity::abuse::enabled(&pool).await.is_ok()
                && config.check_publication(&pool, lang.code()).await.is_ok()
                && initial_character_page(&pool, settings).await.is_ok()
        })
        .await
        .unwrap_or(false);
        request.extensions_mut().insert(SignupAvailable(available));
    }
    next.run(request).await
}

fn offers_signup(request: &Request) -> bool {
    let path = request.uri().path();
    let local = path
        .strip_prefix("/en/")
        .or_else(|| path.strip_prefix("/pl/"))
        .unwrap_or(path.trim_start_matches('/'));
    match *request.method() {
        Method::GET | Method::HEAD => {
            matches!(path, "/en" | "/pl")
                || matches!(
                    local,
                    "" | "start" | "login" | "mfa/login" | "staff-invitation"
                )
                || local.starts_with("referrals/")
        }
        Method::POST => {
            matches!(local, "login" | "mfa/login" | "staff-invitation")
                || local.starts_with("referrals/")
        }
        _ => false,
    }
}

async fn initial_character_page(
    pool: &sqlx::PgPool,
    settings: Settings,
) -> Result<Option<CharacterPage>, character::Error> {
    if !settings.exchange_ready() {
        return Ok(None);
    }
    let creation = Creation::new(pool.clone(), settings);
    let mut page = character_page(&creation, character::Fields::default()).await?;
    page.fields.character_name = creation
        .suggest()
        .await
        .map_err(|_| character::Error::Unavailable)?;
    Ok(Some(page))
}

async fn show(
    State(state): State<AppState>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    config: RegisterSettings,
    nonce: Option<Extension<CspNonce>>,
    verifier: Option<Extension<Verifier>>,
    signup: Option<Extension<SignupAvailable>>,
) -> Result<Response, StatusCode> {
    if signup.is_some_and(|Extension(signup)| !signup.0) {
        return Ok(paused(language));
    }
    let turnstile = Widget::new(
        verifier.as_deref(),
        nonce.as_deref().map(|nonce| nonce.0.as_str()),
        false,
        language.code(),
    );
    show_form(state, language, session, config, turnstile).await
}

async fn show_form(
    state: AppState,
    language: Language,
    session: BrowserSession,
    (value, settings, overview): RegisterSettings,
    turnstile: Widget,
) -> Result<Response, StatusCode> {
    if turnstile.error.is_empty() && session.account_id().await.is_some() {
        return Ok(signed_in_destination(language, overview));
    }
    let config = value.map(|Extension(config)| config).unwrap_or_default();
    if config
        .check_publication(&state.db, language.code())
        .await
        .is_err()
    {
        return Ok(paused(language));
    }
    let settings = settings
        .map(|Extension(settings)| settings)
        .unwrap_or_default();
    let Ok(character) = initial_character_page(&state.db, settings).await else {
        return Ok(paused(language));
    };
    let page = RegisterPage {
        lang: language.code(),
        language,
        csrf: session
            .csrf_token()
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
        config,
        email: String::new(),
        errors: BTreeMap::new(),
        character,
        character_invalid: false,
        turnstile,
    };
    let mut response = render_form(&page);
    if !page.turnstile.error.is_empty() && response.status() == StatusCode::OK {
        *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
    }
    Ok(response)
}

fn render_form(page: &RegisterPage) -> Response {
    let mut response = crate::render(page);
    TurnstileCsp::mark(&mut response, &page.turnstile);
    response
}
type TurnstileForm = (
    Option<Extension<CspNonce>>,
    Option<Extension<Verifier>>,
    Option<Extension<Rejection>>,
);

async fn submit(
    State(state): State<AppState>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    (limiter, headers, peer): (
        Extension<crate::ratelimit::RateLimiter>,
        axum::http::HeaderMap,
        Option<Extension<ConnectInfo<SocketAddr>>>,
    ),
    config: RegisterSettings,
    (nonce, verifier, rejection): TurnstileForm,
    form: Result<RawForm, RawFormRejection>,
) -> Result<Response, StatusCode> {
    let rejected = rejection.is_some();
    let turnstile = Widget::new(
        verifier.as_deref(),
        nonce.as_deref().map(|nonce| nonce.0.as_str()),
        rejected,
        language.code(),
    );
    if rejected {
        return show_form(state, language, session, config, turnstile).await;
    }
    let (value, settings, overview) = config;
    // Registration starts an identity; it must never replace an authenticated
    // identity or reuse that account's authorization generation for a new one.
    if session.account_id().await.is_some() {
        return Ok(signed_in_destination(language, overview));
    }
    let Extension(limiter) = limiter;
    let Some(Extension(ConnectInfo(peer_addr))) = peer else {
        return Ok(crate::ratelimit::Denial::Unavailable.response(language, false));
    };
    let source = match limiter.trusted_proxies.client_ip(peer_addr, &headers) {
        Ok(source) => source,
        Err(error) => return Ok(error.response(language, false)),
    };
    if let Err(error) = limiter
        .check(
            crate::ratelimit::NamedPolicy::IdentityRegistration,
            &[crate::ratelimit::Keys::source(source)],
        )
        .await
    {
        return Ok(error.response(language, false));
    }
    let config = value.map(|Extension(config)| config).unwrap_or_default();
    if config
        .check_publication(&state.db, language.code())
        .await
        .is_err()
    {
        return Ok(paused(language));
    }
    let bytes = form.map(|RawForm(bytes)| bytes).unwrap_or_default();
    let input: Registration = serde_urlencoded::from_bytes(&bytes).unwrap_or_default();
    let settings = settings
        .map(|Extension(settings)| settings)
        .unwrap_or_default();
    let character = if settings.exchange_ready() {
        let fields = serde_urlencoded::from_bytes(&bytes).unwrap_or_default();
        let creation = Creation::new(state.db.clone(), settings.clone());
        match character_page(&creation, fields).await {
            Ok(page) => Some(page),
            Err(_) => return Ok(paused(language)),
        }
    } else {
        None
    };

    let mut page = RegisterPage {
        lang: language.code(),
        language,
        csrf: String::new(),
        errors: register::validate(&input, &config)
            .into_iter()
            .map(|(field, key)| (field, language.text(key)))
            .collect(),
        email: input.email.clone(),
        config,
        character,
        character_invalid: false,
        turnstile,
    };

    if page.errors.is_empty() {
        let result = match &page.character {
            Some(character) => match character.fields.selection(&character.worlds) {
                Some(selection) => {
                    character::register(
                        &state.db,
                        input,
                        &page.config,
                        page.lang,
                        source,
                        &settings,
                        selection,
                    )
                    .await
                }
                None => Err(character::Error::InvalidCharacter),
            },
            None => register::register(&state.db, input, &page.config, page.lang, Some(source))
                .await
                .map(|_| ())
                .map_err(Into::into),
        };
        match result {
            Ok(()) => {
                // The account and verification mail are already committed.
                if session::rotate(&session, PrivilegeChange::Reissue)
                    .await
                    .is_err()
                {
                    tracing::warn!("failed to reissue anonymous session after registration");
                }
                return Ok(
                    Redirect::to(&format!("/{}/register/check-inbox", page.lang)).into_response(),
                );
            }
            Err(character::Error::InvalidCharacter) => page.character_invalid = true,
            Err(character::Error::Unavailable) => return Ok(paused(language)),
            Err(character::Error::Backend) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
        }
    }

    page.csrf = session
        .csrf_token()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if let Some(character) = &mut page.character {
        character.fields.character_name =
            character.fields.character_name.chars().take(29).collect();
    }
    let mut response = render_form(&page);
    if response.status() == StatusCode::OK {
        *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
    }
    Ok(response)
}
async fn inbox(
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    actions: super::verify::VerificationActions,
) -> Result<Response, StatusCode> {
    super::verify::message(language, &session, actions, "verify-inbox", StatusCode::OK).await
}

fn allows_placeholder_editions() -> bool {
    matches!(
        std::env::var("OTERYN_ENV").as_deref(),
        Ok("local" | "testing")
    )
}

fn configured_consent(allow_placeholders: bool) -> ConsentConfig {
    let default_version = if allow_placeholders {
        oteryn_identity::consents::PLACEHOLDER_LEGAL_VERSION
    } else {
        oteryn_identity::consents::DEFAULT_LEGAL_VERSION
    };
    ConsentConfig::published(
        std::env::var("OTERYN_TERMS_VERSION").unwrap_or_else(|_| default_version.into()),
        std::env::var("OTERYN_PRIVACY_VERSION").unwrap_or_else(|_| default_version.into()),
        allow_placeholders,
    )
}

/// Check the candidate's live configuration without starting the web service.
pub async fn check_live_signup(pool: &sqlx::PgPool) -> Result<(), sqlx::Error> {
    if allows_placeholder_editions() {
        return Err(sqlx::Error::Protocol(
            "live signup check requires a non-disposable profile".into(),
        ));
    }
    configured_consent(false)
        .check_publication(pool, "en")
        .await
        .map(|_| ())
}

/// Registers legal-document versions and T02's trusted browser origin at process startup.
/// Deployments set OTERYN_PUBLIC_ORIGIN to the canonical origin, and may override
/// OTERYN_TERMS_VERSION and OTERYN_PRIVACY_VERSION when publishing new documents.
/// Without a configured origin, browser requests carrying Origin remain refused.
pub fn configured(app: Router) -> Router {
    let consents = configured_consent(allows_placeholder_editions());
    let csrf = crate::csrf::CsrfConfig {
        trusted_origins: std::env::var("OTERYN_PUBLIC_ORIGIN")
            .ok()
            .into_iter()
            .collect(),
        ..Default::default()
    };
    app.layer(Extension(consents))
        .layer(Extension(csrf))
        .layer(Extension(Settings::configured()))
        .layer(Extension(AccountOverview(
            oteryn_identity::navigation::overview_enabled(),
        )))
}

#[cfg(test)]
#[path = "register_authenticated_tests.rs"]
mod authenticated_tests;

#[cfg(test)]
#[path = "register_character_tests.rs"]
mod character_tests;
