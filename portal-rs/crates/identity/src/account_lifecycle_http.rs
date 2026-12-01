//! Account UI composition over notification and termination services.
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{ConnectInfo, FromRequest, Multipart, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use oteryn_identity::{
    notification_preferences::{self, Choices, MailLanguage},
    sessions::NotificationAccounts as AccountState,
    termination::{
        self, ActorProof, BoundaryFuture,
        status::{ClosureStatus, PlatformState},
    },
};
use oteryn_web::{
    Language,
    ratelimit::{Keys, NamedPolicy, RateLimiter},
    session::{BrowserSession, SessionLayer},
};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use std::{net::SocketAddr, sync::Arc};
use uuid::Uuid;
#[derive(Clone)]
struct Services {
    limiter: RateLimiter,
    pool: PgPool,
    notifications: Option<Arc<oteryn_notify::Notifications>>,
    termination: termination::Terminations,
    game_enabled: bool,
}
#[derive(Debug)]
pub(crate) struct TerminationBoundary;
impl termination::Boundary for TerminationBoundary {
    fn authorize<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: Uuid,
        proof: &'a ActorProof,
    ) -> BoundaryFuture<'a> {
        Box::pin(async move {
            // Evaluate expiry after the row lock has been acquired, including after any wait.
            let valid: bool = sqlx::query_scalar(
                "WITH locked_session AS MATERIALIZED (
                     SELECT idle_expires_at, absolute_expires_at, sudo_until
                     FROM web_sessions WHERE id_hash=$1 AND account_id=$2 FOR UPDATE
                 )
                 SELECT EXISTS(SELECT 1 FROM locked_session
                     WHERE idle_expires_at>clock_timestamp()
                       AND absolute_expires_at>clock_timestamp()
                       AND sudo_until>clock_timestamp()
                       AND sudo_until<=clock_timestamp()+interval '15 minutes')",
            )
            .bind(Sha256::digest(proof.0.as_bytes()).to_vec())
            .bind(account)
            .fetch_one(&mut **tx)
            .await?;
            if valid {
                Ok(())
            } else {
                Err(termination::Error::Unauthorized)
            }
        })
    }
    fn requested<'a>(
        &'a self,
        _: &'a mut Transaction<'_, Postgres>,
        _: &'a termination::Termination,
    ) -> BoundaryFuture<'a> {
        // Only Game can initialize new closure work.
        Box::pin(async { Err(termination::Error::UnknownState) })
    }
    fn cancelled<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        termination: &'a termination::Termination,
    ) -> BoundaryFuture<'a> {
        Box::pin(async move {
            let issued: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM plat3_closure_work WHERE termination_id=$1 AND close_operation_id IS NOT NULL)")
                .bind(termination.id).fetch_one(&mut **tx).await?;
            if issued {
                return Err(termination::Error::UnknownState);
            }
            Ok(())
        })
    }
    fn check_blockers<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: Uuid,
    ) -> BoundaryFuture<'a> {
        Box::pin(async move {
            if !termination::game_closure::runtime::financial_obligations_clear(tx, account).await?
            {
                return Err(termination::Error::UnknownState);
            }
            // Game's CloseAccount detaches characters after intake. Its finalization
            // proof requires a committed receipt and an empty character projection.
            if termination::has_blocking_email_change(tx, account).await? {
                Err(termination::Error::UnknownState)
            } else {
                Ok(())
            }
        })
    }
    fn revoke<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: Uuid,
        finalizing: bool,
    ) -> BoundaryFuture<'a> {
        Box::pin(async move {
            // Finalization needs the separate Game lifecycle contract and remains unavailable.
            if finalizing {
                return Err(termination::Error::UnknownState);
            }
            oteryn_identity::recovery_key::revoke_authorizations(tx, account).await?;
            sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
                .bind(account)
                .execute(&mut **tx)
                .await?;
            Ok(())
        })
    }
}
pub fn configured_router(pool: PgPool, termination: termination::Terminations) -> Router {
    router(
        pool,
        termination,
        oteryn_identity::navigation::game_closure_enabled(),
    )
}

fn router(pool: PgPool, termination: termination::Terminations, game_enabled: bool) -> Router {
    let notifications = oteryn_notify::Unsubscribe::configured()
        .ok()
        .map(|unsubscribe| {
            Arc::new(oteryn_notify::Notifications {
                pool: pool.clone(),
                accounts: Arc::new(AccountState(pool.clone())),
                unsubscribe,
            })
        });
    let mut sessions = SessionLayer::new(pool.clone());
    sessions.csrf.trusted_origins = std::env::var("OTERYN_PUBLIC_ORIGIN")
        .ok()
        .into_iter()
        .collect();
    let mut routes = Router::new()
        .route("/{lang}/account/notifications", get(preferences).post(save))
        .route("/{lang}/account/privacy/delete", get(deletion))
        .route(
            "/{lang}/account/privacy/delete/cancel",
            axum::routing::post(cancel),
        );
    if termination.accepts_requests() && game_enabled {
        routes = routes.route(
            "/{lang}/account/privacy/delete",
            axum::routing::post(delete),
        );
    }
    if notifications.is_some() {
        routes = routes
            .route("/{lang}/unsubscribe", get(unsubscribe_page))
            .route(
                "/{lang}/unsubscribe/confirm",
                axum::routing::post(confirm_unsubscribe),
            );
    }
    let mut routes = routes.route_layer(axum::middleware::from_fn_with_state(
        sessions,
        oteryn_web::session::middleware,
    ));
    if notifications.is_some() {
        routes = routes.merge(Router::new().route(
            "/{lang}/unsubscribe",
            axum::routing::post(one_click_unsubscribe),
        ));
    }
    let routes = routes
        .with_state(Services {
            limiter: RateLimiter::new(pool.clone()),
            pool,
            notifications,
            termination,
            game_enabled,
        })
        .layer(tower_http::limit::RequestBodyLimitLayer::new(16 * 1024));
    oteryn_web::ratelimit::finish_routes(routes)
        .layer(axum::middleware::from_fn(unsubscribe_referrer))
}

