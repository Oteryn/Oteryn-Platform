//! Browser adapter: GET renders only; every mutation uses the session CSRF layer.
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{ConnectInfo, Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
};
use oteryn_identity::{
    email_change::*,
    login::{BrowserLogin, recovery_completion},
};
use oteryn_web::{
    Language,
    ratelimit::{Denial, Keys, NamedPolicy, RateLimiter},
    session::{self, BrowserSession, SessionKey, SessionLayer},
};
use sqlx::PgPool;
use std::net::SocketAddr;
use std::sync::Arc;
use uuid::Uuid;
const FLASH: SessionKey<String> = SessionKey::new("email_change_status");
pub fn configured_router(pool: PgPool) -> Router {
    let enabled = std::env::var("OTERYN_ACCOUNT_EMAIL_CHANGE").as_deref() == Ok("true");
    let origin = oteryn_notify::smtp::configured_public_origin().unwrap_or_default();
    let mut sessions = SessionLayer::new(pool.clone());
    sessions.csrf.trusted_origins = vec![origin.clone()];
    let Ok(mfa) = oteryn_identity::mfa::Mfa::configured(pool.clone()) else {
        return Router::new();
    };
    let mail_ready = matches!(
        Worker::configured(pool.clone()),
        Ok(Some(worker)) if worker.service.ready()
    );
    router(
        Service {
            pool,
            enabled,
            origin,
            security: Arc::new(TransactionalSecurity(mfa)),
        },
        sessions,
        mail_ready,
    )
    .layer(Extension(BrowserLogin::configured()))
}

#[derive(Clone, Copy)]
struct MailDeliveryReady(bool);

fn router(service: Service, sessions: SessionLayer, mail_ready: bool) -> Router {
    if !service.ready() {
        return Router::new();
    }
    let mut routes = Router::new();
    for prefix in ["", "/pl", "/en"] {
        routes = routes
            .route(
                &format!("{prefix}/account/security/email"),
                oteryn_web::html::get(show).post(request),
            )
            .route(
                &format!("{prefix}/email-change/recover"),
                oteryn_web::html::get(show_recovery).post(recover),
            )
            .route(
                &format!("{prefix}/email-change/confirm/{{token}}"),
                oteryn_web::html::get(show_confirm).post(confirm),
            )
            .route(
                &format!("{prefix}/email-change/revert/{{token}}"),
                oteryn_web::html::get(show_revert).post(revert),
            );
    }
    let limiter = RateLimiter::new(service.pool.clone());
    oteryn_web::ratelimit::finish_routes(
        routes
            .route_layer(axum::middleware::from_fn_with_state(
                sessions,
                session::middleware,
            ))
            .layer(axum::middleware::from_fn_with_state(
                limiter,
                oteryn_web::ratelimit::supply,
            ))
            .layer(tower_http::limit::RequestBodyLimitLayer::new(16 * 1024))
            .layer(Extension(MailDeliveryReady(mail_ready)))
            .with_state(service),
    )
}
#[derive(Template)]
#[template(
    source = "<!doctype html><html lang=\"{{ lang }}\"><head><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{{ title }}</title><link rel=\"stylesheet\" href=\"/static/css/tokens.css\"><link rel=\"stylesheet\" href=\"/static/css/components.css\"></head><body class=\"op-theme\"><main class=\"op-card op-stack\"><h1>{{ title }}</h1><p role=\"status\">{{ status }}</p><form class=\"op-stack\" method=\"post\"><input type=\"hidden\" name=\"_csrf\" value=\"{{ csrf }}\">{% if request || signed_out %}{% if signed_out %}<p>{{ explanation }}</p><p><label>{{ current_email }} <input class=\"op-input\" type=\"email\" name=\"current_email\" autocomplete=\"email\" maxlength=\"254\" required></label></p>{% endif %}<p><label>{{ email }} <input class=\"op-input\" type=\"email\" name=\"email\" autocomplete=\"email\" maxlength=\"254\" required></label></p><p><label>{{ repeat }} <input class=\"op-input\" type=\"email\" name=\"email_confirmation\" maxlength=\"254\" required></label></p>{% if request %}<p><label>{{ password }} <input class=\"op-input\" type=\"password\" name=\"current_password\" autocomplete=\"current-password\" maxlength=\"1024\" required></label></p>{% endif %}<p><label>{{ proof }} <input class=\"op-input\" type=\"password\" name=\"proof\" maxlength=\"{% if signed_out %}160{% else %}1024{% endif %}\" required></label></p>{% if request %}<p><label><input type=\"checkbox\" name=\"recovery\" value=\"true\">{{ recovery }}</label></p><p><label><input type=\"checkbox\" name=\"backup\" value=\"true\">{{ backup }}</label></p>{% endif %}{% else %}<p>{{ explanation }}</p>{% endif %}<button class=\"op-button\" type=\"submit\">{{ submit }}</button></form>{% if request && self.overview_enabled() %}<p><a href=\"/account\">{{ self.back_label() }}</a></p>{% endif %}</main></body></html>",
    ext = "html"
)]
struct Page {
    lang: String,
    title: String,
    status: String,
    csrf: String,
    request: bool,
    signed_out: bool,
    current_email: String,
    email: String,
    repeat: String,
    password: String,
    proof: String,
    recovery: String,
    backup: String,
    explanation: String,
    submit: String,
}
impl Page {
    fn overview_enabled(&self) -> bool {
        oteryn_identity::navigation::overview_enabled()
    }

