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
    routing::get,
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
}

async fn selected_token<'a>(pool: &PgPool, headers: &'a HeaderMap) -> Result<&'a str, sqlx::Error> {
    let Some(credential) = session::authenticated_cookie(headers) else {
        return Ok("");
    };
    if let Some(order) = credential.order {
        let matches: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM web_sessions WHERE cookie_order=$1 AND account_id IS NOT NULL
               AND id_hash=sha256(convert_to($2,'UTF8')))",
        )
        .bind(order)
        .bind(credential.raw)
        .fetch_one(pool)
        .await?;
        if !matches {
            return Ok("");
        }
    }
    Ok(credential.raw)
}

#[derive(Template)]
#[template(
    path = "account/export.html",
    config = "../../templates/account/lifecycle/askama.toml"
)]
struct Confirmation {
    language: Language,
    csrf: Option<String>,
    journal_available: bool,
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

    fn journal_action(&self) -> String {
        format!(
            "/{}/account/privacy/export?include_journal=true",
            self.language.code()
        )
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
    source: Option<Extension<JournalExportSource>>,
    query: Result<Query<ConfirmationQuery>, axum::extract::rejection::QueryRejection>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let Ok(Query(query)) = query else {
        return private_response(StatusCode::BAD_REQUEST.into_response());
    };
    let Ok(session) = selected_token(&state.pool, &headers).await else {
        return private_response(StatusCode::SERVICE_UNAVAILABLE.into_response());
    };
    let result = confirmation_access(&state.pool, &state.config, session).await;
    let response = match result {
        Ok(true) => match browser.csrf_token().await {
            Ok(csrf) => oteryn_web::render(&Confirmation {
                language,
                csrf: Some(csrf),
                journal_available: state.journal_enabled && source.is_some(),
            }),
            Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        },
        Ok(false) if query.start && navigation::sudo_enabled() => {
            Redirect::to(&SudoReturn::Export.sudo_path(language.code())).into_response()
        }
        Ok(false)
            if method == Method::GET
                && navigation::sudo_enabled()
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
        Ok(false) if navigation::sudo_enabled() => (
            StatusCode::FORBIDDEN,
            oteryn_web::render(&Confirmation {
                language,
                csrf: None,
                journal_available: false,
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
    let Ok(session) = selected_token(&state.pool, request.headers()).await else {
        return private_response(StatusCode::SERVICE_UNAVAILABLE.into_response());
    };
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
    let Ok(session) = selected_token(&state.pool, &headers).await else {
        return private_response(StatusCode::SERVICE_UNAVAILABLE.into_response());
    };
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

pub(super) fn router(pool: PgPool, config: ExportConfig) -> Router {
    router_with_journal_flag(
        pool,
        config,
        std::env::var("OTERYN_PLAYERDATA_JOURNAL_EXPORT_ENABLED").as_deref() == Ok("true"),
    )
}

pub(super) fn router_with_journal_flag(
    pool: PgPool,
    config: ExportConfig,
    journal_enabled: bool,
) -> Router {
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
    };
    Router::new()
        .route(
            "/pl/account/privacy/export",
            get(confirmation)
                .post(handler)
                .layer(Extension(Language::Pl)),
        )
        .route(
            "/en/account/privacy/export",
            get(confirmation)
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