async fn unsubscribe_referrer(request: Request, next: axum::middleware::Next) -> Response {
    let unsubscribe = matches!(
        request.uri().path(),
        "/en/unsubscribe"
            | "/pl/unsubscribe"
            | "/en/unsubscribe/confirm"
            | "/pl/unsubscribe/confirm"
    );
    let mut response = next.run(request).await;
    if unsubscribe {
        response.headers_mut().insert(
            header::REFERRER_POLICY,
            axum::http::HeaderValue::from_static("origin"),
        );
    }
    response
}
fn text(l: Language, key: &str) -> String {
    let source = if l.code() == "en" {
        include_str!("account_lifecycle_en.ftl")
    } else {
        include_str!("account_lifecycle_pl.ftl")
    };
    let Ok(resource) = fluent_bundle::FluentResource::try_new(source.into()) else {
        return String::new();
    };
    let Ok(locale) = l.code().parse() else {
        return String::new();
    };
    let mut bundle = fluent_bundle::FluentBundle::new(vec![locale]);
    if bundle.add_resource(resource).is_err() {
        return String::new();
    }
    bundle
        .get_message(key)
        .and_then(|m| m.value())
        .map(|p| bundle.format_pattern(p, None, &mut vec![]).into_owned())
        .unwrap_or_default()
}
#[derive(Template)]
#[template(
    path = "account/lifecycle.html",
    config = "../../templates/account/lifecycle/askama.toml"
)]
struct Page {
    lang: String,
    title: String,
    csrf: String,
    action: String,
    delete: bool,
    pending: bool,
    closure: Option<ClosureStatus>,
    request_enabled: bool,
    unsubscribe: bool,
    token: String,
    mail_locale: String,
    choices: Choices,
}
impl Page {
    fn shell_text(&self, key: &str) -> String {
        oteryn_ui::text(&self.lang, key)
    }

    fn overview_enabled(&self) -> bool {
        oteryn_identity::navigation::overview_enabled()
    }

    fn sudo_path(&self) -> Option<String> {
        use oteryn_identity::navigation::SudoReturn;
        (!self.action.is_empty()).then(|| SudoReturn::Closure.sudo_path(&self.lang))
    }

