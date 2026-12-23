//! HTTP router, layout and cross-cutting web concerns for the Oteryn portal.

#[cfg(test)]
#[path = "../../../test-support/rate_clock.rs"]
mod rate_clock;

pub mod observability;

use askama::Template;
use axum::{
    Router,
    extract::State,
    http::{HeaderName, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use sqlx::PgPool;
use tower_http::{
    limit::RequestBodyLimitLayer, services::ServeDir, set_header::SetResponseHeaderLayer,
    trace::TraceLayer,
};

/// Shares the landing page's absolute deadline with its browser and SQL layers.
#[derive(Clone, Copy, Debug)]
pub struct BoundedBrowserRead(pub tokio::time::Instant);

async fn bounded_browser_query<T>(
    pool: &PgPool,
    deadline: BoundedBrowserRead,
    query: impl AsyncFnOnce(&mut sqlx::PgConnection) -> Result<T, sqlx::Error>,
) -> Result<T, sqlx::Error> {
    use std::time::Duration;
    use tokio::time::Instant;
    browser_query_until(
        pool,
        deadline.0.min(Instant::now() + Duration::from_secs(1)),
        query,
    )
    .await
}

async fn browser_query_until<T>(
    pool: &PgPool,
    deadline: tokio::time::Instant,
    query: impl AsyncFnOnce(&mut sqlx::PgConnection) -> Result<T, sqlx::Error>,
) -> Result<T, sqlx::Error> {
    use std::time::Duration;
    oteryn_db::with_transaction_deadline(
        pool,
        deadline,
        Duration::from_millis(400),
        Duration::from_millis(750),
        async |tx| query(tx).await,
    )
    .await
}

/// Largest request body accepted by the public surface.
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Convert browser textarea line endings to LF before validating or persisting text.
pub fn normalize_textarea(value: &str) -> String {
    value.replace("\r\n", "\n").replace('\r', "\n")
}

/// Shared state for every handler. Modules add their own state through extension traits.
#[derive(Debug, Clone)]
pub struct AppState {
    /// PostgreSQL pool.
    pub db: PgPool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct RenderedPage;

/// Renders a template, answering 500 without leaking details when rendering fails.
pub fn render(template: &impl Template) -> Response {
    match template.render() {
        Ok(body) => {
            let mut response = Html(body).into_response();
            response.extensions_mut().insert(RenderedPage);
            response
        }
        Err(error) => {
            tracing::error!(%error, "template rendering failed");
            observability::ErrorOrigin::attach(
                "template_render",
                StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            )
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct RenderedFormRefusal;

/// Render a form refusal with its localized retry path and original HTTP status.
pub fn render_form_refusal(status: StatusCode, template: &impl Template) -> Response {
    let mut response = render(template);
    if response.extensions().get::<RenderedPage>().is_some() {
        *response.status_mut() = status;
        response.extensions_mut().insert(RenderedFormRefusal);
    }
    response
}

async fn home(request: axum::extract::Request) -> Response {
    let data = surface::home_data(&request, surface::Language::Pl);
    drop(request);
    oteryn_ui::home(&oteryn_ui::Chrome::default(), &surface::resolve(data).await)
}

async fn healthz() -> &'static str {
    "ok"
}

async fn readyz(State(state): State<AppState>) -> StatusCode {
    match oteryn_db::ping(&state.db).await {
        Ok(()) => StatusCode::OK,
        Err(error) => {
            tracing::warn!(%error, "database not ready");
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}

fn security_headers(router: Router, device_routes: Router) -> Router {
    let router = surface::finish(router);
    let router = router
        .layer(axum::middleware::from_fn(ratelimit::api_errors))
        .merge(device_routes);
    let headers: [(HeaderName, &'static str); 5] = [
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'self'; img-src 'self' data:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'",
        ),
        (
            header::STRICT_TRANSPORT_SECURITY,
            "max-age=63072000; includeSubDomains",
        ),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "strict-origin-when-cross-origin"),
        (
            HeaderName::from_static("permissions-policy"),
            "camera=(), microphone=(), geolocation=()",
        ),
    ];
    headers.into_iter().fold(router, |router, (name, value)| {
        router.layer(SetResponseHeaderLayer::if_not_present(
            name,
            HeaderValue::from_static(value),
        ))
    })
}

fn public_sessions(db: sqlx::PgPool, origin: Option<String>) -> session::SessionLayer {
    let mut sessions = session::SessionLayer::new(db);
    sessions.csrf.trusted_origins = origin.into_iter().collect();
    sessions
}

pub use oteryn_characters::services::configure_exchange as configure_character_services_exchange;

async fn submit_character_service(
    State(state): State<AppState>,
    axum::extract::Path((lang, character)): axum::extract::Path<(String, String)>,
    axum::Extension(session): axum::Extension<session::BrowserSession>,
    headers: axum::http::HeaderMap,
    axum::Form(fields): axum::Form<Vec<(String, String)>>,
) -> axum::response::Response {
    let actor = session.account_id().await;
    let session_hash = session.identity_hash().await;
    let recent = oteryn_characters::services::recent(&state.db, actor, &headers)
        .await
        .filter(|proof| {
            session_hash
                .as_deref()
                .is_some_and(|hash| proof.matches_session(hash))
        });
    oteryn_characters::services::submit(&state.db, actor, &character, &lang, recent, fields).await
}

/// Builds the public router. Module routers are merged here as their tasks land.
pub fn router(state: AppState, static_dir: &str) -> Router {
    router_with_entry_owners(state, static_dir, false)
}

/// The composed portal supplies its editorial start and typed download index routes.
pub fn router_with_portal_entry_points(state: AppState, static_dir: &str) -> Router {
    router_with_entry_owners(state, static_dir, true)
}

fn router_with_entry_owners(state: AppState, static_dir: &str, module_entry_pages: bool) -> Router {
    let device_routes = oteryn_gameauth::devices::routes(state.db.clone());
    let shared_limiter = ratelimit::RateLimiter::new(state.db.clone());
    let session_layer = public_sessions(
        state.db.clone(),
        oteryn_notify::smtp::configured_public_origin(),
    );
    let oauth_sessions = session_layer.clone();
    let login_enabled = oteryn_identity::login::enabled();
    // Web MFA proof for OAuth authorize: absent when MFA is not configured.
    let oauth_mfa = oteryn_identity::mfa::Mfa::configured(state.db.clone()).ok();
    let oauth_config = oteryn_gameauth::oauth::Config::from_env();
    let oauth_challenge = oteryn_gameauth::oauth::challenge::ChallengeConfig::from_env();
    let oauth_flags = (
        state.db.clone(),
        oauth_config.enabled,
        oauth_challenge.enabled,
    );
    let oauth_routes = oteryn_gameauth::oauth::browser_routes_with(
        state.db.clone(),
        oauth_config.clone(),
        oauth_challenge.clone(),
    )
    .route_layer(axum::middleware::from_fn(
        move |mut request: axum::extract::Request, next: axum::middleware::Next| {
            let oauth_mfa = oauth_mfa.clone();
            async move {
                use axum::response::IntoResponse;
                // Authorize is a browser GET. Negotiate before replacing the
                // session's post-login destination or preparing browser proof.
                if matches!(
                    *request.method(),
                    axum::http::Method::GET | axum::http::Method::HEAD
                ) && let Some(response) = public_http::html_refusal(&request)
                {
                    return response;
                }
                let Some(session) = request
                    .extensions()
                    .get::<session::BrowserSession>()
                    .cloned()
                else {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                };
                let language = request
                    .headers()
                    .get(axum::http::header::ACCEPT_LANGUAGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.split(',').next())
                    .filter(|v| v.trim().split(['-', ';']).next() == Some("en"))
                    .map_or("pl", |_| "en")
                    .to_owned();
                let account = session.account_id().await;
                let authorize_get = request.method() == axum::http::Method::GET
                    && request.uri().path() == "/oauth/authorize";
                // A guest page uses no token here. Its session starts below, only
                // for a request that continues to sign-in.
                let csrf = if account.is_some() {
                    match session.csrf_token().await {
                        Ok(v) => v,
                        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
                    }
                } else {
                    String::new()
                };
                let mut mfa_grant_hash = None;
                if let (Some(account), Some(mfa)) = (account, &oauth_mfa) {
                    let key =
                        session::SessionKey::<String>::new(oteryn_identity::mfa::SESSION_GRANT_KEY);
                    if let Ok(Some(grant)) = session.get(key).await
                        && mfa.satisfied(account, &grant).await.unwrap_or(false)
                    {
                        mfa_grant_hash = Some(oteryn_identity::mfa::digest(&grant));
                        request
                            .extensions_mut()
                            .insert(oteryn_gameauth::oauth::MfaSession { account });
                    }
                }
                if let Some(session_hash) = session.identity_hash().await {
                    request
                        .extensions_mut()
                        .insert(oteryn_gameauth::oauth::BrowserProof {
                            session_hash,
                            mfa_grant_hash,
                        });
                }
                request
                    .extensions_mut()
                    .insert(oteryn_gameauth::oauth::Browser {
                        account,
                        csrf,
                        language,
                        login_enabled,
                    });
                let mut response = next.run(request).await;
                if let Some(pending) = response
                    .extensions_mut()
                    .remove::<oteryn_gameauth::oauth::PendingLogin>()
                {
                    let stored = if authorize_get && pending.step_up.is_none() {
                        session
                            .start_native_login(pending.id, &pending.target)
                            .await
                    } else {
                        session
                            .store_native_login(pending.id, &pending.target, pending.step_up)
                            .await
                    };
                    if stored.is_err() {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                }
                response
            }
        },
    ))
    .route_layer(axum::middleware::from_fn_with_state(
        oauth_sessions,
        session::middleware,
    ))
    .merge(oteryn_gameauth::oauth::token_routes_with(
        state.db.clone(),
        oauth_config,
        oauth_challenge,
    ))
    .route_layer(axum::middleware::from_fn_with_state(
        oauth_flags,
        oauth_policy,
    ))
    .route_layer(TraceLayer::new_for_http().make_span_with(request_span))
    .route_layer(axum::middleware::from_fn(
        oteryn_gameauth::oauth::secure_response,
    ));
    let profile_routes = get(
        |State(state): State<AppState>,
         axum::Extension(session): axum::Extension<session::BrowserSession>,
         axum::Extension(lang): axum::Extension<Language>,
         axum::extract::Path(name): axum::extract::Path<String>| async move {
            if std::env::var("OTERYN_CHARACTER_PROFILES_ENABLED").as_deref() != Ok("true") {
                return StatusCode::NOT_FOUND.into_response();
            }
            match session.csrf_token().await {
                Ok(csrf) => {
                    oteryn_characters::profile::edit(
                        &state.db,
                        session.account_id().await,
                        lang.code(),
                        &name,
                        &csrf,
                    )
                    .await
                }
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        },
    )
    .on(
        axum::routing::MethodFilter::POST.or(axum::routing::MethodFilter::PUT),
        |State(state): State<AppState>,
         axum::Extension(session): axum::Extension<session::BrowserSession>,
         axum::Extension(lang): axum::Extension<Language>,
         axum::extract::Path(name): axum::extract::Path<String>,
         axum::Extension(limiter): axum::Extension<ratelimit::RateLimiter>,
         source: Option<ratelimit::ClientSource>,
         body: axum::body::Bytes| async move {
            let account = session.account_id().await;
            if std::env::var("OTERYN_CHARACTER_PROFILES_ENABLED").as_deref() == Ok("true")
                && let Some(account) = account
            {
                if let Err(response) = oteryn_characters::profile::authorize_update(
                    &state.db,
                    account,
                    lang.code(),
                    &name,
                )
                .await
                {
                    return *response;
                }
                let Some(ratelimit::ClientSource(source)) = source else {
                    return ratelimit::Denial::Unavailable.response(lang, false);
                };
                let mut keys = ratelimit::Keys::source(source);
                keys.account = Some(account.to_string());
                if let Err(error) = limiter
                    .check(ratelimit::NamedPolicy::CharacterProfileUpdate, &[keys])
                    .await
                {
                    return error.response(lang, false);
                }
            }
            let csrf = session.existing_csrf_token().await.unwrap_or_default();
            let browser = account.zip(session.identity_hash().await);
            oteryn_characters::profile::update(&state.db, browser, lang.code(), &name, body, &csrf)
                .await
        },
    );
    type BadgeService = std::sync::Arc<
        oteryn_characters::badges::Service<oteryn_characters::badges::LocalEvidence>,
    >;
    let badge_routes = get(
        |State(state): State<AppState>,
         badges: Option<axum::Extension<BadgeService>>,
         axum::Extension(session): axum::Extension<session::BrowserSession>,
         axum::Extension(lang): axum::Extension<Language>| async move {
            let service = badges.map(|b| b.0).unwrap_or_else(|| {
                std::sync::Arc::new(oteryn_characters::badges::http::configured(state.db))
            });
            oteryn_characters::badges::http::show(
                &service,
                session.account_id().await,
                lang.code(),
                session.csrf_token().await,
            )
            .await
        },
    )
    .post(
        |State(state): State<AppState>,
         badges: Option<axum::Extension<BadgeService>>,
         axum::Extension(session): axum::Extension<session::BrowserSession>,
         axum::Extension(lang): axum::Extension<Language>,
         axum::Form(fields): axum::Form<Vec<(String, String)>>| async move {
            let service = badges.map(|b| b.0).unwrap_or_else(|| {
                std::sync::Arc::new(oteryn_characters::badges::http::configured(state.db))
            });
            let account = session.account_id().await;
            oteryn_characters::badges::http::save(
                &service,
                account,
                lang.code(),
                fields,
                move |tx| Box::pin(async move { session.live_in(tx).await }),
            )
            .await
        },
    );
    let router = Router::new()
        .route("/", get(home))
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .merge(surface::module_router())
        .merge(surface::module_routes(module_entry_pages))
        .merge(oteryn_identity::abuse::http::routes(state.db.clone()))
        .merge(oteryn_characters::overview::display_routes(state.db.clone(), |session: session::BrowserSession| async move { let (Some(account), Some(hash)) = (session.account_id().await, session.identity_hash().await) else { return Ok(None); }; Ok(Some(oteryn_characters::overview::DisplaySession { account, hash, csrf: session.csrf_token().await? })) }, RenderedPage))
        .route("/{lang}/account/consents", get(|State(state): State<AppState>, axum::extract::Path(lang): axum::extract::Path<String>, axum::Extension(session): axum::Extension<session::BrowserSession>, config: Option<axum::Extension<oteryn_identity::consents::OptionalConfig>>, flags: Option<axum::Extension<oteryn_identity::consents::FeatureFlags>>, chrome: Option<axum::Extension<oteryn_ui::Chrome>>| async move {
            let mut config = config.map(|c| c.0).unwrap_or_else(oteryn_identity::consents::OptionalConfig::configured);
            config.enabled |= flags.is_some_and(|flags| flags.contains(oteryn_identity::consents::FEATURE));
            let account = session.account_id().await;
            let chrome = chrome.as_ref().map(|axum::Extension(chrome)| chrome);
            if account.is_none() || !config.enabled {
                return oteryn_identity::consents::http::show(&state.db, &config, account, &lang, "", chrome).await;
            }
            match session.csrf_token().await {
                Ok(csrf) => oteryn_identity::consents::http::show(&state.db, &config, session.account_id().await, &lang, &csrf, chrome).await,
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }).post(|State(state): State<AppState>, axum::extract::Path(lang): axum::extract::Path<String>, axum::Extension(session): axum::Extension<session::BrowserSession>, config: Option<axum::Extension<oteryn_identity::consents::OptionalConfig>>, flags: Option<axum::Extension<oteryn_identity::consents::FeatureFlags>>, axum::Form(input): axum::Form<oteryn_identity::consents::http::Input>| async move {
            let mut config = config.map(|c| c.0).unwrap_or_else(oteryn_identity::consents::OptionalConfig::configured);
            config.enabled |= flags.is_some_and(|flags| flags.contains(oteryn_identity::consents::FEATURE));
            let csrf = match session.csrf_token().await {
                Ok(csrf) => csrf,
                Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            };
            oteryn_identity::consents::http::submit(&state.db, &config, session.account_id().await, &lang, input, &csrf).await
        }))
        .merge(register::configured_routes(state.db.clone()))
        .merge(verify::routes())
        .merge(
            oteryn_identity::recovery_key_http::routes(state.db.clone()).route_layer(
                axum::middleware::from_fn_with_state(
                    ratelimit::RateLimiter::new(state.db.clone()),
                    |State(default_limiter): State<ratelimit::RateLimiter>,
                     axum::Extension(session): axum::Extension<session::BrowserSession>,
                     axum::Extension(language): axum::Extension<Language>,
                     mut request: axum::extract::Request,
                     next: axum::middleware::Next| async move {
                        let limiter = request.extensions().get::<ratelimit::RateLimiter>().cloned().unwrap_or(default_limiter);
                        let enabled = oteryn_identity::recovery_key::Enabled::for_browser(
                            request.extensions().get::<oteryn_identity::recovery_key::FeatureFlags>(),
                        );
                        if !enabled.0 {
                            return StatusCode::NOT_FOUND.into_response();
                        }
                        if matches!(*request.method(), axum::http::Method::GET | axum::http::Method::HEAD)
                            && let Some(response) = public_http::html_refusal(&request)
                        {
                            return response;
                        }
                        request.extensions_mut().insert(enabled);
                        let account = session.account_id().await;
                        let csrf = match session.csrf_token().await {
                            Ok(token) => token,
                            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
                        };
                        let peer = request
                            .extensions()
                            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
                            .copied();
                        let source = peer.ok_or(ratelimit::Denial::Unavailable).and_then(|peer| {
                            limiter.trusted_proxies.client_ip(peer.0, request.headers())
                        });
                        let managing = request.uri().path().contains("/account/");
                        let flash_key =
                            session::SessionKey::<String>::new("identity.recovery_key_flash");
                        let notice = match session.get(flash_key.clone()).await {
                            Ok(value) => value.unwrap_or_default(),
                            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
                        };
                        if !notice.is_empty()
                            && session
                                .set(flash_key.clone(), &String::new())
                                .await
                                .is_err()
                        {
                            return StatusCode::SERVICE_UNAVAILABLE.into_response();
                        }
                        let chrome = request.extensions().get::<oteryn_ui::Chrome>().cloned().unwrap_or_default();
                        request.extensions_mut().insert(
                            oteryn_identity::recovery_key_http::BrowserContext {
                                chrome,
                                account,
                                csrf,
                                notice,
                                flash: std::sync::Arc::new(move |key, recovered| {
                                    let session = session.clone();
                                    let flash_key = flash_key.clone();
                                    Box::pin(async move {
                                        if recovered.is_some() && (account.is_none() || account == recovered) {
                                            return session
                                                .retire_with(flash_key, key.to_owned())
                                                .await
                                                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE.into_response());
                                        }
                                        session
                                            .set(flash_key.clone(), &key.to_owned())
                                            .await
                                            .map_err(|_| {
                                                StatusCode::SERVICE_UNAVAILABLE.into_response()
                                            })
                                    })
                                }),
                                language: language.code(),
                                rate: std::sync::Arc::new(move |email| {
                                    let limiter = limiter.clone();
                                    Box::pin(async move {
                                        let source = source
                                            .map_err(|error| error.response(language, false))?;
                                        let mut keys = ratelimit::Keys::source(source);
                                        keys.email = Some(email);
                                        keys.account = account.map(|id| id.to_string());
                                        let result = if managing {
                                            limiter.check(ratelimit::NamedPolicy::IdentityRecoveryKeyManage, &[keys]).await
                                        } else {
                                            limiter.check_recovery_submission(keys).await
                                        };
                                        result
                                            .map_err(|error| error.response(language, false))
                                    })
                                }),
                            },
                        );
                        next.run(request).await
                    },
                ),
            ),
        )
        .route(
            "/account",
            get(
                |State(state): State<AppState>,
                 axum::Extension(session): axum::Extension<session::BrowserSession>,
                 axum::Extension(lang): axum::Extension<Language>,
                 readers: Option<axum::Extension<oteryn_characters::overview::Readers>>| async move {
                    let mut response = oteryn_characters::overview::show_with_readers(
                        &state.db,
                        session.account_id().await,
                        lang.code(),
                        oteryn_identity::navigation::overview_enabled(),
                        oteryn_characters::overview::configured_projection(),
                        readers.as_deref(),
                    )
                    .await;
                    response.headers_mut().insert(
                        axum::http::header::CACHE_CONTROL,
                        axum::http::HeaderValue::from_static("no-store"),
                    );
                    response
                },
            ),
        )
        .route("/account/badges", badge_routes.clone())
        .route("/en/account/badges", badge_routes.clone())
        .route("/pl/account/badges", badge_routes)
        .route("/account/characters/{name}/profile", profile_routes.clone())
        .route(
            "/pl/account/characters/{name}/profile",
            profile_routes.clone(),
        )
        .route("/en/account/characters/{name}/profile", profile_routes)
        .route("/{lang}/account/characters/{character}/services", get(|State(state): State<AppState>, axum::extract::Path((lang, character)): axum::extract::Path<(String, String)>, axum::Extension(session): axum::Extension<session::BrowserSession>| async move { oteryn_characters::services::show(&state.db, session.account_id().await, &character, &lang, session.csrf_token().await.unwrap_or_default()).await }).post(submit_character_service))
        .route_layer(axum::middleware::from_fn_with_state(
            state.db.clone(),
            oteryn_identity::abuse::http::protect,
        ))
        .merge(oteryn_characters::create_web::configured_router(
            state.db.clone(),
            |session: session::BrowserSession, action| async move {
                use oteryn_characters::create_web::{BrowserContext, Flash, SessionAction};
                let key = || session::SessionKey::<Option<Flash>>::new("character-create-flash");
                let flash = match action {
                    SessionAction::Peek => None,
                    SessionAction::Take => {
                        let flash = session.get(key()).await?.flatten();
                        if flash.is_some() {
                            session.set(key(), &None::<Flash>).await?;
                        }
                        flash
                    }
                    SessionAction::Store(flash) => {
                        session.set(key(), &Some(flash)).await?;
                        None
                    }
                };
                let account_id = session.account_id().await;
                let csrf_token = if account_id.is_some() {
                    session.csrf_token().await?
                } else {
                    String::new()
                };
                Ok(BrowserContext {
                    account_id,
                    session_hash: session.identity_hash().await,
                    csrf_token,
                    flash,
                })
            },
        ))
        .route_layer(axum::middleware::from_fn_with_state(
            session_layer,
            session::middleware,
        ))
        .merge(surface::shop_fallback_routes())
        // Static page dependencies must not refresh a browser session.
        .nest_service("/static", ServeDir::new(static_dir))
        .method_not_allowed_fallback(|| async { StatusCode::METHOD_NOT_ALLOWED })
        .fallback(redirects::redirect)
        .merge(oteryn_gameauth::runtime::routes(state.db.clone()))
        .merge(oteryn_gameauth::scopes::routes(state.db.clone()))
        .with_state(state)
        .layer(RequestBodyLimitLayer::new(MAX_BODY_BYTES))
        .layer(axum::middleware::from_fn(drain_oversized_http1_body))
        .layer(TraceLayer::new_for_http().make_span_with(request_span));
    let router = router
        .layer(axum::middleware::from_fn(resolve_client_ip))
        .layer(axum::middleware::from_fn(verify::protect_token));
    security_headers(router, device_routes)
        // OAuth keeps its protocol envelopes outside the site error renderer.
        .merge(oauth_routes)
        .layer(axum::middleware::from_fn_with_state(
            shared_limiter,
            ratelimit::supply,
        ))
}

async fn oauth_policy(
    State((pool, enabled, challenge_enabled)): State<(PgPool, bool, bool)>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if matches!(
        request.uri().path(),
        "/oauth/authorize" | "/oauth/token" | "/oauth/challenge"
    ) {
        if !enabled {
            return StatusCode::NOT_FOUND.into_response();
        }
        let Some(limiter) = request
            .extensions()
            .get::<ratelimit::RateLimiter>()
            .cloned()
        else {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        };
        let Some(peer) = request
            .extensions()
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        else {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        };
        let source = match limiter.trusted_proxies.client_ip(peer.0, request.headers()) {
            Ok(v) => v,
            Err(e) => return e.response(Language::Pl, true),
        };
        // OTERYN_NATIVE_LOGIN_CHALLENGE_V1 counts token attempts itself
        // and challenges past 20 a minute; the hard cap on its token
        // and challenge routes sits above that, so a challenged client
        // can still complete the check and retry.
        let policy = if request.uri().path() != "/oauth/authorize" && challenge_enabled {
            ratelimit::NamedPolicy::OAuthChallengeSource
        } else {
            ratelimit::NamedPolicy::IdentityLoginSource
        };
        if let Err(e) = limiter
            .check(policy, &[ratelimit::Keys::source(source)])
            .await
        {
            // The limiter already accounts for refusals. Only traffic admitted
            // to an OAuth handler can produce a durable refusal audit event.
            return e.response(Language::Pl, true);
        }
    }
    // The token route's only 403 is the challenge envelope, audited in
    // the transaction that issued it; an outer audit failure must not
    // replace it with a 503.
    let challenge_required = request.uri().path() == "/oauth/token";
    let response = next.run(request).await;
    let challenge_required = challenge_required && response.status() == StatusCode::FORBIDDEN;
    if (response.status().is_client_error() || response.status().is_server_error())
        && !challenge_required
        && oteryn_gameauth::oauth::audit(&pool, None, "oauth_http_refused")
            .await
            .is_err()
    {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    response
}

/// Resolves the browser client address once, through the same trusted-proxy
/// policy as the registration form limiter, for budgets owned by other crates
/// (`oteryn_identity::abuse`). A malformed forwarding chain from a trusted proxy
/// is refused here; without a socket peer the request passes unchanged and the
/// consumer refuses it.
async fn resolve_client_ip(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let Some(axum::extract::ConnectInfo(peer)) = request
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .copied()
    else {
        return next.run(request).await;
    };
    let proxies = match request.extensions().get::<ratelimit::RateLimiter>() {
        Some(limiter) => limiter.trusted_proxies.clone(),
        // Invalid deployment proxy configuration fails closed.
        None => match ratelimit::TrustedProxies::configured() {
            Ok(proxies) => proxies,
            Err(denial) => return denial.response(Language::Pl, false),
        },
    };
    match proxies.client_ip(peer, request.headers()) {
        Ok(ip) => {
            request
                .extensions_mut()
                .insert(oteryn_identity::abuse::http::ClientIp(ip));
            next.run(request).await
        }
        Err(denial) => denial.response(Language::Pl, false),
    }
}

// Raw query strings and compatibility path segments can carry bearer credentials.
// Unmatched routes deliberately have no path field.
fn request_span(request: &axum::http::Request<axum::body::Body>) -> tracing::Span {
    let route = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map_or("<unmatched>", axum::extract::MatchedPath::as_str);
    tracing::debug_span!("request", method = %request.method(), route, version = ?request.version())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use tower::ServiceExt;

    fn app() -> Result<Router, sqlx::Error> {
        let db = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
        Ok(router(AppState { db }, "static"))
    }

    async fn resolved(
        limiter: Option<ratelimit::RateLimiter>,
        peer: &str,
        forwarded: Option<&str>,
    ) -> Result<(StatusCode, String), Box<dyn std::error::Error>> {
        let mut app = Router::new()
            .route(
                "/",
                axum::routing::get(|request: axum::extract::Request| async move {
                    request
                        .extensions()
                        .get::<oteryn_identity::abuse::http::ClientIp>()
                        .map(|ip| ip.0.to_string())
                        .unwrap_or_default()
                }),
            )
            .layer(axum::middleware::from_fn(resolve_client_ip));
        if let Some(limiter) = limiter {
            app = app.layer(axum::Extension(limiter));
        }
        let mut request = Request::get("/").extension(axum::extract::ConnectInfo(
            peer.parse::<std::net::SocketAddr>()?,
        ));
        if let Some(forwarded) = forwarded {
            request = request.header("x-forwarded-for", forwarded);
        }
        let response = app.oneshot(request.body(Body::empty())?).await?;
        let status = response.status();
        let body = to_bytes(response.into_body(), 64 * 1024).await?;
        Ok((status, String::from_utf8(body.to_vec())?))
    }

    #[tokio::test]
    async fn oauth_source_refusals_do_not_write_audit_rows()
    -> Result<(), Box<dyn std::error::Error>> {
        let db = auth_test_database::Database::open()
            .await?
            .ok_or("PostgreSQL required")?;
        let pool = &db.pool;
        let mut limiter = ratelimit::RateLimiter::new(pool.clone());
        limiter.trusted_proxies = ratelimit::TrustedProxies::parse("192.0.2.10")?;
        let peer: std::net::SocketAddr = "192.0.2.10:443".parse()?;
        let app = oteryn_gameauth::oauth::token_routes_with(
            pool.clone(),
            oteryn_gameauth::oauth::Config {
                enabled: true,
                ..Default::default()
            },
            Default::default(),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            (pool.clone(), true, false),
            oauth_policy,
        ))
        .layer(axum::Extension(limiter.clone()));
        let request = |forwarded: &str| {
            Request::post("/oauth/token")
                .extension(axum::extract::ConnectInfo(peer))
                .header("x-forwarded-for", forwarded)
                .body(Body::empty())
        };
        let events = || {
            sqlx::query_scalar::<_, String>(
                "SELECT event FROM oauth_security_events ORDER BY event",
            )
            .fetch_all(pool)
        };
        let malformed = app.clone().oneshot(request("malformed")?).await?;
        assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
        assert!(events().await?.is_empty());

        let source = "198.51.100.4";
        let admitted = app.clone().oneshot(request(source)?).await?;
        assert_eq!(admitted.status(), StatusCode::BAD_REQUEST);
        let audited = events().await?;
        assert!(audited.iter().any(|event| event == "oauth_http_refused"));

        let policy = ratelimit::NamedPolicy::IdentityLoginSource;
        let keys = [ratelimit::Keys::source(source.parse()?)];
        for _ in 1..policy.limit() {
            limiter.check(policy, &keys).await?;
        }
        for _ in 0..3 {
            let response = app.clone().oneshot(request(source)?).await?;
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
            assert!(
                response.headers()[header::RETRY_AFTER]
                    .to_str()?
                    .parse::<u64>()?
                    > 0
            );
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        }
        assert_eq!(events().await?, audited);
        db.close().await
    }

    #[tokio::test]
    async fn client_ip_follows_only_configured_trusted_proxies()
    -> Result<(), Box<dyn std::error::Error>> {
        // Without configured proxies a forwarding header is ignored.
        assert_eq!(
            resolved(None, "10.0.0.1:443", Some("203.0.113.7")).await?,
            (StatusCode::OK, "10.0.0.1".to_owned())
        );
        let db = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
        let mut limiter = ratelimit::RateLimiter::new(db);
        limiter.trusted_proxies = ratelimit::TrustedProxies::parse("10.0.0.1")?;
        assert_eq!(
            resolved(Some(limiter.clone()), "10.0.0.1:443", Some("203.0.113.7")).await?,
            (StatusCode::OK, "203.0.113.7".to_owned())
        );
        // An untrusted peer cannot choose its budget key.
        assert_eq!(
            resolved(
                Some(limiter.clone()),
                "198.51.100.4:443",
                Some("203.0.113.7")
            )
            .await?,
            (StatusCode::OK, "198.51.100.4".to_owned())
        );
        // A malformed chain from a trusted proxy is refused.
        assert_eq!(
            resolved(Some(limiter), "10.0.0.1:443", Some("not-an-ip"))
                .await?
                .0,
            StatusCode::BAD_REQUEST
        );
        Ok(())
    }

    #[tokio::test]
    async fn health_answers_ok_with_security_headers() -> Result<(), Box<dyn std::error::Error>> {
        let response = app()?
            .oneshot(Request::get("/healthz").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff"
        );
        assert!(
            response
                .headers()
                .contains_key(header::CONTENT_SECURITY_POLICY)
        );
        Ok(())
    }

    #[tokio::test]
    async fn home_renders_the_layout() -> Result<(), Box<dyn std::error::Error>> {
        let response = app()?
            .oneshot(Request::get("/").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let location = response.headers()[header::LOCATION].to_str()?;
        let response = app()?
            .oneshot(Request::get(location).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), MAX_BODY_BYTES).await?;
        let html = String::from_utf8(body.to_vec())?;
        assert!(html.contains("<html lang=\"pl\" data-theme=\"dark\">"));
        assert!(html.contains("<h1 id=\"hero-title\">Strona główna</h1>"));
        assert!(html.contains("<h2>Aktualności</h2>"));
        Ok(())
    }

    #[tokio::test]
    async fn unknown_route_is_not_found() -> Result<(), Box<dyn std::error::Error>> {
        let response = app()?
            .oneshot(Request::get("/missing").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        Ok(())
    }
}

pub mod entry_points;
mod public_http;
pub use public_http::secure_public;
pub mod html {
    pub use super::public_http::html_get as get;
}
mod surface;

pub use surface::{
    CspNonce, HomeFeed, HomeFuture, Language, WebOptions, document_language, module_router,
    negotiate, router_with_options,
};

/// Dedicated internal listener surface; the TLS adapter supplies verified peers.
pub fn internal_character_router(
    projection: oteryn_characters::lcfa::Projection,
    identities: std::sync::Arc<oteryn_internal_api::guard::IdentityMap>,
) -> Router {
    oteryn_characters::lcfa::router(projection, identities)
}

pub mod csrf;
pub mod session;
pub mod staff_host;

pub mod ratelimit;
pub mod redirects;
#[path = "routes/register.rs"]
pub mod register;
pub mod seo;
#[path = "routes/verify.rs"]
pub mod verify;

pub mod search;
/// Compose both command versions and restore on the dedicated verified TLS listener.
pub async fn internal_character_services_router(
    services: oteryn_characters::services::Services,
    restore_settings: oteryn_characters::restore::Settings,
    store_reconciliation: Option<
        std::sync::Arc<dyn oteryn_characters::restore::StoreReconciliation>,
    >,
    enforcement_exchange: Option<oteryn_characters::restore::EnforcementExchange>,
    command_settings: oteryn_characters::commands::Settings,
    identities: std::sync::Arc<oteryn_internal_api::guard::IdentityMap>,
) -> Router {
    oteryn_characters::services::router_with_restore(
        services,
        restore_settings,
        store_reconciliation,
        enforcement_exchange,
        command_settings,
        identities,
    )
    .await
}

/// Shared request chrome adapter for startup composition.
pub mod chrome;

pub mod favicon;

#[cfg(test)]
mod trace_tests;

pub mod decoration;

pub mod test_notice;

#[cfg(test)]
#[path = "routes/verify_budget_db.rs"]
mod auth_test_database;

// Only drain uploads that are reasonably close to the public limit.
const MAX_REJECTED_BODY_DRAIN_BYTES: usize = 2 * MAX_BODY_BYTES;

async fn drain_oversized_http1_body(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    use axum::http::Version;
    use http_body::Body as _;
    use std::{future::poll_fn, pin::Pin, time::Duration};

    if matches!(request.version(), Version::HTTP_10 | Version::HTTP_11)
        && !request.headers().contains_key(header::EXPECT)
        && let Some(length) = request
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()?.parse::<usize>().ok())
        && (MAX_BODY_BYTES + 1..=MAX_REJECTED_BODY_DRAIN_BYTES).contains(&length)
    {
        // Give a client already writing the upload a chance to finish before
        // the 413 closes its connection. Keep Content-Length so the existing
        // limit still rejects the request without invoking the route.
        let body = request.body_mut();
        let _ = tokio::time::timeout(Duration::from_secs(1), async {
            let mut remaining = length;
            while remaining > 0 {
                let Some(Ok(frame)) = poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await
                else {
                    break;
                };
                let Ok(data) = frame.into_data() else {
                    break;
                };
                remaining = remaining.saturating_sub(data.len());
            }
        })
        .await;
    }
    next.run(request).await
}

#[cfg(test)]
#[tokio::test]
async fn oversized_http1_upload_is_drained_before_rejection()
-> Result<(), Box<dyn std::error::Error>> {
    use axum::{body::Body, http::Request};
    use std::{
        pin::Pin,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Context, Poll},
    };
    use tower::ServiceExt;

    struct Upload {
        remaining: usize,
        consumed: Arc<AtomicUsize>,
    }

    impl http_body::Body for Upload {
        type Data = axum::body::Bytes;
        type Error = std::convert::Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
            let len = self.remaining.min(16 * 1024);
            if len == 0 {
                return Poll::Ready(None);
            }
            self.remaining -= len;
            self.consumed.fetch_add(len, Ordering::Relaxed);
            Poll::Ready(Some(Ok(http_body::Frame::data(vec![0; len].into()))))
        }
    }

    let app = router(
        AppState {
            db: oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?,
        },
        "static",
    );
    for (length, expect_continue, expected_consumed) in [
        (MAX_BODY_BYTES + 1, false, MAX_BODY_BYTES + 1),
        (MAX_REJECTED_BODY_DRAIN_BYTES + 1, false, 0),
        (MAX_BODY_BYTES + 1, true, 0),
    ] {
        let consumed = Arc::new(AtomicUsize::new(0));
        let mut request = Request::post("/en/").header(header::CONTENT_LENGTH, length);
        if expect_continue {
            request = request.header(header::EXPECT, "100-continue");
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::new(Upload {
                remaining: length,
                consumed: Arc::clone(&consumed),
            }))?)
            .await?;
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(consumed.load(Ordering::Relaxed), expected_consumed);
    }
    Ok(())
}
