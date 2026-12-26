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
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use uuid::Uuid;
const FLASH: SessionKey<String> = SessionKey::new("email_change_status");
pub fn configured_router(pool: PgPool) -> Router {
    let Some(origin) = readiness::configured_web_origin(|key| std::env::var(key).ok()) else {
        return Router::new();
    };
    let mut sessions = SessionLayer::new(pool.clone());
    sessions.csrf.trusted_origins = vec![origin.clone()];
    let Ok(mfa) = oteryn_identity::mfa::Mfa::configured(pool.clone()) else {
        return Router::new();
    };
    router(
        Service {
            pool,
            enabled: true,
            origin,
            security: Arc::new(TransactionalSecurity(mfa)),
        },
        sessions,
    )
    .layer(Extension(BrowserLogin::configured()))
}

fn router(service: Service, sessions: SessionLayer) -> Router {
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
                &format!("{prefix}/account/security/email/manage"),
                axum::routing::post(manage),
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
            .with_state(service),
    )
}
#[derive(Template)]
#[template(
    path = "identity/email_change.html",
    config = "../../templates/account/login/askama.toml"
)]
struct Page {
    lang: String,
    title: String,
    status: String,
    csrf: String,
    unavailable: bool,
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
    pending: Vec<PendingPage>,
    verified_backup: Option<Backup>,
    verified_backup_label: String,
    removal_explanation: String,
    cancel: String,
    remove_backup: String,
    submit: String,
}
struct PendingPage {
    deadline: String,
    id: Uuid,
    title: String,
    email: String,
    status: String,
}
impl Page {
    fn overview_enabled(&self) -> bool {
        oteryn_identity::navigation::overview_enabled()
    }