    fn text(&self, key: &str) -> String {
        text(
            if self.lang == "en" {
                Language::En
            } else {
                Language::Pl
            },
            key,
        )
    }
}
async fn page(
    l: Language,
    s: &BrowserSession,
    action: &str,
    delete: bool,
    unsubscribe: bool,
    token: String,
) -> Result<Page, StatusCode> {
    Ok(Page {
        lang: l.code().into(),
        title: text(
            l,
            if delete {
                "closure-title"
            } else if unsubscribe {
                "unsubscribe"
            } else {
                "preferences"
            },
        ),
        csrf: s
            .csrf_token()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
        action: action.into(),
        delete,
        pending: false,
        closure: None,
        request_enabled: false,
        unsubscribe,
        token,
        mail_locale: l.code().into(),
        choices: Choices::default(),
    })
}
fn render(p: Page) -> Response {
    let mut r = oteryn_web::render(&p);
    r.headers_mut().insert(
        "cache-control",
        axum::http::HeaderValue::from_static("no-store"),
    );
    r
}
async fn preferences(
    State(st): State<Services>,
    Extension(l): Extension<Language>,
    Extension(s): Extension<BrowserSession>,
) -> Result<Response, StatusCode> {
    let id = s.account_id().await.ok_or(StatusCode::FORBIDDEN)?;
    let mut p = page(l, &s, "", false, false, String::new()).await?;
    let preferences = notification_preferences::current(&st.pool, id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::FORBIDDEN)?;
    p.mail_locale = preferences.language;
    p.choices = preferences.choices;
    Ok(render(p))
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PreferenceInput {
    _csrf: String,
    news_email: Option<String>,
    news_portal: Option<String>,
    support_email: Option<String>,
    support_portal: Option<String>,
    events_email: Option<String>,
    forum_digest_email: Option<String>,
    mail_locale: Option<MailLanguage>,
    operational_email: Option<String>,
    operational_present: Option<String>,
}
fn boolean(v: Option<String>) -> Result<bool, StatusCode> {
    match v.as_deref() {
        None => Ok(false),
        Some("true") => Ok(true),
        _ => Err(StatusCode::UNPROCESSABLE_ENTITY),
    }
}
async fn rate(
    limiter: &RateLimiter,
    headers: &HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    account: Option<Uuid>,
    l: Language,
    policy: NamedPolicy,
    token: Option<&str>,
) -> Result<(), Box<Response>> {
    let Some(Extension(ConnectInfo(peer))) = peer else {
        return Err(Box::new(
            oteryn_web::ratelimit::Denial::Unavailable.response(l, false),
        ));
    };
    let source = limiter
        .trusted_proxies
        .client_ip(peer, headers)
        .map_err(|e| Box::new(e.response(l, false)))?;
    let mut keys = Keys::source(source);
    keys.account = account.map(|a| a.to_string());
    keys.token = token.map(|t| format!("{:x}", Sha256::digest(t.as_bytes())));
    limiter
        .check(policy, &[keys])
        .await
        .map_err(|e| Box::new(e.response(l, false)))
}
async fn save(
    State(st): State<Services>,
    supplied: Option<Extension<RateLimiter>>,
    Extension(l): Extension<Language>,
    Extension(s): Extension<BrowserSession>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Form(input): Form<PreferenceInput>,
) -> Result<Response, StatusCode> {
    let limiter = supplied.map(|v| v.0).unwrap_or_else(|| st.limiter.clone());
    let id = s.account_id().await.ok_or(StatusCode::FORBIDDEN)?;
    if let Err(r) = rate(
        &limiter,
        &headers,
        peer,
        Some(id),
        l,
        NamedPolicy::IdentitySecurityMutation,
        None,
    )
    .await
    {
        return Ok(*r);
    }
    if input.mail_locale.is_none()
        && (input.events_email.is_some() || input.forum_digest_email.is_some())
    {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let choices = Choices {
        news: (boolean(input.news_email)?, boolean(input.news_portal)?),
        support: (
            boolean(input.support_email)?,
            boolean(input.support_portal)?,
        ),
        events: boolean(input.events_email)?,
        forum_digest: boolean(input.forum_digest_email)?,
        operational: if boolean(input.operational_present)? {
            Some(boolean(input.operational_email)?)
        } else if input.operational_email.is_some() {
            return Err(StatusCode::UNPROCESSABLE_ENTITY);
        } else {
            None
        },
    };
    let actor = oteryn_identity::mutation_actor::MutationActor::browser(
        id,
        s.csrf_token()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
    );
    if !notification_preferences::save(&st.pool, &actor, input.mail_locale, choices)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(Redirect::to(&format!("/{}/account/notifications", l.code())).into_response())
}
#[derive(serde::Deserialize, Default)]
struct Token {
    #[serde(default)]
    token: String,
}
async fn unsubscribe_page(
    State(st): State<Services>,
    supplied: Option<Extension<RateLimiter>>,
    Extension(l): Extension<Language>,
    Extension(s): Extension<BrowserSession>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<Token>,
) -> Result<Response, StatusCode> {
    if q.token.is_empty() {
        return Ok(oteryn_web::render(&Message {
            lang: l.code(),
            title: text(l, "unsubscribe-link-required"),
        }));
    }
    unsubscribe_target(&st, &q.token)?;
    let limiter = supplied.map(|v| v.0).unwrap_or_else(|| st.limiter.clone());
    if let Err(response) = rate(
        &limiter,
        &headers,
        peer,
        None,
        l,
        NamedPolicy::IdentityEmailToken,
        Some(&q.token),
    )
    .await
    {
        return Ok(*response);
    }
    let action = format!("/{}/unsubscribe/confirm", l.code());
    Ok(render(page(l, &s, &action, false, true, q.token).await?))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct UnsubscribeConfirmation {
    _csrf: String,
    token: String,
}

async fn confirm_unsubscribe(
    State(st): State<Services>,
    supplied: Option<Extension<RateLimiter>>,
    Extension(l): Extension<Language>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Form(input): Form<UnsubscribeConfirmation>,
) -> Result<Response, StatusCode> {
    let limiter = supplied.map(|v| v.0).unwrap_or_else(|| st.limiter.clone());
    unsubscribe(&st, &limiter, l, peer, &headers, &input.token).await
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct OneClick {
    #[serde(rename = "List-Unsubscribe")]
    action: String,
}

async fn one_click(request: Request, multipart: bool) -> Result<(), StatusCode> {
    let invalid = StatusCode::UNPROCESSABLE_ENTITY;
    let action = if multipart {
        let mut fields = Multipart::from_request(request, &())
            .await
            .map_err(|_| invalid)?;
        let field = fields
            .next_field()
            .await
            .map_err(|_| invalid)?
            .ok_or(invalid)?;
        if field.name() != Some("List-Unsubscribe") || field.file_name().is_some() {
            return Err(invalid);
        }
        let action = field.text().await.map_err(|_| invalid)?;
        if fields.next_field().await.map_err(|_| invalid)?.is_some() {
            return Err(invalid);
        }
        action
    } else {
        Form::<OneClick>::from_request(request, &())
            .await
            .map_err(|_| invalid)?
            .0
            .action
    };
    if action != "One-Click" {
        return Err(invalid);
    }
    Ok(())
}

async fn one_click_unsubscribe(
    State(st): State<Services>,
    supplied: Option<Extension<RateLimiter>>,
    Extension(l): Extension<Language>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    axum::extract::Query(q): axum::extract::Query<Token>,
    request: Request,
) -> Result<Response, StatusCode> {
    let headers = request.headers().clone();
    if headers.contains_key(header::ORIGIN)
        || headers.contains_key("sec-fetch-site")
        || headers.contains_key("sec-fetch-mode")
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .filter(|kind| {
            kind.eq_ignore_ascii_case("application/x-www-form-urlencoded")
                || kind.eq_ignore_ascii_case("multipart/form-data")
        })
        .ok_or(StatusCode::UNSUPPORTED_MEDIA_TYPE)?;
    let multipart = content_type.eq_ignore_ascii_case("multipart/form-data");
    one_click(request, multipart).await?;
    let limiter = supplied.map(|v| v.0).unwrap_or_else(|| st.limiter.clone());
    unsubscribe(&st, &limiter, l, peer, &headers, &q.token).await
}

fn unsubscribe_target<'a>(
    st: &'a Services,
    token: &str,
) -> Result<(&'a oteryn_notify::Notifications, Uuid), StatusCode> {
    if token.is_empty() || token.len() > 256 {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let notifications = st
        .notifications
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let (account, _) = notifications
        .unsubscribe
        .verify(
            token,
            sqlx::types::time::OffsetDateTime::now_utc().unix_timestamp(),
        )
        .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    Ok((notifications, account))
}

async fn unsubscribe(
    st: &Services,
    limiter: &RateLimiter,
    l: Language,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: &HeaderMap,
    token: &str,
) -> Result<Response, StatusCode> {
    let (notifications, account) = unsubscribe_target(st, token)?;
    if let Err(r) = rate(
        limiter,
        headers,
        peer,
        None,
        l,
        NamedPolicy::IdentityEmailToken,
        Some(token),
    )
    .await
    {
        return Ok(*r);
    }
    let mut tx = st
        .pool
        .begin()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    oteryn_db::mutation_budget(&mut tx)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM accounts WHERE id = $1 FOR UPDATE")
        .bind(account)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    notifications
        .unsubscribe(&mut tx, token)
        .await
        .map_err(|error| {
            if error.is::<sqlx::Error>() {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::UNPROCESSABLE_ENTITY
            }
        })?;
    tx.commit()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let mut r = oteryn_web::render(&Message {
        lang: l.code(),
        title: text(l, "unsubscribed"),
    });
    r.headers_mut().insert(
        "cache-control",
        axum::http::HeaderValue::from_static("no-store"),
    );
    Ok(r)
}
async fn deletion(
    State(st): State<Services>,
    Extension(l): Extension<Language>,
    Extension(s): Extension<BrowserSession>,
) -> Result<Response, StatusCode> {
    let id = s.account_id().await.ok_or(StatusCode::FORBIDDEN)?;
    let closure = st.termination.latest_status(id).await.map_err(failure)?;
    let intake_enabled = st.termination.accepts_requests() && st.game_enabled;
    if closure.is_none() && !intake_enabled {
        return Err(StatusCode::NOT_FOUND);
    }
    let pending = closure.as_ref().is_some_and(|state| {
        matches!(
            state.platform,
            PlatformState::Scheduled | PlatformState::Pending
        )
    });
    let request_enabled = intake_enabled
        && closure
            .as_ref()
            .is_none_or(|state| state.platform == PlatformState::Cancelled);
    let action = if pending
        && closure
            .as_ref()
            .is_some_and(|state| st.game_enabled || !state.close_issued)
    {
        format!("/{}/account/privacy/delete/cancel", l.code())
    } else if request_enabled {
        format!("/{}/account/privacy/delete", l.code())
    } else {
        String::new()
    };
    let mut page = page(l, &s, &action, true, false, String::new()).await?;
    page.pending = pending;
    page.closure = closure;
    page.request_enabled = request_enabled;
    Ok(render(page))
}

pub fn configured_operator_router(pool: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    let routes = oteryn_admin::web::configured_guard(
        Router::new()
            .route("/admin/account-closure", get(operator_status))
            .with_state(pool.clone()),
        pool,
        oteryn_admin::rbac::Permission::ViewAudit,
    )?;
    Ok(oteryn_web::ratelimit::finish_routes(routes))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ClosureLookup {
    lang: Option<String>,
    reference: Option<String>,
}

#[derive(Template)]
#[template(
    path = "account/lifecycle/operator.html",
    config = "../../templates/account/lifecycle/askama.toml"
)]
struct OperatorPage {
    lang: Language,
    reference: String,
    closure: Option<ClosureStatus>,
}

impl OperatorPage {
    fn text(&self, key: &str) -> String {
        text(self.lang, key)
    }
}

async fn operator_status(
    State(pool): State<PgPool>,
    Extension(lang): Extension<Language>,
    Query(query): Query<ClosureLookup>,
) -> Result<Response, StatusCode> {
    let lang = match query.lang.as_deref() {
        Some("pl") => Language::Pl,
        Some("en") => Language::En,
        None => lang,
        _ => return Err(StatusCode::UNPROCESSABLE_ENTITY),
    };
    let closure = match query.reference.as_deref() {
        None => None,
        Some(reference) => termination::status::operator_status(&pool, reference)
            .await
            .map_err(failure)?,
    };
    let reference = query.reference.unwrap_or_default();
    Ok(oteryn_web::render(&OperatorPage {
        lang,
        reference,
        closure,
    }))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteInput {
    _csrf: String,
    current_password: String,
    #[serde(default)]
    confirmation: String,
}
fn proof(headers: &HeaderMap) -> ActorProof {
    ActorProof(
        headers
            .get_all("cookie")
            .iter()
            .filter_map(|field| field.to_str().ok())
            .flat_map(|field| field.split(';'))
            .filter_map(|pair| pair.trim().split_once('='))
            .find_map(|(name, value)| (name == oteryn_web::session::COOKIE_NAME).then_some(value))
            .unwrap_or_default()
            .into(),
    )
}
fn failure(e: termination::Error) -> StatusCode {
    match e {
        termination::Error::InvalidInput => StatusCode::UNPROCESSABLE_ENTITY,
        termination::Error::Unauthorized => StatusCode::FORBIDDEN,
        termination::Error::NoPending => StatusCode::NOT_FOUND,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}
async fn delete(
    State(st): State<Services>,
    supplied: Option<Extension<RateLimiter>>,
    Extension(l): Extension<Language>,
    Extension(s): Extension<BrowserSession>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Form(input): Form<DeleteInput>,
) -> Result<Response, StatusCode> {
    let limiter = supplied.map(|v| v.0).unwrap_or_else(|| st.limiter.clone());
    let id = s.account_id().await.ok_or(StatusCode::FORBIDDEN)?;
    if let Err(r) = rate(
        &limiter,
        &headers,
        peer,
        Some(id),
        l,
        NamedPolicy::IdentityTermination,
        None,
    )
    .await
    {
        return Ok(*r);
    }
    st.termination
        .request(
            id,
            &proof(&headers),
            &input.current_password,
            &input.confirmation,
        )
        .await
        .map_err(failure)?;
    Ok(Redirect::to(&format!("/{}/login", l.code())).into_response())
}
async fn cancel(
    State(st): State<Services>,
    supplied: Option<Extension<RateLimiter>>,
    Extension(l): Extension<Language>,
    Extension(s): Extension<BrowserSession>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Form(input): Form<DeleteInput>,
) -> Result<Response, StatusCode> {
    let limiter = supplied.map(|v| v.0).unwrap_or_else(|| st.limiter.clone());
    let id = s.account_id().await.ok_or(StatusCode::FORBIDDEN)?;
    if !st.termination.has_pending(id).await.map_err(failure)? {
        return Err(StatusCode::NOT_FOUND);
    }
    if let Err(r) = rate(
        &limiter,
        &headers,
        peer,
        Some(id),
        l,
        NamedPolicy::IdentitySecurityMutation,
        None,
    )
    .await
    {
        return Ok(*r);
    }
    st.termination
        .cancel(id, &proof(&headers), &input.current_password)
        .await
        .map_err(failure)?;
    Ok(Redirect::to(&format!("/{}/account/privacy/delete", l.code())).into_response())
}

#[derive(Template)]
#[template(
    source = "<!doctype html><html lang=\"{{ lang }}\"><head><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{{ title }}</title></head><body><main><h1>{{ title }}</h1></main></body></html>",
    ext = "html"
)]
struct Message<'a> {
    lang: &'a str,
    title: String,
}

#[cfg(test)]
pub(crate) async fn test_termination_actor(
    pool: &PgPool,
    account: Uuid,
    password: &str,
) -> Result<ActorProof, Box<dyn std::error::Error>> {
    let hash = oteryn_identity::password::hash(password)?;
    sqlx::query("UPDATE accounts SET password_hash=$2 WHERE id=$1")
        .bind(account)
        .bind(hash)
        .execute(pool)
        .await?;
    let token = oteryn_identity::mfa::random_token()?;
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,sudo_until)
                 VALUES($1,$2,$3,'closure financial fixture',now()+interval '1 hour',now()+interval '1 day',now()+interval '5 minutes')")
        .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(account).bind(oteryn_identity::mfa::random_token()?).execute(pool).await?;
    Ok(ActorProof(token))
}

#[cfg(test)]
pub(crate) async fn request_test_termination(
    pool: &PgPool,
    account: Uuid,
) -> Result<termination::Result<termination::Termination>, Box<dyn std::error::Error>> {
    let password = "closure financial fixture password";
    let actor = test_termination_actor(pool, account, password).await?;
    let service = test_game_terminations(pool)?;
    Ok(service
        .request(account, &actor, password, "TERMINATE")
        .await)
}

#[cfg(test)]
fn test_game_terminations(
    pool: &PgPool,
) -> Result<termination::Terminations, Box<dyn std::error::Error>> {
    // Accepting a request must initialize Game closure work in the same transaction.
    let boundary = termination::game_closure::runtime::Config::load(|key| match key {
        "PORTAL_ACCOUNT_CLOSURE_ENABLED" => Some("true".into()),
        "PORTAL_ACCOUNT_CLOSURE_RECOVERY_GENERATION" => Some("3".into()),
        _ => None,
    })?
    .boundary(Arc::new(TerminationBoundary), true)?
    .ok_or("closure boundary disabled")?;
    Ok(termination::Terminations::new(
        pool.clone(),
        termination::Config {
            enabled: true,
            ..Default::default()
        },
        boundary,
    )?)
}

#[cfg(test)]
mod deletion_tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Method, Request},
    };
    use std::time::Duration;
    use tower::ServiceExt;

    #[tokio::test]
    async fn postgres_logout_wins_before_closure_request() -> Result<(), Box<dyn std::error::Error>>
    {
        check_sudo_race(false).await
    }

    #[tokio::test]
    async fn postgres_expired_sudo_wins_before_closure_cancellation()
    -> Result<(), Box<dyn std::error::Error>> {
        check_sudo_race(true).await
    }

    async fn check_sudo_race(cancel: bool) -> Result<(), Box<dyn std::error::Error>> {
        let Some(_guard) = oteryn_db::test_support::global_lock_guard().await? else {
            eprintln!("SKIPPED PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(());
        };
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let (pool, admin, schema) = crate::privacy_web::test_support::database(&url).await?;
        let result = sudo_race(&pool, cancel).await;
        crate::privacy_web::test_support::close(pool, admin, schema).await?;
        let (result, pending) = result?;
        assert!(
            matches!(result, Err(termination::Error::Unauthorized)),
            "{result:?}"
        );
        assert_eq!(pending, cancel);
        Ok(())
    }

    async fn sudo_race(
        pool: &PgPool,
        cancel: bool,
    ) -> Result<(termination::Result<()>, bool), Box<dyn std::error::Error>> {
        let account = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale)
             VALUES('closure-race@example.test','!fixture','active','en') RETURNING id",
        )
        .fetch_one(pool)
        .await?;
        let password = "closure race fixture password";
        let service = test_game_terminations(pool)?;
        if cancel {
            let actor = test_termination_actor(pool, account, password).await?;
            service
                .request(account, &actor, password, "TERMINATE")
                .await?;
        }
        let actor = test_termination_actor(pool, account, password).await?;
        let mut revocation = pool.begin().await?;
        let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *revocation)
            .await?;
        let change = if cancel {
            "UPDATE web_sessions SET sudo_until=clock_timestamp() WHERE id_hash=$1"
        } else {
            "DELETE FROM web_sessions WHERE id_hash=$1"
        };
        assert_eq!(
            sqlx::query(change)
                .bind(Sha256::digest(actor.0.as_bytes()).to_vec())
                .execute(&mut *revocation)
                .await?
                .rows_affected(),
            1
        );
        let mutation = async {
            if cancel {
                service.cancel(account, &actor, password).await
            } else {
                service
                    .request(account, &actor, password, "TERMINATE")
                    .await
                    .map(|_| ())
            }
        };
        tokio::pin!(mutation);
        let result = tokio::select! {
            result = &mut mutation => {
                revocation.commit().await?;
                result
            }
            blocked = tokio::time::timeout(Duration::from_secs(5), wait_for_session_lock(pool, holder)) => {
                blocked??;
                revocation.commit().await?;
                mutation.await
            }
        };
        Ok((result, service.has_pending(account).await?))
    }

    async fn wait_for_session_lock(pool: &PgPool, holder: i32) -> Result<(), sqlx::Error> {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity
                               WHERE wait_event_type='Lock' AND $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(holder)
            .fetch_one(pool)
            .await?;
            if waiting {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn postgres_closure_cancels_only_unapproved_staff_email_proposals()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard()
            .await?
            .ok_or("PostgreSQL is required")?;
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let (pool, admin, schema) = crate::privacy_web::test_support::database(&url).await?;
        let result = exercise_email_proposal_closure(&pool).await;
        crate::privacy_web::test_support::close(pool, admin, schema).await?;
        result
    }

    async fn exercise_email_proposal_closure(
        pool: &PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // Ordinary changes still block closure even before the staff columns exist.
        check_email_proposal_closure(pool, Language::En, None).await?;
        // A database that ran integration-19 retains these columns after rollback.
        sqlx::query(
            "ALTER TABLE account_email_changes
             ADD COLUMN initiated_by_staff boolean NOT NULL DEFAULT false,
             ADD COLUMN owner_approved_at timestamptz CHECK (owner_approved_at IS NULL OR initiated_by_staff)",
        )
        .execute(pool)
        .await?;
        check_email_proposal_closure(pool, Language::En, Some(true)).await?;
        for language in [Language::En, Language::Pl] {
            check_email_proposal_closure(pool, language, Some(false)).await?;
        }
        Ok(())
    }

    async fn check_email_proposal_closure(
        pool: &PgPool,
        language: Language,
        staff_proposal_approved: Option<bool>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let locale = language.code();
        let email = format!("closure-{}@example.test", Uuid::now_v7());
        let proposed_email = format!("next-{email}");
        let token = oteryn_identity::mfa::random_token()?;
        let revert = oteryn_identity::mfa::random_token()?;
        let account: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES($1,'!fixture','active',$2,now()) RETURNING id",
        )
        .bind(&email)
        .bind(locale)
        .fetch_one(pool)
        .await?;
        let change: Uuid = sqlx::query_scalar(
            "INSERT INTO account_email_changes(account_id,kind,old_email,new_email,
                confirmation_hash,revert_hash,immediate,apply_after,expires_at,revert_until)
             VALUES($1,'primary',$2,$3,$4,$5,false,
                now()+interval '7 days',now()+interval '8 days',now()+interval '30 days')
             RETURNING id",
        )
        .bind(account)
        .bind(&email)
        .bind(&proposed_email)
        .bind(Sha256::digest(token.as_bytes()).to_vec())
        .bind(Sha256::digest(revert.as_bytes()).to_vec())
        .fetch_one(pool)
        .await?;
        if let Some(approved) = staff_proposal_approved {
            sqlx::query(
                "UPDATE account_email_changes SET initiated_by_staff=true,
                    owner_approved_at=CASE WHEN $2 THEN now() END WHERE id=$1",
            )
            .bind(change)
            .bind(approved)
            .execute(pool)
            .await?;
        }
        let cancelled = || {
            sqlx::query_scalar::<_, bool>(
                "SELECT cancelled_at IS NOT NULL FROM account_email_changes WHERE id=$1",
            )
            .bind(change)
            .fetch_one(pool)
        };
        let address_available = async || {
            let mut conn = pool.acquire().await?;
            oteryn_identity::accounts::address_available(&mut conn, None, &proposed_email).await
        };
        let password = "proposal closure fixture password";
        let actor = test_termination_actor(pool, account, password).await?;
        let csrf: String =
            sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
                .bind(Sha256::digest(actor.0.as_bytes()).to_vec())
                .fetch_one(pool)
                .await?;
        let peer: SocketAddr = "127.0.0.1:12345".parse()?;
        let app = |game_enabled| -> Result<_, Box<dyn std::error::Error>> {
            Ok(
                router(pool.clone(), test_game_terminations(pool)?, game_enabled)
                    .layer(Extension(language))
                    .layer(Extension(ConnectInfo(peer))),
            )
        };
        let path = format!("/{locale}/account/privacy/delete");
        let cookie = format!("{}={}", oteryn_web::session::COOKIE_NAME, actor.0);
        let request = |method, csrf: &str, password: &str, confirmation: &str| {
            Ok::<_, Box<dyn std::error::Error>>(
                Request::builder()
                    .method(method)
                    .uri(&path)
                    .header(header::COOKIE, &cookie)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(serde_urlencoded::to_string([
                        ("_csrf", csrf),
                        ("current_password", password),
                        ("confirmation", confirmation),
                    ])?))?,
            )
        };
        let submit = || request(Method::POST, &csrf, password, "TERMINATE");
        let get = || request(Method::GET, "", "", "");
        let service = test_game_terminations(pool)?;
        let enabled = app(true)?;
        if staff_proposal_approved != Some(false) {
            assert_eq!(
                enabled.oneshot(submit()?).await?.status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
            assert!(!cancelled().await?);
            assert!(!service.has_pending(account).await?);
            return Ok(());
        }

        let disabled = app(false)?;
        let closure_link = |pending| {
            oteryn_identity::navigation::overview_actions(locale, false, pending)
                .iter()
                .any(|link| link.url == path)
        };
        assert_eq!(
            closure_link(false),
            oteryn_identity::navigation::closure_enabled()
        );
        assert_eq!(
            disabled.clone().oneshot(get()?).await?.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            disabled.clone().oneshot(submit()?).await?.status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
        let notifications = disabled
            .oneshot(
                Request::get(format!("/{locale}/account/notifications"))
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(notifications.status(), StatusCode::OK);
        let response = enabled.clone().oneshot(get()?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = axum::body::to_bytes(response.into_body(), 64 * 1024).await?;
        assert!(std::str::from_utf8(&html)?.contains(&format!("action=\"{path}\"")));
        for (csrf, password, confirmation, status) in [
            ("invalid", password, "TERMINATE", StatusCode::FORBIDDEN),
            (&csrf, "wrong password", "TERMINATE", StatusCode::FORBIDDEN),
            (
                &csrf,
                password,
                "incorrect",
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ] {
            let response = enabled
                .clone()
                .oneshot(request(Method::POST, csrf, password, confirmation)?)
                .await?;
            assert_eq!(response.status(), status);
        }
        assert!(!cancelled().await?);
        assert!(!service.has_pending(account).await?);
        assert!(!address_available().await?);

        sqlx::query(
            "INSERT INTO account_email_change_mail(change_id,recipient,subject,body)
             VALUES ($1,$2,'Email security',$3)",
        )
        .bind(change)
        .bind(&email)
        .bind(format!(
            "Review the requested change.\n\nhttps://portal.example.test/{locale}/account/security/email"
        ))
        .execute(pool)
        .await?;
        let response = enabled.clone().oneshot(submit()?).await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "locale {locale}");
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("/{locale}/login")
        );
        assert!(cancelled().await?);
        assert!(address_available().await?);
        assert_eq!(
            enabled.oneshot(submit()?).await?.status(),
            StatusCode::FORBIDDEN
        );
        let work_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM account_terminations t
             JOIN plat3_closure_work w ON w.termination_id=t.id AND w.account_id=t.account_id
             JOIN account_termination_events e ON e.termination_id=t.id AND e.kind='requested'
             WHERE t.account_id=$1 AND t.cancelled_at IS NULL AND t.finalized_at IS NULL
                AND w.close_operation_id IS NULL AND w.resolution IS NULL AND NOT w.invalid",
        )
        .bind(account)
        .fetch_one(pool)
        .await?;
        assert_eq!(work_count, 1);
        assert!(closure_link(true));

        // Recreate the service and read the results with a newly authenticated session.
        let service = test_game_terminations(pool)?;
        let status = service
            .latest_status(account)
            .await?
            .ok_or("closure missing")?;
        assert_eq!(status.platform, PlatformState::Scheduled);
        assert_eq!(
            termination::status::operator_status(pool, &status.id.to_string())
                .await?
                .as_ref(),
            Some(&status)
        );
        let fresh_actor = test_termination_actor(pool, account, password).await?;
        let retry = service
            .request(account, &fresh_actor, password, "TERMINATE")
            .await?;
        assert_eq!(retry.id, status.id);
        assert_eq!(retry.scheduled_for, status.scheduled_for);
        let fresh_cookie = format!("{}={}", oteryn_web::session::COOKIE_NAME, fresh_actor.0);
        let response = app(false)?
            .oneshot(
                Request::get(&path)
                    .header(header::COOKIE, &fresh_cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = axum::body::to_bytes(response.into_body(), 64 * 1024).await?;
        assert!(std::str::from_utf8(&html)?.contains(&format!("action=\"{path}/cancel\"")));
        let export_csrf: String =
            sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
                .bind(Sha256::digest(fresh_actor.0.as_bytes()).to_vec())
                .fetch_one(pool)
                .await?;
        let export = crate::export_http::router_with_journal_flag(
            pool.clone(),
            oteryn_identity::export::ExportConfig { enabled: true },
            false,
        )
        .layer(Extension(ConnectInfo(peer)));
        let response = export
            .oneshot(
                Request::post(format!("/{locale}/account/privacy/export"))
                    .header(header::COOKIE, &fresh_cookie)
                    .header("x-csrf-token", export_csrf)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
        let exported: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(
            exported["account_terminations"][0]["id"],
            status.id.to_string()
        );
        let proposal = &exported["account_email_changes"][0];
        assert_eq!(proposal["id"], change.to_string());
        assert!(proposal["cancelled_at"].is_string());

        let email_changes = oteryn_identity::email_change::Service {
            pool: pool.clone(),
            enabled: true,
            security: Arc::new(oteryn_identity::email_change::TransactionalSecurity(
                oteryn_identity::mfa::Mfa::new(pool.clone(), [9; 32]),
            )),
            origin: "https://portal.example.test".into(),
        };
        use oteryn_identity::email_change::Outcome;
        assert_eq!(email_changes.confirm(&token).await?, Outcome::Refused);
        assert_eq!(email_changes.revert(&revert).await?, Outcome::Refused);
        let sender = Arc::new(oteryn_notify::CaptureSender::default());
        let worker = oteryn_identity::email_change::Worker {
            service: email_changes,
            sender: sender.clone(),
        };
        worker.tick().await?;
        assert!(
            sender
                .emails
                .lock()
                .map_err(|_| "capture sender lock poisoned")?
                .is_empty()
        );
        assert!(cancelled().await?);
        Ok(())
    }

    #[tokio::test]
    async fn postgres_delete_with_character_creates_pending_game_closure()
    -> Result<(), Box<dyn std::error::Error>> {
        let Some(_guard) = oteryn_db::test_support::global_lock_guard().await? else {
            eprintln!("SKIPPED PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(());
        };
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let (pool, admin, schema) = crate::privacy_web::test_support::database(&url).await?;
        let result = post_delete_with_character(&pool).await;
        crate::privacy_web::test_support::close(pool, admin, schema).await?;
        result
    }

    async fn post_delete_with_character(pool: &PgPool) -> Result<(), Box<dyn std::error::Error>> {
        let account: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale)
             VALUES('closure@example.test','!fixture','active','en') RETURNING id",
        )
        .fetch_one(pool)
        .await?;
        let character = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
             VALUES($1,$2,$3,'Closure Fixture','AVAILABLE')",
        )
        .bind(account)
        .bind(character)
        .bind(Uuid::now_v7())
        .execute(pool)
        .await?;
        let password = "closure fixture password";
        let actor = test_termination_actor(pool, account, password).await?;
        let csrf: String =
            sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
                .bind(Sha256::digest(actor.0.as_bytes()).to_vec())
                .fetch_one(pool)
                .await?;
        let form = serde_urlencoded::to_string([
            ("_csrf", csrf.as_str()),
            ("current_password", password),
            ("confirmation", "TERMINATE"),
        ])?;
        let peer: SocketAddr = "127.0.0.1:12345".parse()?;
        let response = router(pool.clone(), test_game_terminations(pool)?, true)
            .layer(Extension(Language::En))
            .layer(Extension(ConnectInfo(peer)))
            .oneshot(
                Request::post("/en/account/privacy/delete")
                    .header(
                        "cookie",
                        format!("{}={}", oteryn_web::session::COOKIE_NAME, actor.0),
                    )
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(form))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok()),
            Some("/en/login")
        );
        let work_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM account_terminations t JOIN plat3_closure_work w
                 ON w.termination_id=t.id AND w.account_id=t.account_id
             WHERE t.account_id=$1 AND t.cancelled_at IS NULL AND t.finalized_at IS NULL
                 AND w.close_operation_id IS NULL AND w.resolution IS NULL AND NOT w.invalid",
        )
        .bind(account)
        .fetch_one(pool)
        .await?;
        assert_eq!(work_count, 1);
        let projected_character: Uuid =
            sqlx::query_scalar("SELECT character_id FROM account_characters WHERE account_id=$1")
                .bind(account)
                .fetch_one(pool)
                .await?;
        assert_eq!(projected_character, character);
        Ok(())
    }
}
#[cfg(test)]
mod proof_tests {
    use super::*;

    #[test]
    fn r9_termination_proof_reads_second_cookie_field()
    -> Result<(), axum::http::header::InvalidHeaderValue> {
        let mut headers = HeaderMap::new();
        headers.append("cookie", "lang=en".parse()?);
        headers.append("cookie", "__Host-oteryn_session=session-id".parse()?);
        assert_eq!(proof(&headers).0, "session-id");
        Ok(())
    }
}
