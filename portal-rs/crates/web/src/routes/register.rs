//! Localized registration forms; session middleware enforces CSRF before extraction.
use crate::{
    AppState, CspNonce, Language,
    chrome::TurnstileCsp,
    session::{self, BrowserSession, PrivilegeChange},
};
use askama::Template;
use axum::{
    Extension, Router,
    extract::{ConnectInfo, Query, RawForm, Request, State, rejection::RawFormRejection},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::MethodRouter,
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
use std::{collections::BTreeMap, net::SocketAddr};

#[path = "register_character.rs"]
mod character;

pub fn routes() -> Router<AppState> {
    signup_routes(crate::html::get(show))
}

pub(crate) fn configured_routes(pool: sqlx::PgPool) -> Router<AppState> {
    signup_routes(
        crate::html::get(show)
            .route_layer(middleware::from_fn_with_state(pool, signup_availability)),
    )
}

fn signup_routes(signup: MethodRouter<AppState>) -> Router<AppState> {
    let signup = signup.post(submit);
    Router::new()
        .route("/register", signup.clone())
        .route("/pl/register", signup.clone())
        .route("/en/register", signup)
        .route("/register/check-inbox", crate::html::get(inbox))
        .route("/pl/register/check-inbox", crate::html::get(inbox))
        .route("/en/register/check-inbox", crate::html::get(inbox))
}

async fn signup_availability(
    State(pool): State<sqlx::PgPool>,
    Extension(language): Extension<Language>,
    config: Option<Extension<ConsentConfig>>,
    request: Request,
    next: Next,
) -> Response {
    if !oteryn_ui::accepts_html(request.headers())
        && crate::surface::error_representation(request.headers())
            == crate::surface::ErrorRepresentation::Json
        && config
            .map(|Extension(config)| config)
            .unwrap_or_default()
            .check_publication(&pool, language.code())
            .await
            .is_err()
    {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    next.run(request).await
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
    native_query: String,
}
impl RegisterPage {
    fn text(&self, key: &str) -> String {
        self.language.text(key)
    }
    fn error(&self, field: &str) -> &str {
        self.errors.get(field).map_or("", String::as_str)
    }
    fn sexes(&self) -> [(&'static str, String); 2] {
        Sex::ALL.map(|sex| {
            let key = match sex {
                Sex::Female => "register-sex-female",
                Sex::Male => "register-sex-male",
            };
            (sex.wire(), self.text(key))
        })
    }
    fn vocations(&self) -> [(&'static str, String); 5] {
        Vocation::ALL.map(|vocation| {
            let key = match vocation {
                Vocation::Knight => "register-vocation-knight",
                Vocation::Paladin => "register-vocation-paladin",
                Vocation::Sorcerer => "register-vocation-sorcerer",
                Vocation::Druid => "register-vocation-druid",
                Vocation::Monk => "register-vocation-monk",
            };
            (vocation.wire(), self.text(key))
        })
    }
}

struct CharacterPage {
    fields: character::Fields,
    worlds: Vec<World>,
}
impl CharacterPage {
    /// Worlds that leave the vocation to the game; empty while the feature is off.
    fn in_game(&self) -> String {
        self.worlds
            .iter()
            .filter(|world| world.vocation_in_game)
            .map(|world| world.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
    fn all_in_game(&self) -> bool {
        self.worlds.iter().all(|world| world.vocation_in_game)
    }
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

#[derive(Clone, Copy, serde::Deserialize)]
struct NativeSelection {
    native_login: Option<sqlx::types::Uuid>,
}

impl NativeSelection {
    fn query(self) -> String {
        self.native_login
            .map_or_else(String::new, |id| format!("?native_login={id}"))
    }

    async fn target(self, session: &BrowserSession) -> Result<Option<String>, StatusCode> {
        let Some(id) = self.native_login else {
            return Ok(None);
        };
        let attempt = session.checked_native_login(id).await?;
        if attempt.step_up.is_some() {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok(Some(attempt.target))
    }
}
/// Startup admission decision for the public signup form.
#[derive(Clone, Copy, Debug)]
pub struct SignupAvailable(pub bool);

/// Startup availability shared by browser onboarding routes and staff account edits.
#[derive(Clone, Copy, Debug)]
pub struct OnboardingAvailability {
    pub login: bool,
    pub verification_delivery: bool,
}

impl OnboardingAvailability {
    /// The portal installs this on every public listener. A router composed
    /// without it keeps the continuations it always offered.
    pub fn or_available(installed: Option<Extension<Self>>) -> Self {
        installed.map_or(
            Self {
                login: true,
                verification_delivery: true,
            },
            |Extension(onboarding)| onboarding,
        )
    }

    pub const fn signup(self) -> bool {
        self.login && self.verification_delivery
    }
}

async fn show(
    State(state): State<AppState>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    config: RegisterSettings,
    Query(native): Query<NativeSelection>,
    (nonce, verifier): (Option<Extension<CspNonce>>, Option<Extension<Verifier>>),
    signup: Option<Extension<SignupAvailable>>,
) -> Result<Response, StatusCode> {
    let turnstile = Widget::new(
        verifier.as_deref(),
        nonce.as_deref().map(|nonce| nonce.0.as_str()),
        false,
        language.code(),
    );
    let paused = signup.is_some_and(|Extension(signup)| !signup.0);
    show_form(
        state,
        language,
        session,
        config,
        turnstile,
        (native, paused),
    )
    .await
}

async fn show_form(
    state: AppState,
    language: Language,
    session: BrowserSession,
    (value, settings, overview): RegisterSettings,
    turnstile: Widget,
    (native, signup_paused): (NativeSelection, bool),
) -> Result<Response, StatusCode> {
    // A signed-in visitor goes to its destination even when signup is paused
    // or the selected authorization request is no longer available.
    if turnstile.error.is_empty() && session.account_id().await.is_some() {
        return Ok(signed_in_destination(language, overview));
    }
    if signup_paused {
        return Ok(paused(language));
    }
    native.target(&session).await?;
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
    let character = if settings.exchange_ready() {
        let creation = Creation::new(state.db.clone(), settings);
        let Ok(mut page) = character_page(&creation, character::Fields::default()).await else {
            return Ok(paused(language));
        };
        let Ok(name) = creation.suggest().await else {
            return Ok(paused(language));
        };
        page.fields.character_name = name;
        Some(page)
    } else {
        None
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
        native_query: native.query(),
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
    (config, Query(native)): (RegisterSettings, Query<NativeSelection>),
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
        return show_form(state, language, session, config, turnstile, (native, false)).await;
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
    let native_target = native.target(&session).await?;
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
        native_query: native.query(),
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
                        (&settings, selection),
                        (&session, native_target.as_deref()),
                    )
                    .await
                }
                None => Err(character::Error::InvalidCharacter),
            },
            None => {
                let session = session.clone();
                register::register_with(
                    &state.db,
                    input,
                    &page.config,
                    page.lang,
                    Some(source),
                    move |tx, account| {
                        Box::pin(async move {
                            session
                                .record_native_signup(tx, account, native_target.as_deref())
                                .await?;
                            Ok::<_, register::Error>(())
                        })
                    },
                )
                .await
                .map(|_| ())
                .map_err(Into::into)
            }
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
    recovery: super::verify::RecoveryActions,
) -> Result<Response, StatusCode> {
    Ok(super::verify::message(language, &session, "verify-inbox", StatusCode::OK, recovery).await)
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
/// Deployments set OTERYN_PUBLIC_ORIGIN and may override
/// OTERYN_TERMS_VERSION and OTERYN_PRIVACY_VERSION when publishing new documents.
/// Without a configured origin, browser requests carrying Origin remain refused.
pub fn configured(app: Router) -> Router {
    configured_with_origin(app, std::env::var("OTERYN_PUBLIC_ORIGIN").ok().as_deref())
}

pub(super) fn configured_with_origin(app: Router, origin: Option<&str>) -> Router {
    let consents = configured_consent(allows_placeholder_editions());
    let csrf = crate::csrf::CsrfConfig {
        trusted_origins: origin
            .and_then(oteryn_notify::smtp::public_origin)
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

#[cfg(test)]
#[test]
fn registration_preloads_the_heading_font() -> Result<(), Box<dyn std::error::Error>> {
    for language in [Language::En, Language::Pl] {
        let html = RegisterPage {
            lang: language.code(),
            language,
            csrf: String::new(),
            config: ConsentConfig::default(),
            email: String::new(),
            errors: BTreeMap::new(),
            character: None,
            character_invalid: false,
            turnstile: Widget::default(),
            native_query: String::new(),
        }
        .render()?;
        let head = html
            .split_once("</head>")
            .ok_or("missing registration head")?
            .0;
        let styles = head
            .find("rel=\"stylesheet\"")
            .ok_or("missing registration stylesheet")?;
        for subset in ["latin", "latin-ext"] {
            let link = format!(
                r#"<link rel="preload" as="font" type="font/woff2" crossorigin href="/static/fonts/cinzel-{subset}.woff2">"#
            );
            assert!(head[..styles].contains(&link));
        }
    }
    Ok(())
}
