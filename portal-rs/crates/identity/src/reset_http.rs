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
    login::{BrowserLogin, recovery_completion},
    recovery_key::{Enabled, Error as KeyError},
    reset::{self, DeliveryKey, Input},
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
    if !reset::enabled() {
        return Router::new();
    }
    let key = DeliveryKey::configured_for_completion();
    let requests_enabled = DeliveryKey::configured_for_browser().is_some();
    let mut sessions = SessionLayer::new(pool.clone());
    sessions.csrf.trusted_origins = oteryn_notify::smtp::configured_public_origin()
        .into_iter()
        .collect();
    let reissue = Enabled::for_browser(None);
    router(pool, key, sessions, reissue, requests_enabled)
        .layer(Extension(BrowserLogin::configured()))
}
pub(crate) fn router(
    pool: PgPool,
    key: Option<DeliveryKey>,
    sessions: SessionLayer,
    reissue: Enabled,
    requests_enabled: bool,
) -> Router {
    let limiter = RateLimiter::new(pool.clone());
    let mut routes = Router::new()
        .route("/forgot-password", axum::routing::post(submit_forgot))
        .route(
            "/reset-password",
            oteryn_web::html::get(show_reset).post(submit_reset),
        );
    let forgot_methods = if requests_enabled {
        oteryn_web::html::get(forgot)
    } else {
        oteryn_web::html::get(forgot_unavailable)
    }
    .post(submit_forgot);
    for prefix in ["/pl", "/en"] {
        routes = routes
            .route(&format!("{prefix}/forgot-password"), forgot_methods.clone())
            .route(
                &format!("{prefix}/reset-password"),
                oteryn_web::html::get(show_reset).post(submit_reset),
            )
            .route(
                &format!("{prefix}/reset-password/{{token}}"),
                oteryn_web::html::get(show_link),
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
    let routes = if requests_enabled {
        routes.route_layer(axum::middleware::from_fn_with_state(
            pool.clone(),
            crate::login_http::turnstile_submission,
        ))
    } else {
        routes
    };
    let routes = routes
        .route_layer(axum::middleware::from_fn_with_state(
            sessions,
            session::middleware,
        ))
        .layer(Extension(RecoveryState {
            pool: pool.clone(),
            key,
            reissue,
            requests_enabled,
        }))
        .layer(axum::middleware::from_fn_with_state(
            limiter,
            oteryn_web::ratelimit::supply,
        ))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(16 * 1024))
        .layer(axum::middleware::from_fn_with_state(
            RefusalAudit {
                pool: pool.clone(),
                last_sample: Arc::default(),
            },
            audit_refusals,
        ))
        .with_state(pool);
    let forgot_alias = if requests_enabled {
        get(oteryn_web::redirects::redirect)
    } else {
        get(forgot_unavailable)
    };
    let routes = routes.route("/forgot-password", forgot_alias);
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
    login_available: bool,
    csrf: String,
    token: String,
    email: String,
    reset: bool,
    reissue: bool,
    notice: bool,
    failed: bool,
    breached: bool,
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
    (reissue, login): (Enabled, BrowserLogin),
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
        login_available: login.0,
        csrf: session.csrf_token().await.map_err(unavailable)?,
        reissue: reissue.0 && reset::valid_token(&token),
        token,
        email,
        reset,
        notice,
        failed,
        breached,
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
async fn forgot_unavailable() -> StatusCode {
    StatusCode::NOT_FOUND
}
async fn forgot(
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    Extension(login): Extension<BrowserLogin>,
    (Extension(nonce), verifier, rejection): TurnstileForm,
) -> Result<Response, StatusCode> {
    page(
        language,
        session,
        false,
        String::new(),
        String::new(),
        (Enabled(false), login),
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
    Extension(login): Extension<BrowserLogin>,
    Query(link): Query<Link>,
) -> Result<Response, StatusCode> {
    page(
        language,
        session,
        true,
        link.token,
        link.email,
        (state.reissue, login),
        Widget::default(),
    )
    .await
}
async fn show_link(
    Extension(state): Extension<RecoveryState>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    Path(token): Path<String>,
    Extension(login): Extension<BrowserLogin>,
    Query(link): Query<Link>,
) -> Result<Response, StatusCode> {
    page(
        language,
        session,
        true,
        token,
        link.email,
        (state.reissue, login),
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
    key: Option<DeliveryKey>,
    reissue: Enabled,
    requests_enabled: bool,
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
    (turnstile, admitted, login): (
        TurnstileForm,
        Option<Extension<TurnstileAdmission>>,
        Extension<BrowserLogin>,
    ),
    form: Result<Form<Input>, axum::extract::rejection::FormRejection>,
) -> Result<Response, StatusCode> {
    if !state.requests_enabled {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    if turnstile.2.is_some() {
        return forgot(Extension(language), Extension(session), login, turnstile).await;
    }
    let RecoveryState { pool, key, .. } = state;
    let key = key.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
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
    State(pool): State<PgPool>,
    (Extension(language), Extension(login)): (Extension<Language>, Extension<BrowserLogin>),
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
    if input.valid()
        && let Err(response) = oteryn_identity::abuse::http::budget(
            &pool,
            "identity-reset-email",
            &oteryn_identity::accounts::normalize_email(&input.email),
            10,
            60,
        )
        .await
    {
        return Ok(*response);
    }
    let retry = if reset::valid_token(&input.token) {
        format!("reset-password/{}", input.token)
    } else {
        "reset-password".to_owned()
    };
    match reset::complete(&pool, input).await.map_err(unavailable)? {
        reset::Completion::Completed => {
            session.retire(None).await.map_err(unavailable)?;
            return if login.0 {
                Ok(redirect(language, "login"))
            } else {
                recovery_completion(
                    language.code(),
                    &text(language, "reset-title"),
                    &text(language, "reset-completed"),
                )
            };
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
    path = "account/reset/reissue.html",
    config = "../../templates/account/reset/askama.toml"
)]
struct ReissuePage<'a> {
    lang: &'static str,
    language: Language,
    login_available: bool,
    csrf: String,
    grant: &'a str,
    raw: &'a str,
    failed: bool,
    confirmed: bool,
    requests_enabled: bool,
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
    requests_enabled: bool,
    login: BrowserLogin,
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
        login_available: login.0,
        csrf: session.csrf_token().await.map_err(unavailable)?,
        grant,
        raw,
        failed: !status.is_success(),
        confirmed,
        requests_enabled,
    };
    let mut response = oteryn_web::render(&page);
    if response.status().is_success() {
        *response.status_mut() = status;
    }
    Ok(private_response(response))
}
async fn start_reissue(
    Extension(state): Extension<RecoveryState>,
    (Extension(language), Extension(login)): (Extension<Language>, Extension<BrowserLogin>),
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
    reissue_page(
        language,
        &session,
        issued.map(Some),
        "",
        state.requests_enabled,
        login,
    )
    .await
}
#[derive(Default, Deserialize)]
#[serde(default)]
struct ReissueConfirmation {
    grant: String,
    recovery_key: String,
    current_password: String,
}
async fn confirm_reissue(
    Extension(state): Extension<RecoveryState>,
    (Extension(language), Extension(login)): (Extension<Language>, Extension<BrowserLogin>),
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
        &input.current_password,
        &browser,
    )
    .await;
    reissue_page(
        language,
        &session,
        confirmed.map(|()| None),
        &input.grant,
        state.requests_enabled,
        login,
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
