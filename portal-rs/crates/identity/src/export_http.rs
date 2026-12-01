//! Browser adapter for personal-data exports.
use crate::export::navigation::{self, SudoReturn};
use crate::export::{
    EXPORT_REAUTH_QUERY, ExportConfig, JournalExportSource, JournalRequest, PRODUCER_DEADLINE,
    confirmation_access, export_account, journal_download, stream_download_until,
};
use askama::Template;
use axum::{
    Extension, Router,
    extract::{ConnectInfo, Query, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware,
    response::{IntoResponse, Redirect, Response},
};
use oteryn_web::{
    Language,
    ratelimit::{Denial, Keys, NamedPolicy, RateLimiter},
    session::{self, BrowserSession, SessionLayer},
};
use sqlx::PgPool;
use std::{net::SocketAddr, sync::Arc};
use tokio::sync::Semaphore;

#[derive(Clone)]
struct ExportState {
    pool: PgPool,
    config: ExportConfig,
    journal_enabled: bool,
    journal_preparations: Arc<Semaphore>,
    limiter: RateLimiter,
    password_confirmation: bool,
}

pub(super) fn session_cookie(headers: &HeaderMap) -> Option<&str> {
    let mut found = None;
    for header in headers.get_all(header::COOKIE) {
        for part in header.to_str().ok()?.split(';') {
            if let Some(("__Host-oteryn_session", value)) = part.trim().split_once('=') {
                if found.is_some() {
                    return None;
                }
                found = Some(value);
            }
        }
    }
    found
}

/// The owner can reach the download form or its mounted password confirmation.
pub(super) async fn link_available(
    pool: &PgPool,
    headers: &HeaderMap,
    account: sqlx::types::Uuid,
    password_confirmation: bool,
) -> bool {
    let Some(session) = session_cookie(headers) else {
        return false;
    };
    if crate::export::validate_request(&ExportConfig { enabled: true }, session).is_err() {
        return false;
    }
    crate::export::session_access(pool, session)
        .await
        .is_ok_and(|(owner, confirmed)| owner == account && (confirmed || password_confirmation))
}

#[derive(Template)]
#[template(
    path = "account/export.html",
    config = "../../templates/account/lifecycle/askama.toml"
)]
struct Confirmation {
    language: Language,
    csrf: Option<String>,
}

impl Confirmation {
    fn text(&self, key: &str) -> String {
        self.language.text(key)
    }

    fn sudo_path(&self) -> String {
        SudoReturn::Export.sudo_path(self.language.code())
    }

    fn overview_enabled(&self) -> bool {
        navigation::overview_enabled()
    }
}

#[derive(serde::Deserialize)]
struct ConfirmationQuery {
    #[serde(default)]
    start: bool,
}

async fn confirmation(
    State(state): State<ExportState>,
    Extension(language): Extension<Language>,
    Extension(browser): Extension<BrowserSession>,
    query: Result<Query<ConfirmationQuery>, axum::extract::rejection::QueryRejection>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let Ok(Query(query)) = query else {
        return private_response(StatusCode::BAD_REQUEST.into_response());
    };
    let session = session_cookie(&headers).unwrap_or_default();
    let result = confirmation_access(&state.pool, &state.config, session).await;
    let response = match result {
        Ok(true) => match browser.csrf_token().await {
            Ok(csrf) => oteryn_web::render(&Confirmation {
                language,
                csrf: Some(csrf),
            }),
            Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        },
        Ok(false) if query.start && state.password_confirmation => {
            Redirect::to(&SudoReturn::Export.sudo_path(language.code())).into_response()
        }
        Ok(false)
            if method == Method::GET
                && state.password_confirmation
                && headers
                    .get("sec-fetch-site")
                    .is_some_and(|site| site == "same-origin")
                && headers
                    .get(header::ACCEPT)
                    .and_then(|accept| accept.to_str().ok())
                    .is_some_and(|accept| accept.contains("text/html"))
                && browser.account_id().await.is_some() =>
        {
            Redirect::to(&format!(
                "/{}/account/sudo?{EXPORT_REAUTH_QUERY}",
                language.code()
            ))
            .into_response()
        }
        Ok(false) if state.password_confirmation => (
            StatusCode::FORBIDDEN,
            oteryn_web::render(&Confirmation {
                language,
                csrf: None,
            }),
        )
            .into_response(),
        Ok(false) => StatusCode::FORBIDDEN.into_response(),
        Err(status) => status.into_response(),
    };
    private_response(response)
}

