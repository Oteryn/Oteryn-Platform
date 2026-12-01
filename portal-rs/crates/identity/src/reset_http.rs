//! Browser composition adapter; session middleware owns CSRF validation.
use crate::login_http::{TurnstileAdmission, TurnstileForm};
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{ConnectInfo, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use oteryn_identity::{
    abuse::turnstile::Widget,
    login,
    recovery_key::{Enabled, Error as KeyError},
    reset::{self, DeliveryConfig, DeliveryKey, Input},
};
use oteryn_web::{
    Language,
    chrome::TurnstileCsp,
    ratelimit::{Denial, Keys, NamedPolicy, RateLimiter},
    session::{self, BrowserSession, SessionKey, SessionLayer},
};
use serde::Deserialize;
use sqlx::PgPool;
use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

pub fn configured_router(pool: PgPool) -> Router {
    let Some(key) = DeliveryKey::configured_for_completion() else {
        return Router::new();
    };
    let delivery = DeliveryConfig::configured().ok().flatten();
    let mut sessions = SessionLayer::new(pool.clone());
    let origin = delivery
        .as_ref()
        .map(|config| config.origin.clone())
        .or_else(|| DeliveryConfig::configured_origin().ok());
    sessions.csrf.trusted_origins = origin.into_iter().collect();
    let reissue = Enabled(std::env::var("OTERYN_ACCOUNT_RECOVERY_KEYS").as_deref() == Ok("true"));
    router(
        pool,
        key,
        sessions,
        reissue,
        delivery.is_some(),
        login::enabled(),
    )
}
fn router(
    pool: PgPool,
    key: DeliveryKey,
    sessions: SessionLayer,
    reissue: Enabled,
    request_enabled: bool,
    login_enabled: bool,
) -> Router {
    let limiter = RateLimiter::new(pool.clone());
    let mut routes = Router::new().route("/reset-password", get(show_reset).post(submit_reset));
    if request_enabled {
        routes = routes.route("/forgot-password", axum::routing::post(submit_forgot));
    }
    for prefix in ["/pl", "/en"] {
        if request_enabled {
            routes = routes.route(
                &format!("{prefix}/forgot-password"),
                get(forgot).post(submit_forgot),
            );
        }
        routes = routes
            .route(
                &format!("{prefix}/reset-password"),
                get(show_reset).post(submit_reset),
            )
            .route(
                &format!("{prefix}/reset-password/{{token}}"),
                get(show_link),
            );
        if reissue.0 {
            routes = routes
                .route(
                    &format!("{prefix}/reset-password/reissue/start"),
                    axum::routing::post(start_reissue),
                )
                .route(
                    &format!("{prefix}/reset-password/reissue/confirm"),
                    axum::routing::post(confirm_reissue),
                );
        }
    }
    let routes = routes
        .route_layer(axum::middleware::from_fn_with_state(
            pool.clone(),
            crate::login_http::turnstile_submission,
        ))
        .route_layer(axum::middleware::from_fn_with_state(
            sessions,
            session::middleware,
        ))
        .layer(Extension(RecoveryState {
            pool: pool.clone(),
            key,
            reissue,
            request_enabled,
            login_enabled,
        }))
        .layer(axum::middleware::from_fn_with_state(
            limiter,
            oteryn_web::ratelimit::supply,
        ))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(16 * 1024))
        .layer(axum::middleware::from_fn_with_state(
            RefusalAudit {
                pool,
                last_sample: Arc::default(),
            },
            audit_refusals,
        ));
    let routes = if request_enabled {
        routes.route("/forgot-password", get(oteryn_web::redirects::redirect))
    } else {
        routes
    };
    oteryn_web::ratelimit::finish_routes(routes)
}
#[derive(Template)]
#[template(
    path = "account/reset/page.html",
    config = "../../templates/account/reset/askama.toml"
)]
struct Page {
    lang: &'static str,
    language: Language,
    csrf: String,
    token: String,
    email: String,
    reset: bool,
    reissue: bool,
    notice: bool,
    failed: bool,
    breached: bool,
    login_enabled: bool,
    turnstile: Widget,
}
impl Page {
    fn text(&self, key: &str) -> String {
        text(self.language, key)
    }
}
pub fn text(language: Language, key: &str) -> String {
    if !key.starts_with("reset-") {
        return language.text(key);
    }
    let source = if language == Language::En {
        include_str!("../../../templates/account/reset/en.ftl")
    } else {
        include_str!("../../../templates/account/reset/pl.ftl")
    };
    let Ok(resource) = fluent_bundle::FluentResource::try_new(source.to_owned()) else {
        return String::new();
    };
    let Ok(locale) = language.code().parse::<unic_langid::LanguageIdentifier>() else {
        return String::new();
    };
    let mut bundle = fluent_bundle::FluentBundle::new(vec![locale]);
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
const NOTICE: SessionKey<bool> = SessionKey::new("reset_notice");
const FAILED: SessionKey<bool> = SessionKey::new("reset_failed");
const BREACHED: SessionKey<bool> = SessionKey::new("reset_breached");
async fn page(
    language: Language,
    session: BrowserSession,
    reset: bool,
    token: String,
    email: String,
    state: &RecoveryState,
    turnstile: Widget,
) -> Result<Response, StatusCode> {
    let (notice, failed, breached) = if turnstile.error.is_empty() {
        let notice = session
            .get(NOTICE)
            .await
            .map_err(unavailable)?
            .unwrap_or(false);
        let failed = session
            .get(FAILED)
            .await
            .map_err(unavailable)?
            .unwrap_or(false);
        let breached = session
            .get(BREACHED)
            .await
            .map_err(unavailable)?
            .unwrap_or(false);
        session.set(NOTICE, &false).await.map_err(unavailable)?;
        session.set(FAILED, &false).await.map_err(unavailable)?;
        session.set(BREACHED, &false).await.map_err(unavailable)?;
        (notice, failed, breached)
    } else {
        (false, false, false)
    };
    let page = Page {
        lang: language.code(),
        language,
        csrf: session.csrf_token().await.map_err(unavailable)?,
        reissue: state.reissue.0 && reset::valid_token(&token),
        token,
        email,
        reset,
        notice,
        failed,
        breached,
        login_enabled: state.login_enabled,
        turnstile,
    };
    let mut response = private_response(oteryn_web::render(&page));
    TurnstileCsp::mark(&mut response, &page.turnstile);
    if !page.turnstile.error.is_empty() && response.status() == StatusCode::OK {
        *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
    }
    Ok(response)
}
fn private_response(mut response: Response) -> Response {
    use axum::http::{HeaderValue, header};
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}
fn unavailable(_: sqlx::Error) -> StatusCode {
    StatusCode::SERVICE_UNAVAILABLE
}
async fn forgot(
    Extension(state): Extension<RecoveryState>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    (Extension(nonce), verifier, rejection): TurnstileForm,
) -> Result<Response, StatusCode> {
    page(
        language,
        session,
        false,
        String::new(),
        String::new(),
        &state,
        Widget::new(
            verifier.as_deref(),
            Some(&nonce.0),
            rejection.is_some(),
            language.code(),
        ),
    )
    .await
}
#[derive(Default, Deserialize)]
#[serde(default)]
struct Link {
    email: String,
    token: String,
}
async fn show_reset(
    Extension(state): Extension<RecoveryState>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    Query(link): Query<Link>,
) -> Result<Response, StatusCode> {
    page(
        language,
        session,
        true,
        link.token,
        link.email,
        &state,
        Widget::default(),
    )
    .await
}
async fn show_link(
    Extension(state): Extension<RecoveryState>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    Path(token): Path<String>,
    Query(link): Query<Link>,
) -> Result<Response, StatusCode> {
    page(
        language,
        session,
        true,
        token,
        link.email,
        &state,
        Widget::default(),
    )
    .await
}
fn redirect(language: Language, path: &str) -> Response {
    let mut response = Redirect::to(&format!("/{}/{path}", language.code())).into_response();
    *response.status_mut() = StatusCode::FOUND;
    response
}
async fn charge(
    limiter: &RateLimiter,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: &HeaderMap,
    email: Option<&str>,
    policy: NamedPolicy,
    admitted: Option<Extension<TurnstileAdmission>>,
) -> Result<(), Denial> {
    let Some(Extension(ConnectInfo(peer))) = peer else {
        return Err(Denial::Unavailable);
    };
    let ip = limiter.trusted_proxies.client_ip(peer, headers)?;
    let mut keys = Keys::source(ip);
    if admitted.is_none() {
        limiter
            .check(NamedPolicy::IdentityPasswordRecoverySource, &[keys.clone()])
            .await?;
    }
    if let Some(email) = email.filter(|email| reset::valid_email(email)) {
        keys.email = Some(oteryn_identity::accounts::normalize_email(email));
        limiter.check(policy, &[keys]).await?;
    }
    Ok(())
}
#[derive(Clone)]
struct RecoveryState {
    pool: PgPool,
    key: DeliveryKey,
    reissue: Enabled,
    request_enabled: bool,
    login_enabled: bool,
}
async fn submit_forgot(
    Extension(state): Extension<RecoveryState>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    (Extension(limiter), peer, headers): (
        Extension<RateLimiter>,
        Option<Extension<ConnectInfo<SocketAddr>>>,
        HeaderMap,
    ),
    (turnstile, admitted): (TurnstileForm, Option<Extension<TurnstileAdmission>>),
    form: Result<Form<Input>, axum::extract::rejection::FormRejection>,
) -> Result<Response, StatusCode> {
    if turnstile.2.is_some() {
        return forgot(
            Extension(state),
            Extension(language),
            Extension(session),
            turnstile,
        )
        .await;
    }
    let RecoveryState { pool, key, .. } = state;
    let input = form.ok().map(|Form(i)| i);
    if let Err(e) = charge(
        &limiter,
        peer,
        &headers,
        input.as_ref().map(|i| i.email.as_str()),
        NamedPolicy::IdentityPasswordRecovery,
        admitted,
    )
    .await
    {
        return Ok(e.response(language, false));
    }
    if let Some(id) = session.account_id().await {
        let mut tx = pool.begin().await.map_err(unavailable)?;
        reset::audit(
            &mut tx,
            Some(id),
            "identity.password_reset_authenticated_refused",
        )
        .await
        .map_err(unavailable)?;
        tx.commit().await.map_err(unavailable)?;
        return Ok(redirect(language, ""));
    }
    reset::request_with_replacement(&pool, input.as_ref().map_or("", |i| i.email.as_str()), &key)
        .await
        .map_err(unavailable)?;
    session.set(NOTICE, &true).await.map_err(unavailable)?;
    Ok(redirect(language, "forgot-password"))
}
async fn submit_reset(
    Extension(state): Extension<RecoveryState>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    Extension(limiter): Extension<RateLimiter>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    form: Result<Form<Input>, axum::extract::rejection::FormRejection>,
) -> Result<Response, StatusCode> {
    let input = form.ok().map(|Form(i)| i).unwrap_or_default();
    if let Err(e) = charge(
        &limiter,
        peer,
        &headers,
        Some(&input.email),
        NamedPolicy::IdentityPasswordReset,
        None,
    )
    .await
    {
        return Ok(e.response(language, false));
    }
    if let Some(id) = session.account_id().await {
        let mut tx = state.pool.begin().await.map_err(unavailable)?;
        reset::audit(
            &mut tx,
            Some(id),
            "identity.password_reset_authenticated_refused",
        )
        .await
        .map_err(unavailable)?;
        tx.commit().await.map_err(unavailable)?;
        return Ok(redirect(language, ""));
    }
    let retry = if reset::valid_token(&input.token) {
        format!("reset-password/{}", input.token)
    } else {
        "reset-password".to_owned()
    };
    match reset::complete(&state.pool, input)
        .await
        .map_err(unavailable)?
    {
        reset::Completion::Completed => {
            session::rotate(&session, session::PrivilegeChange::Logout)
                .await
                .map_err(unavailable)?;
            return Ok(if state.login_enabled {
                redirect(language, "login")
            } else {
                private_response(oteryn_web::render(&CompletedPage {
                    lang: language.code(),
                    language,
                }))
            });
        }
        reset::Completion::Refused => {}
        reset::Completion::Breached => session.set(BREACHED, &true).await.map_err(unavailable)?,
        reset::Completion::Unavailable => return Err(StatusCode::SERVICE_UNAVAILABLE),
    }
    session.set(FAILED, &true).await.map_err(unavailable)?;
    Ok(redirect(language, &retry))
}
#[derive(Template)]
#[template(
    path = "account/reset/completed.html",
    config = "../../templates/account/reset/askama.toml"
)]
struct CompletedPage {
    lang: &'static str,
    language: Language,
}
impl CompletedPage {
    fn text(&self, key: &str) -> String {
        text(self.language, key)
    }
}
#[derive(Template)]
#[template(
    path = "account/reset/reissue.html",
    config = "../../templates/account/reset/askama.toml"
)]
struct ReissuePage<'a> {
    lang: &'static str,
    language: Language,
    csrf: String,
    grant: &'a str,
    raw: &'a str,
    failed: bool,
    confirmed: bool,
    request_enabled: bool,
    login_enabled: bool,
}
impl ReissuePage<'_> {
    fn text(&self, key: &str) -> String {
        text(self.language, key)
    }
}
async fn reissue_page(
    language: Language,
    session: &BrowserSession,
    result: Result<Option<reset::KeyReissue>, KeyError>,
    retry_grant: &str,
    state: &RecoveryState,
) -> Result<Response, StatusCode> {
    let (grant, raw, status, confirmed) = match &result {
        Ok(Some(issued)) => (
            issued.grant.as_str(),
            issued.recovery_key.as_str(),
            StatusCode::OK,
            false,
        ),
        Ok(None) => ("", "", StatusCode::OK, true),
        Err(KeyError::InvalidInput | KeyError::Rejected) => {
            let grant = if reset::valid_token(retry_grant) {
                retry_grant
            } else {
                ""
            };
            (grant, "", StatusCode::UNPROCESSABLE_ENTITY, false)
        }
        Err(KeyError::Disabled) => return Err(StatusCode::NOT_FOUND),
        Err(_) => return Err(StatusCode::SERVICE_UNAVAILABLE),
    };
    let page = ReissuePage {
        lang: language.code(),
        language,
        csrf: session.csrf_token().await.map_err(unavailable)?,
        grant,
        raw,
        failed: !status.is_success(),
        confirmed,
        request_enabled: state.request_enabled,
        login_enabled: state.login_enabled,
    };
    let mut response = oteryn_web::render(&page);
    if response.status().is_success() {
        *response.status_mut() = status;
    }
    Ok(private_response(response))
}
async fn start_reissue(
    Extension(state): Extension<RecoveryState>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    Extension(limiter): Extension<RateLimiter>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    form: Result<Form<Link>, axum::extract::rejection::FormRejection>,
) -> Result<Response, StatusCode> {
    let input = form.ok().map(|Form(i)| i).unwrap_or_default();
    if let Err(error) = charge(
        &limiter,
        peer,
        &headers,
        Some(&input.email),
        NamedPolicy::IdentityPasswordReset,
        None,
    )
    .await
    {
        return Ok(error.response(language, false));
    }
    if session.account_id().await.is_some() {
        return Err(StatusCode::FORBIDDEN);
    }
    let browser = session.identity_hash().await.ok_or(StatusCode::FORBIDDEN)?;
    let issued = reset::issue_key_reissue(
        &state.pool,
        state.reissue,
        &input.email,
        &input.token,
        &browser,
    )
    .await;
    reissue_page(language, &session, issued.map(Some), "", &state).await
}
#[derive(Default, Deserialize)]
#[serde(default)]
struct ReissueConfirmation {
    grant: String,
    recovery_key: String,
}
async fn confirm_reissue(
    Extension(state): Extension<RecoveryState>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    Extension(limiter): Extension<RateLimiter>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    form: Result<Form<ReissueConfirmation>, axum::extract::rejection::FormRejection>,
) -> Result<Response, StatusCode> {
    if let Err(error) = charge(
        &limiter,
        peer,
        &headers,
        None,
        NamedPolicy::IdentityPasswordReset,
        None,
    )
    .await
    {
        return Ok(error.response(language, false));
    }
    if session.account_id().await.is_some() {
        return Err(StatusCode::FORBIDDEN);
    }
    let browser = session.identity_hash().await.ok_or(StatusCode::FORBIDDEN)?;
    let input = form.ok().map(|Form(i)| i).unwrap_or_default();
    let confirmed = reset::confirm_key_reissue(
        &state.pool,
        state.reissue,
        &input.grant,
        &input.recovery_key,
        &browser,
    )
    .await;
    reissue_page(
        language,
        &session,
        confirmed.map(|()| None),
        &input.grant,
        &state,
    )
    .await
}

#[cfg(test)]
#[path = "reset_http_tests.rs"]
pub(crate) mod tests;

#[derive(Clone)]
struct RefusalAudit {
    pool: PgPool,
    last_sample: Arc<Mutex<Option<Instant>>>,
}

async fn audit_refusals(
    State(audit): State<RefusalAudit>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let response = next.run(request).await;
    if matches!(
        response.status(),
        StatusCode::FORBIDDEN
            | StatusCode::BAD_REQUEST
            | StatusCode::PAYLOAD_TOO_LARGE
            | StatusCode::UNSUPPORTED_MEDIA_TYPE
    ) {
        // Share a single sample window across sources and router clones.
        {
            let mut last = audit.last_sample.lock().await;
            if last.is_some_and(|at| at.elapsed() < Duration::from_secs(60)) {
                return response;
            }
            *last = Some(Instant::now());
        }
        let result = async {
            let mut tx = audit.pool.begin().await?;
            reset::audit(&mut tx, None, "identity.password_reset_browser_refused").await?;
            tx.commit().await
        }
        .await;
        if result.is_err() {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    }
    response
}