    fn back_label(&self) -> String {
        oteryn_ui::text(&self.lang, "shell-account-overview-back")
    }
}
fn masked_address(address: &str) -> String {
    match address.rsplit_once('@') {
        Some((local, domain)) if !local.is_empty() && !domain.is_empty() => {
            let initial = local.chars().next().filter(|_| local.chars().count() > 1);
            format!("{}•••@{domain}", initial.into_iter().collect::<String>())
        }
        _ => "•••".into(),
    }
}
async fn page(
    language: Language,
    session: BrowserSession,
    kind: &str,
    unavailable: bool,
    settings: Settings,
    deadlines: HashMap<Uuid, String>,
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
    let pending = settings
        .pending
        .into_iter()
        .filter_map(|change| deadlines.get(&change.id).map(|deadline| (change, deadline)))
        .map(|(change, deadline)| {
            Ok(PendingPage {
                id: change.id,
                deadline: deadline.clone(),
                title: text(if change.kind == "primary" {
                    "pending-primary"
                } else {
                    "pending-backup"
                })?,
                email: change.new_email,
                status: text(&change.status)?,
            })
        })
        .collect::<Result<Vec<_>, StatusCode>>()?;
    let p = Page {
        lang: language.code().into(),
        title: text(if signed_out { "recover-title" } else { "title" })?,
        status,
        csrf,
        unavailable,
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
        pending,
        verified_backup: settings.backup.map(|mut backup| {
            backup.email = masked_address(&backup.email);
            backup
        }),
        verified_backup_label: text("verified-backup")?,
        removal_explanation: text("removal-explanation")?,
        cancel: text("cancel-action")?,
        remove_backup: text("remove-backup-action")?,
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
    State(service): State<Service>,
    (Extension(l), Extension(login)): (Extension<Language>, Extension<BrowserLogin>),
    Extension(s): Extension<BrowserSession>,
) -> Result<Response, StatusCode> {
    let Some(account) = s.account_id().await else {
        return if login.0 {
            Ok(redirect(&format!("/{}/login", l.code())))
        } else {
            Err(StatusCode::UNAUTHORIZED)
        };
    };
    let settings = service
        .settings(account)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let deadlines = if settings.pending.is_empty() {
        HashMap::new()
    } else {
        sqlx::query_as::<_, (Uuid, String)>(
            "SELECT id,to_char(expires_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI:SS') FROM account_email_changes
             WHERE account_id=$1 AND applied_at IS NULL AND cancelled_at IS NULL AND reverted_at IS NULL"
        ).bind(account).fetch_all(&service.pool).await.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
         .into_iter().collect()
    };
    page(
        l,
        s,
        "request",
        require_agreed(&service).await.is_err(),
        settings,
        deadlines,
    )
    .await
}
async fn show_recovery(
    State(service): State<Service>,
    Extension(l): Extension<Language>,
    Extension(s): Extension<BrowserSession>,
) -> Result<Response, StatusCode> {
    if s.account_id().await.is_some() {
        return Ok(redirect(&format!("/{}/account/security/email", l.code())));
    }
    page(
        l,
        s,
        "recover",
        require_agreed(&service).await.is_err(),
        Settings::default(),
        HashMap::new(),
    )
    .await
}
async fn show_confirm(
    Extension(l): Extension<Language>,
    Extension(s): Extension<BrowserSession>,
) -> Result<Response, StatusCode> {
    page(l, s, "confirm", false, Settings::default(), HashMap::new()).await
}
async fn show_revert(
    Extension(l): Extension<Language>,
    Extension(s): Extension<BrowserSession>,
) -> Result<Response, StatusCode> {
    page(l, s, "revert", false, Settings::default(), HashMap::new()).await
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
    keys.token = token.map(|v| hex::encode(sha2::Sha256::digest(v.as_bytes())));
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
/// Runs after the attempt is counted, so it takes a connection that answers now;
/// the proof is then not lost to one the server has already closed.
async fn require_agreed(service: &Service) -> Result<(), StatusCode> {
    let agreed = async {
        let mut connection = oteryn_db::tested_connection(&service.pool).await?;
        readiness::agreed(&mut *connection, &service.origin).await
    };
    match agreed.await {
        Ok(true) => Ok(()),
        Ok(false) | Err(_) => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

async fn request(
    State(service): State<Service>,
    (Extension(l), Extension(login)): (Extension<Language>, Extension<BrowserLogin>),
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
    require_agreed(&service).await?;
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
async fn manage(
    State(service): State<Service>,
    (Extension(l), Extension(login)): (Extension<Language>, Extension<BrowserLogin>),
    Extension(s): Extension<BrowserSession>,
    Extension(limiter): Extension<RateLimiter>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    form: Result<Form<ManageRequest>, axum::extract::rejection::FormRejection>,
) -> Result<Response, StatusCode> {
    let Some(account) = s.account_id().await else {
        return if login.0 {
            Ok(redirect(&format!("/{}/login", l.code())))
        } else {
            Err(StatusCode::UNAUTHORIZED)
        };
    };
    if let Err(response) = limit(l, &limiter, peer, &headers, Some(account), None).await {
        return Ok(*response);
    }
    let path = format!("/{}/account/security/email", l.code());
    let Ok(Form(input)) = form else {
        return finish(l, s, Outcome::Refused, &path).await;
    };
    let recovery = input.recovery;
    let actor = oteryn_identity::mutation_actor::MutationActor::browser(
        account,
        s.csrf_token()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
    );
    let outcome = service
        .manage(actor, input)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if recovery && matches!(outcome, Outcome::Cancelled | Outcome::BackupRemoved) {
        let key = if outcome == Outcome::Cancelled {
            "cancelled"
        } else {
            "backup-removed"
        };
        s.retire_with(FLASH, key.to_owned())
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        if login.0 {
            return Ok(redirect(&format!("/{}/login", l.code())));
        }
        return recovery_completion(
            l.code(),
            &text(l.code(), "title").map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
            &text(l.code(), key).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
        );
    }
    finish(l, s, outcome, &path).await
}
async fn recover(
    State(service): State<Service>,
    Extension(l): Extension<Language>,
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
    require_agreed(&service).await?;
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