#[derive(serde::Deserialize)]
struct JournalQuery {
    #[serde(default)]
    include_journal: bool,
}

// Wrap the existing session/CSRF layer so its early refusals are audited too.
// The journal opt-in is POST-only; a link cannot preselect it on the ordinary form.
async fn journal_request(
    State(state): State<ExportState>,
    mut request: Request,
    next: middleware::Next,
) -> Response {
    let journal = Query::<JournalQuery>::try_from_uri(request.uri())
        .map(|Query(query)| query.include_journal);
    if matches!(journal, Ok(false)) {
        return next.run(request).await;
    }
    if request.method() != Method::POST {
        return private_response(if journal.is_ok() {
            Redirect::to(request.uri().path()).into_response()
        } else {
            StatusCode::BAD_REQUEST.into_response()
        });
    }
    if !state.config.enabled || !state.journal_enabled {
        return private_response(StatusCode::NOT_FOUND.into_response());
    }
    let limiter = request
        .extensions()
        .get::<RateLimiter>()
        .unwrap_or(&state.limiter);
    let Some(peer) = request.extensions().get::<ConnectInfo<SocketAddr>>() else {
        return private_response(StatusCode::SERVICE_UNAVAILABLE.into_response());
    };
    let language = if request.uri().path().starts_with("/pl/") {
        Language::Pl
    } else {
        Language::En
    };
    let source = match limiter.trusted_proxies.client_ip(peer.0, request.headers()) {
        Ok(source) => source,
        Err(error) => return private_response(error.response(language, false)),
    };
    if let Err(error) = limiter
        .check(
            NamedPolicy::IdentityDataExportSource,
            &[Keys::source(source)],
        )
        .await
    {
        return private_response(error.response(language, false));
    }
    let session = session_cookie(request.headers()).unwrap_or_default();
    let audit = match JournalRequest::start(&state.pool, session).await {
        Ok(audit) => audit,
        Err(status) => return private_response(status.into_response()),
    };
    request.extensions_mut().insert(audit);
    let response = if journal.is_ok() {
        next.run(request).await
    } else {
        StatusCode::BAD_REQUEST.into_response()
    };
    if !response.status().is_success()
        && let Err(status) = audit.refuse(&state.pool, response.status()).await
    {
        return private_response(status.into_response());
    }
    private_response(response)
}