    fn back_label(&self) -> String {
        oteryn_ui::text(&self.lang, "shell-account-overview-back")
    }
}
async fn page(
    language: Language,
    session: BrowserSession,
    kind: &str,
) -> Result<Response, StatusCode> {
    let text = |key: &str| text(language.code(), key).map_err(|_| StatusCode::SERVICE_UNAVAILABLE);
    let csrf = session
        .csrf_token()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let status = session
        .get(FLASH)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let status = match status {
        Some(key) if !key.is_empty() => text(&key)?,
        _ => String::new(),
    };
    session
        .set(FLASH, &String::new())
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let signed_out = kind == "recover";
    let p = Page {
        lang: language.code().into(),
        title: text(if signed_out { "recover-title" } else { "title" })?,
        status,
        csrf,
        request: kind == "request",
        signed_out,
        current_email: text("current-email")?,
        email: text("email")?,
        repeat: text("repeat")?,
        password: text("password")?,
        proof: text(if signed_out { "recovery-key" } else { "proof" })?,
        recovery: text("recovery")?,
        backup: text("backup")?,
        explanation: if kind == "request" {
            String::new()
        } else {
            text(kind)?
        },
        submit: text(if kind == "revert" { "revert" } else { "submit" })?,
    };
    let mut response = oteryn_web::render(&p);
    response.headers_mut().insert(
        "cache-control",
        axum::http::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        "referrer-policy",
        axum::http::HeaderValue::from_static("same-origin"),
    );
    Ok(response)
}
async fn show(
    Extension(login): Extension<BrowserLogin>,
    Extension(l): Extension<Language>,
    Extension(s): Extension<BrowserSession>,
) -> Result<Response, StatusCode> {
    if s.account_id().await.is_none() {
        return if login.0 {
            Ok(redirect(&format!("/{}/login", l.code())))
        } else {
            Err(StatusCode::UNAUTHORIZED)
        };
    }
    page(l, s, "request").await
}
async fn show_recovery(
    Extension(l): Extension<Language>,
    Extension(s): Extension<BrowserSession>,
) -> Result<Response, StatusCode> {
    if s.account_id().await.is_some() {
        return Ok(redirect(&format!("/{}/account/security/email", l.code())));
    }
    page(l, s, "recover").await
}
async fn show_confirm(
    Extension(l): Extension<Language>,
    Extension(s): Extension<BrowserSession>,
) -> Result<Response, StatusCode> {
    page(l, s, "confirm").await
}
async fn show_revert(
    Extension(l): Extension<Language>,
    Extension(s): Extension<BrowserSession>,
) -> Result<Response, StatusCode> {
    page(l, s, "revert").await
}
fn source_keys(
    limiter: &RateLimiter,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: &HeaderMap,
) -> Result<Keys, Denial> {
    let Some(Extension(ConnectInfo(peer))) = peer else {
        return Err(Denial::Unavailable);
    };
    let source = limiter.trusted_proxies.client_ip(peer, headers)?;
    Ok(Keys::source(source))
}
async fn limit(
    l: Language,
    limiter: &RateLimiter,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: &HeaderMap,
    account: Option<Uuid>,
    token: Option<&str>,
) -> Result<(), Box<Response>> {
    let mut keys =
        source_keys(limiter, peer, headers).map_err(|error| Box::new(error.response(l, false)))?;
    keys.account = account.map(|id| id.to_string());
    keys.token = token.map(|v| format!("{:x}", sha2::Sha256::digest(v.as_bytes())));
    limiter
        .check(
            if token.is_some() {
                NamedPolicy::IdentityEmailToken
            } else {
                NamedPolicy::IdentityEmailChange
            },
            &[keys],
        )
        .await
        .map_err(|e| Box::new(e.response(l, false)))
}
fn redirect(path: &str) -> Response {
    let mut r = Redirect::to(path).into_response();
    *r.status_mut() = StatusCode::FOUND;
    r
}
async fn finish(
    l: Language,
    s: BrowserSession,
    outcome: Outcome,
    path: &str,
) -> Result<Response, StatusCode> {
    let key = match outcome {
        Outcome::Requested => "requested",
        Outcome::Confirmed => "confirmed",
        Outcome::Changed => "changed",
        Outcome::BackupConfirmed => "backup-confirmed",
        Outcome::BackupRemoved => "backup-removed",
        Outcome::BackupRestored => "backup-restored",
        Outcome::Cancelled => "cancelled",
        Outcome::Reverted => "reverted",
        Outcome::Refused => "failed",
    };
    s.set(FLASH, &key.to_owned())
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if matches!(
        outcome,
        Outcome::BackupConfirmed | Outcome::BackupRemoved | Outcome::BackupRestored
    ) && s.account_id().await.is_some()
    {
        return Ok(redirect(&format!("/{}/account/security/email", l.code())));
    }
    Ok(redirect(path))
}
async fn request(
    State(service): State<Service>,
    (Extension(l), Extension(login), Extension(MailDeliveryReady(mail_ready))): (
        Extension<Language>,
        Extension<BrowserLogin>,
        Extension<MailDeliveryReady>,
    ),
    Extension(s): Extension<BrowserSession>,
    Extension(limiter): Extension<RateLimiter>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    form: Result<Form<Request>, axum::extract::rejection::FormRejection>,
) -> Result<Response, StatusCode> {
    let Some(account) = s.account_id().await else {
        return if login.0 {
            Ok(redirect(&format!("/{}/login", l.code())))
        } else {
            Err(StatusCode::UNAUTHORIZED)
        };
    };
    if let Err(r) = limit(l, &limiter, peer, &headers, Some(account), None).await {
        return Ok(*r);
    }
    if !mail_ready {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let (outcome, recovery) = match form {
        Ok(Form(input)) => {
            let recovery = input.recovery;
            let outcome = service
                .request(
                    oteryn_identity::mutation_actor::MutationActor::browser(
                        account,
                        s.csrf_token()
                            .await
                            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
                    ),
                    input,
                )
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            (outcome, recovery)
        }
        Err(_) => (Outcome::Refused, false),
    };
    if recovery && outcome == Outcome::Requested {
        s.retire_with(FLASH, "requested".to_owned())
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        return Ok(redirect(&format!("/{}/email-change/recover", l.code())));
    }
    finish(
        l,
        s,
        outcome,
        &format!("/{}/account/security/email", l.code()),
    )
    .await
}
async fn recover(
    State(service): State<Service>,
    (Extension(l), Extension(MailDeliveryReady(mail_ready))): (
        Extension<Language>,
        Extension<MailDeliveryReady>,
    ),
    Extension(s): Extension<BrowserSession>,
    Extension(limiter): Extension<RateLimiter>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    form: Result<Form<RecoveryRequest>, axum::extract::rejection::FormRejection>,
) -> Result<Response, StatusCode> {
    if s.account_id().await.is_some() {
        return Ok(redirect(&format!("/{}/account/security/email", l.code())));
    }
    let mut keys = match source_keys(&limiter, peer, &headers) {
        Ok(keys) => keys,
        Err(error) => return Ok(error.response(l, false)),
    };
    let policy = NamedPolicy::IdentityRecoveryKeyUse;
    // Share the source-wide and per-address budgets with password recovery.
    keys.email = Some("aggregate-recovery-source".into());
    if let Err(error) = limiter.check(policy, std::slice::from_ref(&keys)).await {
        return Ok(error.response(l, false));
    }
    if let Ok(Form(input)) = &form {
        let email = input.current_email.trim();
        if !email.is_empty() && email.len() <= 254 {
            keys.email = Some(email.into());
            if let Err(error) = oteryn_web::ratelimit::check(&limiter, policy, &[keys]).await {
                return Ok(error.response(l, false));
            }
        }
    }
    if !mail_ready {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let outcome = match form {
        Ok(Form(input)) => service
            .recover(input)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
        Err(_) => Outcome::Refused,
    };
    finish(
        l,
        s,
        outcome,
        &format!("/{}/email-change/recover", l.code()),
    )
    .await
}
async fn token_action(
    service: Service,
    l: Language,
    s: BrowserSession,
    token: String,
    revert: bool,
    login: BrowserLogin,
) -> Result<Response, StatusCode> {
    let outcome = if revert {
        service.revert(&token).await
    } else {
        service.confirm(&token).await
    }
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    // Changes revoke authenticated sessions, so there is no session flash to update.
    if matches!(outcome, Outcome::Changed | Outcome::Reverted) {
        if login.0 {
            return Ok(redirect(&format!("/{}/login", l.code())));
        }
        let localized = |key| text(l.code(), key).map_err(|_| StatusCode::SERVICE_UNAVAILABLE);
        return recovery_completion(
            l.code(),
            &localized("title")?,
            &localized(if revert { "reverted" } else { "changed" })?,
        );
    }
    finish(
        l,
        s,
        outcome,
        &format!(
            "/{}/email-change/{}/{token}",
            l.code(),
            if revert { "revert" } else { "confirm" }
        ),
    )
    .await
}
macro_rules! token_handler {
    ($name:ident,$revert:expr) => {
        async fn $name(
            State(service): State<Service>,
            (Extension(l), Extension(login)): (Extension<Language>, Extension<BrowserLogin>),
            Extension(s): Extension<BrowserSession>,
            Extension(limiter): Extension<RateLimiter>,
            peer: Option<Extension<ConnectInfo<SocketAddr>>>,
            headers: HeaderMap,
            Path(token): Path<String>,
        ) -> Result<Response, StatusCode> {
            if let Err(r) = limit(l, &limiter, peer, &headers, None, Some(&token)).await {
                return Ok(*r);
            }
            if !valid_token(&token) {
                return finish(
                    l,
                    s,
                    Outcome::Refused,
                    &format!(
                        "/{}/email-change/{}/invalid",
                        l.code(),
                        if $revert { "revert" } else { "confirm" }
                    ),
                )
                .await;
            }
            token_action(service, l, s, token, $revert, login).await
        }
    };
}
use sha2::Digest;
token_handler!(confirm, false);
token_handler!(revert, true);
#[cfg(test)]
#[path = "email_change_http_tests.rs"]
mod tests;