async fn handler(
    State(state): State<ExportState>,
    Extension(language): Extension<Language>,
    supplied: Option<Extension<RateLimiter>>,
    journal: Option<Extension<JournalRequest>>,
    source: Option<Extension<JournalExportSource>>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
) -> Response {
    let session = session_cookie(&headers).unwrap_or_default();
    let deadline = tokio::time::Instant::now() + PRODUCER_DEADLINE;
    let result = async {
        // Charge before opening the streaming transaction. Holding a pool
        // connection while the limiter acquires another can starve both queries.
        let account = export_account(&state.pool, &state.config, session)
            .await
            .map_err(IntoResponse::into_response)?;
        let journal = match journal {
            Some(Extension(journal)) => Some((
                journal,
                source
                    .ok_or_else(|| StatusCode::SERVICE_UNAVAILABLE.into_response())?
                    .0,
            )),
            None => None,
        };
        let limiter = supplied.as_ref().map_or(&state.limiter, |value| &value.0);
        let charge = async {
            let Some(Extension(ConnectInfo(peer))) = peer else {
                return Err(Denial::Unavailable);
            };
            let mut keys = Keys::source(limiter.trusted_proxies.client_ip(peer, &headers)?);
            keys.account = Some(account.to_string());
            if journal.is_some() {
                oteryn_web::ratelimit::check(limiter, NamedPolicy::IdentityDataExport, &[keys])
                    .await
            } else {
                limiter
                    .check(NamedPolicy::IdentityDataExport, &[keys])
                    .await
            }
        };
        charge
            .await
            .map_err(|error| error.response(language, false))?;
        // Revalidate the session inside the same snapshot used for the download.
        match journal {
            Some((journal, source)) => {
                let permit = state
                    .journal_preparations
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE.into_response())?;
                journal_download(
                    &state.pool,
                    &state.config,
                    session,
                    journal,
                    &source,
                    deadline,
                    permit,
                )
                .await
            }
            None => stream_download_until(&state.pool, &state.config, session, deadline).await,
        }
        .map_err(IntoResponse::into_response)
    };
    let result = match tokio::time::timeout_at(deadline, result).await {
        Ok(result) => result,
        Err(_) => Err(StatusCode::SERVICE_UNAVAILABLE.into_response()),
    };
    let response = match result {
        Ok(value) => (
            [(
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"account-data.json\"",
            )],
            [(header::CONTENT_TYPE, "application/json")],
            value,
        )
            .into_response(),
        Err(response) => response,
    };
    private_response(response)
}

fn private_response(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        axum::http::HeaderValue::from_static(oteryn_web::chrome::PORTAL_CONTENT_SECURITY_POLICY),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store, private"),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        axum::http::HeaderValue::from_static("nosniff"),
    );
    response
}

#[cfg(test)]
pub(super) fn router(pool: PgPool, config: ExportConfig, password_confirmation: bool) -> Router {
    router_with_options(pool, config, password_confirmation, false)
}

pub(super) fn configured_router(
    pool: PgPool,
    config: ExportConfig,
    password_confirmation: bool,
) -> Router {
    if !config.enabled || !password_confirmation {
        return Router::new();
    }
    router_with_options(
        pool,
        config,
        password_confirmation,
        std::env::var("OTERYN_PLAYERDATA_JOURNAL_EXPORT_ENABLED").as_deref() == Ok("true"),
    )
}

pub(super) fn router_with_journal_flag(
    pool: PgPool,
    config: ExportConfig,
    journal_enabled: bool,
) -> Router {
    router_with_options(pool, config, navigation::sudo_enabled(), journal_enabled)
}

fn router_with_options(
    pool: PgPool,
    config: ExportConfig,
    password_confirmation: bool,
    journal_enabled: bool,
) -> Router {
    if !config.enabled {
        return Router::new();
    }
    let mut sessions = SessionLayer::new(pool.clone());
    if let Ok(origin) = std::env::var("OTERYN_PUBLIC_ORIGIN") {
        sessions.csrf.trusted_origins.push(origin);
    }
    // Each preparation can hold a reservation connection while the ordinary
    // snapshot uses another. Leave room in the pool for that second checkout.
    let journal_preparations = Arc::new(Semaphore::new(
        (pool.options().get_max_connections() / 2) as usize,
    ));
    let state = ExportState {
        journal_preparations,
        limiter: RateLimiter::new(pool.clone()),
        pool,
        config,
        journal_enabled,
        password_confirmation,
    };
    Router::new()
        .route(
            "/pl/account/privacy/export",
            oteryn_web::html::get(confirmation)
                .post(handler)
                .layer(Extension(Language::Pl)),
        )
        .route(
            "/en/account/privacy/export",
            oteryn_web::html::get(confirmation)
                .post(handler)
                .layer(Extension(Language::En)),
        )
        .route_layer(middleware::from_fn_with_state(
            sessions,
            session::middleware,
        ))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            journal_request,
        ))
        .with_state(state)
}
