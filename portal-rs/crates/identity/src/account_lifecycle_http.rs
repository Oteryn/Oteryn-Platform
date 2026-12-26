//! Account UI composition over notification and termination services.
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{
        ConnectInfo, FromRequest, Multipart, Path, Query, Request, State, rejection::FormRejection,
    },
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
    chrome::OwnerLink,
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
    intake_enabled: bool,
    closure_actions: ClosureActions,
}

/// Which closure actions an owner may take now, from the live closure status.
#[derive(Clone, Copy)]
pub(super) struct ClosureActions {
    intake_enabled: bool,
    game_enabled: bool,
}

impl ClosureActions {
    pub(super) fn new(intake_enabled: bool, game_enabled: bool) -> Self {
        Self {
            intake_enabled: intake_enabled && game_enabled,
            game_enabled,
        }
    }

    /// A new request needs open intake and no closure that is pending or
    /// still waiting for its Game restoration, decided as new intake decides
    /// it rather than from the displayed Game state.
    fn intake_available(self, status: Option<&ClosureStatus>) -> bool {
        self.intake_enabled
            && status.is_none_or(|state| {
                state.platform == PlatformState::Cancelled && !state.restoration_pending
            })
    }

    /// A pending closure can be cancelled unless its Game close was issued
    /// while the Game closure boundary is off.
    fn cancellation_available(self, status: Option<&ClosureStatus>) -> bool {
        status.is_some_and(|state| pending(state) && (self.game_enabled || !state.close_issued))
    }

    pub(super) async fn authorize_sudo<'a>(
        self,
        db: impl sqlx::PgExecutor<'a>,
        owner: Uuid,
    ) -> Result<(), StatusCode> {
        let status = ClosureStatus::for_owner(db, owner).await.map_err(failure)?;
        if self.intake_available(status.as_ref()) || self.cancellation_available(status.as_ref()) {
            Ok(())
        } else {
            Err(StatusCode::NOT_FOUND)
        }
    }
}

fn pending(state: &ClosureStatus) -> bool {
    matches!(
        state.platform,
        PlatformState::Scheduled | PlatformState::Pending
    )
}
#[derive(Debug)]
pub(crate) struct TerminationBoundary;
impl termination::Boundary for TerminationBoundary {
    // Intake and cancellation both require a recently confirmed password.
    // The transaction keeps the session row locked across the lifecycle writes.
    fn authorize<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: Uuid,
        proof: &'a ActorProof,
    ) -> BoundaryFuture<'a> {
        Box::pin(async move {
            lock_closure_sudo(tx, account, proof).await?;
            Ok(())
        })
    }

    // Intake revokes the initiating session. Keep its locked deadline so
    // the transaction can check the database clock after revocation.
    // The account lock keeps the validated security generation stable until
    // the intake transaction advances it.
    fn before_revocation<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        account: Uuid,
        proof: &'a ActorProof,
    ) -> termination::RevocationAuthorization<'a> {
        Box::pin(async move {
            let deadline = lock_closure_sudo(tx, account, proof).await?;
            Ok(Some(deadline))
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
            if oteryn_identity::email_change::has_pending(tx, account).await? {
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
            // Under the account lock, only unapproved or expired requests can
            // remain after the closure blockers have been checked.
            oteryn_identity::email_change::cancel_pending(tx, account).await?;
            oteryn_identity::recovery_key::revoke_authorizations(tx, account).await?;
            sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
                .bind(account)
                .execute(&mut **tx)
                .await?;
            Ok(())
        })
    }
}
/// Fails when the unsubscribe signer is configured but unusable, rather
/// than serving without the unsubscribe routes.
pub fn configured_router(
    pool: PgPool,
    termination: termination::Terminations,
) -> Result<Router, Box<dyn std::error::Error>> {
    let signer = oteryn_notify::Unsubscribe::configured_if_set().map_err(|_| {
        "OTERYN_NOTIFY_UNSUBSCRIBE_URL is not a usable portal unsubscribe route \
         (https://host/unsubscribe, /en/unsubscribe or /pl/unsubscribe)"
    })?;
    Ok(router_with_signer(
        pool,
        termination,
        oteryn_identity::navigation::game_closure_enabled(),
        oteryn_identity::navigation::closure_enabled(),
        signer,
    ))
}

#[cfg(test)]
pub(super) fn router(
    pool: PgPool,
    termination: termination::Terminations,
    game_enabled: bool,
    intake_qualified: bool,
) -> Router {
    router_with_signer(
        pool,
        termination,
        game_enabled,
        intake_qualified,
        oteryn_notify::Unsubscribe::configured().ok(),
    )
}

fn router_with_signer(
    pool: PgPool,
    termination: termination::Terminations,
    game_enabled: bool,
    intake_qualified: bool,
    signer: Option<oteryn_notify::Unsubscribe>,
) -> Router {
    let notifications = signer.map(|unsubscribe| {
        Arc::new(oteryn_notify::Notifications {
            pool: pool.clone(),
            accounts: Arc::new(AccountState(pool.clone())),
            unsubscribe,
        })
    });
    let mut sessions = SessionLayer::new(pool.clone());
    sessions.csrf.trusted_origins = oteryn_notify::smtp::configured_public_origin()
        .into_iter()
        .collect();
    let mut routes = Router::new()
        .route("/{lang}/account/notifications", get(preferences).post(save))
        .route("/{lang}/account/privacy/delete", get(deletion))
        .route(
            "/{lang}/account/privacy/delete/cancel",
            axum::routing::post(cancel),
        );
    let intake_enabled = termination.accepts_requests() && game_enabled && intake_qualified;
    if intake_enabled {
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
            axum::routing::post(one_click_unsubscribe).options(probe_unsubscribe),
        ));
    }
    let routes = routes
        .route("/{lang}/closure-receipt", get(closure_receipt))
        .with_state(Services {
            limiter: RateLimiter::new(pool.clone()),
            pool,
            notifications,
            termination,
            intake_enabled,
            closure_actions: ClosureActions::new(intake_enabled, game_enabled),
        })
        .layer(tower_http::limit::RequestBodyLimitLayer::new(16 * 1024));
    oteryn_web::ratelimit::finish_routes(routes)
        .layer(axum::middleware::from_fn(unsubscribe_referrer))
}

async fn lock_closure_sudo(
    tx: &mut Transaction<'_, Postgres>,
    account: Uuid,
    proof: &ActorProof,
) -> Result<oteryn_identity::mutation_actor::SessionDeadline, termination::Error> {
    let hash = Sha256::digest(proof.0.as_bytes());
    // Evaluate both deadlines once the session lock has been acquired.
    let deadline = oteryn_identity::mutation_actor::SessionDeadline::lock(tx, account, &hash)
        .await?
        .ok_or(termination::Error::Unauthorized)?;
    let sudo: bool = sqlx::query_scalar(
        "SELECT coalesce(sudo_until>clock_timestamp()
                    AND sudo_until<=clock_timestamp()+interval '15 minutes',false)
         FROM web_sessions WHERE id_hash=$1",
    )
    .bind(&hash[..])
    .fetch_one(&mut **tx)
    .await?;
    sudo.then_some(deadline)
        .ok_or(termination::Error::Unauthorized)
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
    preferences_baseline: String,
    preferences_conflict: bool,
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
        preferences_baseline: String::new(),
        preferences_conflict: false,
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
    preferences_response(&st, l, &s, false).await
}

async fn preferences_response(
    st: &Services,
    l: Language,
    s: &BrowserSession,
    conflict: bool,
) -> Result<Response, StatusCode> {
    let id = s.account_id().await.ok_or(StatusCode::FORBIDDEN)?;
    let mut p = page(l, s, "", false, false, String::new()).await?;
    let preferences = notification_preferences::current(&st.pool, id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::FORBIDDEN)?;
    p.preferences_baseline = preferences.baseline();
    p.preferences_conflict = conflict;
    p.mail_locale = preferences.language;
    p.choices = preferences.choices;
    let mut response = render(p);
    if conflict {
        *response.status_mut() = StatusCode::CONFLICT;
    }
    Ok(response)
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PreferenceInput {
    _csrf: String,
    baseline: Option<String>,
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
    keys.token = token.map(|t| hex::encode(Sha256::digest(t.as_bytes())));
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
    match notification_preferences::save_at_baseline(
        &st.pool,
        &actor,
        input.mail_locale,
        choices,
        input.baseline.as_deref().unwrap_or_default(),
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    {
        notification_preferences::SaveOutcome::Refused => return Err(StatusCode::FORBIDDEN),
        notification_preferences::SaveOutcome::Conflict => {
            return preferences_response(&st, l, &s, true).await;
        }
        notification_preferences::SaveOutcome::Saved => {}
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

// Verify the same token as the public handlers without creating a browser
// session, consuming browser rate-limit quota, or changing consent.
async fn probe_unsubscribe(
    State(st): State<Services>,
    Path(lang): Path<String>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, StatusCode> {
    if !matches!(lang.as_str(), "pl" | "en") {
        return Err(StatusCode::NOT_FOUND);
    }
    let token = headers
        .get(oteryn_notify::UNSUBSCRIBE_PROBE_TOKEN)
        .and_then(|value| value.to_str().ok())
        .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    unsubscribe_target(&st, token)?;
    Ok((
        StatusCode::NO_CONTENT,
        [
            (header::CACHE_CONTROL.as_str(), "no-store"),
            (oteryn_notify::UNSUBSCRIBE_PROBE_READY, "1"),
        ],
    ))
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
pub fn deletion_link(termination: termination::Terminations, game_enabled: bool) -> OwnerLink {
    OwnerLink {
        route: "account/privacy/delete",
        allows: Arc::new(move |account, _| {
            let termination = termination.clone();
            Box::pin(async move {
                deletion_page(&termination, account, game_enabled)
                    .await
                    .is_ok()
            })
        }),
    }
}

async fn deletion_page(
    termination: &termination::Terminations,
    account: Uuid,
    game_enabled: bool,
) -> Result<(Option<ClosureStatus>, bool), StatusCode> {
    let closure = termination.latest_status(account).await.map_err(failure)?;
    let intake_enabled = termination.accepts_requests() && game_enabled;
    if closure.is_none() && !intake_enabled {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok((closure, intake_enabled))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiptLookup {
    code: String,
}

#[derive(Template)]
#[template(
    path = "account/lifecycle/receipt.html",
    config = "../../templates/account/lifecycle/askama.toml"
)]
struct ReceiptPage {
    lang: &'static str,
    title: String,
    message: String,
}

async fn closure_receipt(
    State(st): State<Services>,
    Extension(l): Extension<Language>,
    supplied: Option<Extension<RateLimiter>>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Query(query): Query<ReceiptLookup>,
) -> Result<Response, StatusCode> {
    let limiter = supplied.map(|v| v.0).unwrap_or_else(|| st.limiter.clone());
    if let Err(r) = rate(
        &limiter,
        &headers,
        peer,
        None,
        l,
        NamedPolicy::IdentityEmailToken,
        Some(&query.code),
    )
    .await
    {
        return Ok(*r);
    }
    let receipt = termination::receipts::read(&st.pool, &query.code)
        .await
        .map_err(failure)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let mut response = oteryn_web::render(&ReceiptPage {
        lang: l.code(),
        title: text(l, "receipt-title"),
        message: receipt.message(l.code()).map_err(failure)?,
    });
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        axum::http::HeaderValue::from_static("no-referrer"),
    );
    Ok(response)
}

async fn deletion(
    State(st): State<Services>,
    Extension(l): Extension<Language>,
    Extension(s): Extension<BrowserSession>,
) -> Result<Response, StatusCode> {
    let id = s.account_id().await.ok_or(StatusCode::FORBIDDEN)?;
    let (closure, _) = deletion_page(&st.termination, id, st.intake_enabled).await?;
    let pending = closure.as_ref().is_some_and(pending);
    let request_enabled = st.closure_actions.intake_available(closure.as_ref());
    let action = if st.closure_actions.cancellation_available(closure.as_ref()) {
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
    input: Result<Form<DeleteInput>, FormRejection>,
) -> Result<Response, StatusCode> {
    let limiter = supplied.map(|v| v.0).unwrap_or_else(|| st.limiter.clone());
    let id = s.account_id().await.ok_or(StatusCode::FORBIDDEN)?;
    let closure = st.termination.latest_status(id).await.map_err(failure)?;
    if !closure.as_ref().is_some_and(pending) {
        return Err(StatusCode::NOT_FOUND);
    }
    // An issued Game close cannot be withdrawn while the boundary is off;
    // refuse before the form or the shared quota is used.
    if !st.closure_actions.cancellation_available(closure.as_ref()) {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let Form(input) = match input {
        Ok(form) => form,
        Err(rejection) => return Ok(rejection.into_response()),
    };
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
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,sudo_until,authorization_generation)
                 SELECT $1,id,$3,'closure financial fixture',now()+interval '1 hour',now()+interval '1 day',now()+interval '5 minutes',native_security_generation FROM accounts WHERE id=$2")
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
        body::{Body, to_bytes},
        http::Request,
    };
    use std::time::Duration;
    use tower::ServiceExt;

    #[tokio::test]
    async fn r5_owner_retry_preserves_quarantined_cancellation()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard()
            .await?
            .ok_or("PostgreSQL required")?;
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let (pool, admin, schema) = crate::privacy_web::test_support::database(&url).await?;
        let result = owner_retry_after_quarantine(&pool).await;
        crate::privacy_web::test_support::close(pool, admin, schema).await?;
        result
    }

    async fn owner_retry_after_quarantine(pool: &PgPool) -> Result<(), Box<dyn std::error::Error>> {
        use ed25519_dalek::{Signer, SigningKey};
        use oteryn_identity::termination::game_closure::{
            Intent, Projection, Receipt, Watermark, runtime,
        };
        use serde_json::Value;

        let key = SigningKey::from_bytes(&[0x42; 32]);
        let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let hash = |bytes: &[u8]| Sha256::digest(bytes).to_vec();
        let game = runtime::Config::load(|key_name| match key_name {
            "PORTAL_ACCOUNT_CLOSURE_ENABLED" => Some("true".into()),
            "PORTAL_ACCOUNT_CLOSURE_RECOVERY_GENERATION" => Some("3".into()),
            "PORTAL_ACCOUNT_CLOSURE_PUBLIC_KEY_HEX" => Some(hex(key.verifying_key().as_bytes())),
            _ => None,
        })?
        .boundary(Arc::new(TerminationBoundary), true)?
        .ok_or("closure disabled")?;
        let service = termination::Terminations::new(
            pool.clone(),
            termination::Config {
                enabled: true,
                ..Default::default()
            },
            game.clone(),
        )?;
        let operator: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale)
             VALUES('closure-review@example.test','!fixture','active','en') RETURNING id",
        )
        .fetch_one(pool)
        .await?;
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
            .bind(operator).execute(pool).await?;

        let fixture: Value =
            serde_json::from_slice(include_bytes!("termination/fixtures/closure.json"))?;
        let vectors = fixture["vectors"]
            .as_array()
            .ok_or("missing fixture vectors")?;
        let wire = |name: &str| {
            vectors
                .iter()
                .find(|v| v["name"] == name)
                .and_then(|v| v["wire"].as_str())
                .map(str::as_bytes)
                .ok_or("missing fixture")
        };
        let password = "termination test password";
        for (index, lang, review_message) in [
            (
                0,
                Language::Pl,
                "Stan konta w grze wymaga sprawdzenia przez operatora.",
            ),
            (1, Language::En, "The Game status requires operator review."),
        ] {
            let account: Uuid = sqlx::query_scalar(
                "INSERT INTO accounts(email,password_hash,status,locale)
                 VALUES($1,'!fixture','active',$2) RETURNING id",
            )
            .bind(format!("closure-retry-{index}@example.test"))
            .bind(lang.code())
            .fetch_one(pool)
            .await?;
            let session = test_termination_actor(pool, account, password).await?;
            let previous = service
                .request(account, &session, password, "TERMINATE")
                .await?;
            sqlx::query("UPDATE account_terminations SET created_at=now()-interval '15 days',scheduled_for=now()-interval '1 day' WHERE id=$1")
                .bind(previous.id).execute(pool).await?;
            assert_eq!(service.run_worker(100).await?.blocked, 1);
            let session = test_termination_actor(pool, account, password).await?;
            service.cancel(account, &session, password).await?;
            let raw: Vec<u8> = sqlx::query_scalar(
                "SELECT intent FROM plat3_closure_commands
                WHERE termination_id=$1 AND command='ResolveAccountClosure'",
            )
            .bind(previous.id)
            .fetch_one(pool)
            .await?;
            let resolve = Intent::parse(&raw)?;
            let mut receipt = Receipt::parse(wire("closed_receipt")?)?;
            receipt.command.clone_from(&resolve.command);
            receipt.operation_id.clone_from(&resolve.operation_id);
            receipt.decided_at.clone_from(&resolve.issued_at_source);
            let result = receipt.result_data.as_mut().ok_or("missing result")?;
            result.account_id.clone_from(&resolve.account_id);
            result.termination_id.clone_from(&resolve.termination_id);
            result
                .lifecycle_generation
                .clone_from(&resolve.lifecycle_generation);
            result.closure_state = "CANCELLED".into();
            let encoded = serde_json::to_string(result)?;
            let (before_proof, _) = encoded
                .rsplit_once(",\"proof_sha256\":")
                .ok_or("missing proof")?;
            result.proof_sha256 = hex(&hash(format!("{before_proof}}}").as_bytes()));
            let mut projection = Projection::parse(wire("closure_projection")?)?;
            projection.account_id.clone_from(&resolve.account_id);
            projection
                .source_observed_at
                .clone_from(&receipt.decided_at);
            let record = projection.closures.first_mut().ok_or("missing record")?;
            record.termination_id.clone_from(&resolve.termination_id);
            record.operation_id.clone_from(&resolve.operation_id);
            record
                .lifecycle_generation
                .clone_from(&resolve.lifecycle_generation);
            record.closure_state.clone_from(&result.closure_state);
            record.proof_sha256.clone_from(&result.proof_sha256);
            let raw = serde_json::to_vec(&receipt)?;
            record.receipt_digest = hex(&hash(&raw));
            game.ingest_receipt(pool, &raw, &key.sign(&raw).to_bytes())
                .await?;
            let raw = serde_json::to_vec(&projection)?;
            game.ingest_projection(pool, &raw, &key.sign(&raw).to_bytes())
                .await?;
            if index == 0 {
                receipt.outcome = "REJECTED".into();
                receipt.result_code = "CHAR_CMD_ACCOUNT_CLOSE_RESOLUTION_CONFLICT".into();
                receipt.result_data = None;
                let raw = serde_json::to_vec(&receipt)?;
                assert!(matches!(
                    game.ingest_receipt(pool, &raw, &key.sign(&raw).to_bytes())
                        .await,
                    Err(termination::Error::Conflict)
                ));
            } else {
                let mut conflict = projection.clone();
                conflict.closures.clear();
                let raw = serde_json::to_vec(&conflict)?;
                assert!(matches!(
                    game.ingest_projection(pool, &raw, &key.sign(&raw).to_bytes())
                        .await,
                    Err(termination::Error::Conflict)
                ));
            }

            let session = test_termination_actor(pool, account, password).await?;
            let csrf: String =
                sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
                    .bind(hash(session.0.as_bytes()))
                    .fetch_one(pool)
                    .await?;
            let peer: SocketAddr = format!("127.0.0.{}:12345", index + 1).parse()?;
            let app = |enabled| {
                router(pool.clone(), service.clone(), true, enabled)
                    .layer(Extension(lang))
                    .layer(Extension(ConnectInfo(peer)))
            };
            let path = format!("/{}/account/privacy/delete", lang.code());
            let cookie = format!("{}={}", oteryn_web::session::COOKIE_NAME, session.0);
            let display = || {
                Request::get(&path)
                    .header("cookie", &cookie)
                    .body(Body::empty())
            };
            let submit = |token: &str| -> Result<_, Box<dyn std::error::Error>> {
                let form = serde_urlencoded::to_string([
                    ("_csrf", token),
                    ("current_password", password),
                    ("confirmation", "TERMINATE"),
                ])?;
                Ok(Request::post(&path)
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(form))?)
            };
            let form_action = format!("action=\"{path}\"");
            let read_form = async |enabled| {
                let view = app(enabled).oneshot(display()?).await?;
                assert_eq!(view.status(), StatusCode::OK);
                let html =
                    String::from_utf8(to_bytes(view.into_body(), 128 * 1024).await?.to_vec())?;
                assert!(html.contains(review_message));
                Ok::<_, Box<dyn std::error::Error>>(html.contains(&form_action))
            };
            assert!(!read_form(false).await?);
            let offered = read_form(true).await?;
            assert_eq!(
                app(false).oneshot(submit(&csrf)?).await?.status(),
                StatusCode::METHOD_NOT_ALLOWED
            );
            assert_eq!(
                app(true).oneshot(submit("invalid")?).await?.status(),
                StatusCode::FORBIDDEN
            );
            let submission = app(true).oneshot(submit(&csrf)?).await?.status();
            let retained = || {
                sqlx::query_as::<_, (i64, i64)>(
                "SELECT l.generation,(SELECT count(*) FROM account_terminations WHERE account_id=l.account_id)
                 FROM plat3_closure_lifecycle l WHERE l.account_id=$1",
            ).bind(account).fetch_one(pool)
            };
            assert_eq!(
                (submission, retained().await?, offered),
                (StatusCode::SERVICE_UNAVAILABLE, (2, 1), false)
            );
            projection.projection_revision = "2".into();
            let raw = serde_json::to_vec(&projection)?;
            let published = game
                .ingest_projection(pool, &raw, &key.sign(&raw).to_bytes())
                .await;
            assert!(matches!(
                published,
                Ok(()) | Err(termination::Error::UnknownState)
            ));
            let now: i64 =
                sqlx::query_scalar("SELECT extract(epoch FROM clock_timestamp())::bigint")
                    .fetch_one(pool)
                    .await?;
            let watermark = Watermark {
                contract_version: 2,
                operation: "PublishProjectionWatermarkV1".into(),
                source_authority: receipt.source_authority,
                family: "account_closure".into(),
                projection_epoch: projection.projection_epoch,
                complete_through: now.to_string(),
                observed_at: now.to_string(),
            };
            let wm = serde_json::to_vec(&watermark)?;
            game.ingest_watermark(pool, &wm, &key.sign(&wm).to_bytes())
                .await?;
            assert!(
                game.reconcile_quarantine(pool, operator, previous.id, &hash(&raw))
                    .await?
            );
            let view = app(true).oneshot(display()?).await?;
            let html = String::from_utf8(to_bytes(view.into_body(), 128 * 1024).await?.to_vec())?;
            assert!(html.contains(&form_action));
            assert_eq!(
                app(true).oneshot(submit(&csrf)?).await?.status(),
                StatusCode::SEE_OTHER
            );
            assert_eq!(retained().await?, (3, 2));
        }
        Ok(())
    }

    #[tokio::test]
    async fn postgres_player_closure_link_matches_destination()
    -> Result<(), Box<dyn std::error::Error>> {
        let Some(_guard) = oteryn_db::test_support::global_lock_guard().await? else {
            eprintln!("SKIPPED PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(());
        };
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let (pool, admin, schema) = crate::privacy_web::test_support::database(&url).await?;
        let result = check_closure_link(&pool).await;
        crate::privacy_web::test_support::close(pool, admin, schema).await?;
        result
    }

    async fn check_closure_link(pool: &PgPool) -> Result<(), Box<dyn std::error::Error>> {
        let owner: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale)
             VALUES('closure-history@example.test','!fixture','active','en') RETURNING id",
        )
        .fetch_one(pool)
        .await?;
        let other: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale)
             VALUES('closure-no-history@example.test','!fixture','active','en') RETURNING id",
        )
        .fetch_one(pool)
        .await?;
        sqlx::query(
            "INSERT INTO account_terminations(account_id,scheduled_for,cancelled_at)
             VALUES($1,now()+interval '14 days',now())",
        )
        .bind(owner)
        .execute(pool)
        .await?;
        let owner_actor = test_termination_actor(pool, owner, "closure fixture password").await?;
        let other_actor = test_termination_actor(pool, other, "closure fixture password").await?;
        let mut mismatches = Vec::new();
        for (has_history, intake_enabled, game_enabled, expected) in [
            (false, true, false, StatusCode::NOT_FOUND),
            (true, false, false, StatusCode::OK),
            (false, false, true, StatusCode::NOT_FOUND),
            (false, true, true, StatusCode::OK),
        ] {
            let (account, actor) = if has_history {
                (owner, &owner_actor)
            } else {
                (other, &other_actor)
            };
            let termination = termination::Terminations::new(
                pool.clone(),
                termination::Config {
                    enabled: intake_enabled,
                    ..Default::default()
                },
                Arc::new(TerminationBoundary),
            )?;
            let link = deletion_link(termination.clone(), game_enabled);
            let cookie = format!("{}={}", oteryn_web::session::COOKIE_NAME, actor.0);
            let request = Request::get(format!("/en/{}", link.route))
                .header("cookie", cookie)
                .body(Body::empty())?;
            let linked = (link.allows)(account, request.headers()).await;
            let response = router(pool.clone(), termination, game_enabled, true)
                .layer(Extension(Language::En))
                .oneshot(request)
                .await?;
            if (linked, response.status()) != (expected == StatusCode::OK, expected) {
                mismatches.push(format!(
                    "history={has_history}, intake={intake_enabled}, Game={game_enabled}: \
                     linked={linked}, GET={}, expected GET={expected} and link only for 200",
                    response.status()
                ));
            }
        }
        if mismatches.is_empty() {
            Ok(())
        } else {
            Err(mismatches.join("\n").into())
        }
    }

    #[tokio::test]
    async fn stale_notification_form_returns_current_preferences()
    -> Result<(), Box<dyn std::error::Error>> {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let (pool, admin, schema) = crate::privacy_web::test_support::database(&url).await?;
        let account: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES('notification-test@example.invalid','!fixture','active','en',now()) RETURNING id",
        ).fetch_one(&pool).await?;
        let actor = test_termination_actor(&pool, account, "test password").await?;
        let cookie = format!("{}={}", oteryn_web::session::COOKIE_NAME, actor.0);
        let csrf: String =
            sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE account_id=$1")
                .bind(account)
                .fetch_one(&pool)
                .await?;
        let app = router(pool.clone(), test_game_terminations(&pool)?, false, false)
            .layer(Extension(Language::En))
            .layer(Extension(ConnectInfo(
                "127.0.0.1:12345".parse::<SocketAddr>()?,
            )));
        let path = "/en/account/notifications";
        let response = app
            .clone()
            .oneshot(
                Request::get(path)
                    .header("cookie", &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 65_536).await?;
        let (_, baseline) = std::str::from_utf8(&body)?
            .split_once("name=\"baseline\" value=\"")
            .ok_or("missing baseline")?;
        let (baseline, _) = baseline.split_once('"').ok_or("invalid baseline")?;
        for (fields, status) in [
            ("mail_locale=pl&news_email=true", StatusCode::SEE_OTHER),
            ("mail_locale=de", StatusCode::UNPROCESSABLE_ENTITY),
            ("mail_locale=en&support_email=true", StatusCode::CONFLICT),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::post(path)
                        .header("cookie", &cookie)
                        .header("content-type", "application/x-www-form-urlencoded")
                        .body(Body::from(format!(
                            "_csrf={csrf}&baseline={baseline}&{fields}"
                        )))?,
                )
                .await?;
            assert_eq!(response.status(), status);
            if status == StatusCode::CONFLICT {
                let body = axum::body::to_bytes(response.into_body(), 65_536).await?;
                assert!(std::str::from_utf8(&body)?.contains("value=\"pl\" lang=\"pl\" selected"));
            }
        }
        let prefs = notification_preferences::current(&pool, account)
            .await?
            .ok_or("missing preferences")?;
        assert_eq!(prefs.language, "pl");
        assert!(prefs.choices.news.0);
        assert!(!prefs.choices.support.0);
        crate::privacy_web::test_support::close(pool, admin, schema).await?;
        Ok(())
    }

    #[tokio::test]
    async fn closure_sudo_works_without_credentials_for_intake_and_pending_cancellation()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard()
            .await?
            .ok_or("PostgreSQL required")?;
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let (pool, admin, schema) = crate::privacy_web::test_support::database(&url).await?;
        let result = check_closure_sudo_without_credentials(&pool).await;
        crate::privacy_web::test_support::close(pool, admin, schema).await?;
        result
    }

    async fn check_closure_sudo_without_credentials(
        pool: &PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use oteryn_identity::credentials::{Credentials, TransactionalRevoker};

        let service = Credentials {
            pool: pool.clone(),
            enabled: false,
            revoker: Arc::new(TransactionalRevoker),
            notifications: Arc::new(
                oteryn_identity::sessions::security_notifications(pool.clone())
                    .map_err(|error| error.to_string())?,
            ),
        };
        let closure = "/en/account/privacy/delete";
        let sudo = "/en/account/sudo?return_to=closure";
        let password = "closure+fixture+password";
        let csrf = "b".repeat(64);
        for intake in [true, false] {
            let account: Uuid = sqlx::query_scalar(
                "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
                 VALUES($1,$2,'active','en',now()) RETURNING id",
            )
            .bind(format!("closure-sudo-{intake}@example.test"))
            .bind(oteryn_identity::password::hash("closure fixture password")?)
            .fetch_one(pool)
            .await?;
            let token = oteryn_identity::mfa::random_token()?;
            let hash = Sha256::digest(token.as_bytes()).to_vec();
            sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) VALUES($1,$2,$3,'closure sudo',now()+interval '1 hour',now()+interval '1 day',(SELECT native_security_generation FROM accounts WHERE id=$2))")
                .bind(&hash).bind(account).bind(&csrf).execute(pool).await?;
            let termination = if intake {
                test_game_terminations(pool)?
            } else {
                termination::Terminations::new(
                    pool.clone(),
                    termination::Config::default(),
                    Arc::new(TerminationBoundary),
                )?
            };
            let app = router(pool.clone(), termination, intake, intake)
                .merge(crate::credentials_http::router(
                    service.clone(),
                    intake,
                    true,
                    intake,
                ))
                .layer(Extension(Language::En));
            let cookie = format!("{}={token}", oteryn_web::session::COOKIE_NAME);
            let peer: SocketAddr = "192.0.2.7:12345".parse()?;
            let send = |method: &'static str, path: &'static str, cookie: String, form: String| {
                let app = app.clone();
                async move {
                    let mut request = Request::builder()
                        .method(method)
                        .uri(path)
                        .header(header::COOKIE, cookie)
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(Body::from(form))?;
                    request.extensions_mut().insert(ConnectInfo(peer));
                    Ok::<_, Box<dyn std::error::Error>>(app.oneshot(request).await?)
                }
            };
            let form = format!("_csrf={csrf}&current_password={password}");
            if !intake {
                for (method, body) in [("GET", String::new()), ("POST", form.clone())] {
                    assert_eq!(
                        send(method, sudo, cookie.clone(), body).await?.status(),
                        StatusCode::NOT_FOUND
                    );
                }
                sqlx::query("INSERT INTO account_terminations(account_id,scheduled_for) VALUES($1,now()+interval '7 days')")
                    .bind(account).execute(pool).await?;
            }
            let response = send("GET", sudo, cookie.clone(), String::new()).await?;
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "closure sudo with intake={intake}"
            );
            let page = send("GET", closure, cookie.clone(), String::new()).await?;
            assert_eq!(page.status(), StatusCode::OK);
            assert!(
                std::str::from_utf8(&to_bytes(page.into_body(), 16_384).await?)?
                    .contains(&format!("href=\"{sudo}\""))
            );

            for (path, body, status) in [
                (
                    "/en/account/sudo?return_to=export",
                    form.clone(),
                    StatusCode::NOT_FOUND,
                ),
                (
                    "/en/account/sudo?return_to=invalid",
                    form.clone(),
                    StatusCode::BAD_REQUEST,
                ),
                (
                    sudo,
                    format!("current_password={password}"),
                    StatusCode::FORBIDDEN,
                ),
                (
                    sudo,
                    format!("_csrf={csrf}&current_password=wrong"),
                    StatusCode::FOUND,
                ),
            ] {
                let response = send("POST", path, cookie.clone(), body).await?;
                assert_eq!(response.status(), status, "POST {path}");
                if status == StatusCode::FOUND {
                    assert_eq!(response.headers()[header::LOCATION], sudo);
                }
            }
            assert_eq!(
                send("GET", "/en/password/change", cookie.clone(), String::new())
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );
            assert!(
                oteryn_identity::credentials::sudo_account(pool, &hash)
                    .await?
                    .is_none()
            );

            let response = send("POST", sudo, cookie, form).await?;
            assert_eq!(response.status(), StatusCode::FOUND);
            assert_eq!(response.headers()[header::LOCATION], closure);
            let rotated = response.headers()[header::SET_COOKIE]
                .to_str()?
                .split(';')
                .next()
                .ok_or("session cookie")?;
            let (_, value) = rotated.split_once('=').ok_or("rotated session")?;
            let rotated_hash = Sha256::digest(value.as_bytes()).to_vec();
            assert_ne!(rotated_hash, hash);
            assert_eq!(
                oteryn_identity::credentials::sudo_account(pool, &rotated_hash).await?,
                Some(account)
            );
            let rotated_csrf: String =
                sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
                    .bind(rotated_hash)
                    .fetch_one(pool)
                    .await?;
            let (action, confirmation) = if intake {
                (closure, "&confirmation=TERMINATE")
            } else {
                ("/en/account/privacy/delete/cancel", "")
            };
            let response = send(
                "POST",
                action,
                rotated.into(),
                format!("_csrf={rotated_csrf}&current_password={password}{confirmation}"),
            )
            .await?;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            assert_eq!(termination::pending_closure(pool, account).await?, intake);
        }
        Ok(())
    }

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

    async fn post_during_restore(
        pool: &PgPool,
        account: Uuid,
        call: impl std::future::Future<Output = Result<Response, std::convert::Infallible>>,
    ) -> Result<Response, Box<dyn std::error::Error>> {
        let mut restore = pool.begin().await?;
        sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE")
            .execute(&mut *restore)
            .await?;
        let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *restore)
            .await?;
        tokio::pin!(call);
        tokio::select! {
            _ = &mut call => return Err("closure did not wait for restore".into()),
            waiting = tokio::time::timeout(Duration::from_secs(2), wait_for_session_lock(pool, holder)) => waiting??,
        }
        sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE NOWAIT")
            .bind(account)
            .fetch_one(&mut *restore)
            .await?;
        restore.commit().await?;
        Ok(call.await?)
    }

    #[tokio::test]
    async fn postgres_cancel_with_issued_work_orders_restore_before_account_pl()
    -> Result<(), Box<dyn std::error::Error>> {
        let Some(_guard) = oteryn_db::test_support::global_lock_guard().await? else {
            eprintln!("SKIPPED PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(());
        };
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let (pool, admin, schema) = crate::privacy_web::test_support::database(&url).await?;
        let result = cancel_issued_work(&pool).await;
        crate::privacy_web::test_support::close(pool, admin, schema).await?;
        result
    }

    async fn cancel_issued_work(pool: &PgPool) -> Result<(), Box<dyn std::error::Error>> {
        let account: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES('cancel-closure@example.test','!fixture','active','pl',now()) RETURNING id",
        )
        .fetch_one(pool)
        .await?;
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_master_senior'")
            .bind(account).execute(pool).await?;
        let password = "closure fixture password";
        let service = test_game_terminations(pool)?;
        let actor = test_termination_actor(pool, account, password).await?;
        let t = service
            .request(account, &actor, password, "TERMINATE")
            .await?;
        sqlx::query("UPDATE account_terminations SET created_at=now()-interval '15 days',scheduled_for=now()-interval '1 day' WHERE id=$1")
            .bind(t.id).execute(pool).await?;
        assert_eq!(service.run_worker(100).await?.blocked, 1);
        let actor = test_termination_actor(pool, account, password).await?;
        let cookie = format!("{}={}", oteryn_web::session::COOKIE_NAME, actor.0);
        let csrf: String =
            sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
                .bind(Sha256::digest(actor.0.as_bytes()).to_vec())
                .fetch_one(pool)
                .await?;
        let peer: SocketAddr = "127.0.0.1:12345".parse()?;
        let path = "/pl/account/privacy/delete";
        let cancel = |token: &str| -> Result<Request<Body>, Box<dyn std::error::Error>> {
            Ok(Request::post(format!("{path}/cancel"))
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(serde_urlencoded::to_string([
                    ("_csrf", token),
                    ("current_password", password),
                    ("confirmation", "TERMINATE"),
                ])?))?)
        };
        let get = || {
            Request::get(path)
                .header("cookie", &cookie)
                .body(Body::empty())
        };
        let off = router(
            pool.clone(),
            termination::Terminations::new(
                pool.clone(),
                Default::default(),
                Arc::new(TerminationBoundary),
            )?,
            false,
            true,
        )
        .layer(Extension(Language::Pl))
        .layer(Extension(ConnectInfo(peer)));
        let page = off.clone().oneshot(get()?).await?;
        assert_eq!(page.status(), StatusCode::OK);
        let body = axum::body::to_bytes(page.into_body(), 64 * 1024).await?;
        assert!(!String::from_utf8_lossy(&body).contains("/pl/account/privacy/delete/cancel"));
        assert_eq!(
            off.oneshot(cancel(&csrf)?).await?.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );

        let app = router(pool.clone(), service.clone(), true, true)
            .layer(Extension(Language::Pl))
            .layer(Extension(ConnectInfo(peer)));
        let page = app.clone().oneshot(get()?).await?;
        let body = axum::body::to_bytes(page.into_body(), 64 * 1024).await?;
        assert!(String::from_utf8_lossy(&body).contains("/pl/account/privacy/delete/cancel"));
        assert_eq!(
            app.clone().oneshot(cancel("wrong-csrf")?).await?.status(),
            StatusCode::FORBIDDEN
        );
        assert!(service.has_pending(account).await?);
        let response =
            post_during_restore(pool, account, app.clone().oneshot(cancel(&csrf)?)).await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()["location"], path);
        assert_eq!(
            app.clone().oneshot(cancel(&csrf)?).await?.status(),
            StatusCode::NOT_FOUND
        );
        let persisted: (bool, String, i64) = sqlx::query_as(
            "SELECT t.cancelled_at IS NOT NULL,w.resolution,
                    (SELECT count(*) FROM plat3_closure_commands c
                     WHERE c.termination_id=t.id AND c.command='ResolveAccountClosure')
             FROM account_terminations t JOIN plat3_closure_work w ON w.termination_id=t.id
             WHERE t.id=$1",
        )
        .bind(t.id)
        .fetch_one(pool)
        .await?;
        assert_eq!(persisted, (true, "CANCEL".into(), 1));

        let page = app.oneshot(get()?).await?;
        let html = axum::body::to_bytes(page.into_body(), 64 * 1024).await?;
        assert!(!String::from_utf8_lossy(&html).contains("/pl/account/privacy/delete/cancel"));
        let status = termination::status::operator_status(pool, &t.id.to_string())
            .await?
            .ok_or("closure details")?;
        assert_eq!(status.platform, PlatformState::Cancelled);

        let export = oteryn_identity::export::stream_download(
            pool,
            &oteryn_identity::export::ExportConfig { enabled: true },
            &actor.0,
        )
        .await
        .map_err(|status| status.to_string())?;
        let export: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(export, 1024 * 1024).await?)?;
        assert_eq!(export["account_terminations"][0]["id"], t.id.to_string());
        assert!(export["account_terminations"][0]["cancelled_at"].is_string());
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

    #[tokio::test]
    async fn closure_intake_requires_login_and_lcfa_in_browser_router()
    -> Result<(), Box<dyn std::error::Error>> {
        const PROFILE: &str = "PORTAL_TEST_CLOSURE_INTAKE";
        let Ok(profile) = std::env::var(PROFILE) else {
            for profile in ["enabled", "login-disabled", "lcfa-disabled"] {
                let status = std::process::Command::new(std::env::current_exe()?)
                    .args(["--exact", "account_lifecycle_http::deletion_tests::closure_intake_requires_login_and_lcfa_in_browser_router"])
                    .env(PROFILE, profile)
                    .env("PORTAL_ACCOUNT_TERMINATION_ENABLED", "true")
                    .env("PORTAL_ACCOUNT_CLOSURE_ENABLED", "true")
                    .env("PORTAL_ACCOUNT_CLOSURE_RECOVERY_GENERATION", "3")
                    .env("OTERYN_ACCOUNT_LOGIN", (profile != "login-disabled").to_string())
                    .env("OTERYN_LCFA_ENABLED", (profile != "lcfa-disabled").to_string())
                    .env("OTERYN_LCFA_SOURCE_AUTHORITY", "oteryn:portfolio")
                    .env("PORTAL_ACCOUNT_CLOSURE_SOURCE_AUTHORITY", "oteryn:portfolio")
                    .env("OTERYN_ENV", "testing")
                    .status()?;
                assert!(status.success(), "{profile}");
            }
            return Ok(());
        };
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let (pool, admin, schema) = crate::privacy_web::test_support::database(&url).await?;
        let account = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES('closure-gate@example.test','!fixture','active','en',now()) RETURNING id",
        )
        .fetch_one(&pool)
        .await?;
        let password = "closure gate fixture password";
        let actor = test_termination_actor(&pool, account, password).await?;
        let session = Sha256::digest(actor.0.as_bytes()).to_vec();
        let csrf: String =
            sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
                .bind(&session)
                .fetch_one(&pool)
                .await?;
        let runtime = crate::account_closure::configured(pool.clone())?;
        let app = configured_router(pool.clone(), runtime.terminations)
            .map_err(|error| error.to_string())?
            .layer(Extension(Language::En))
            .layer(Extension(ConnectInfo(
                "127.0.0.1:12345".parse::<SocketAddr>()?,
            )));
        let request = |method, csrf| {
            let form = serde_urlencoded::to_string([
                ("_csrf", csrf),
                ("current_password", password),
                ("confirmation", "TERMINATE"),
            ])?;
            Ok::<_, Box<dyn std::error::Error>>(
                Request::builder()
                    .method(method)
                    .uri("/en/account/privacy/delete")
                    .header(
                        "cookie",
                        format!("{}={}", oteryn_web::session::COOKIE_NAME, actor.0),
                    )
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(form))?,
            )
        };
        let enabled = profile == "enabled";
        let page = app.clone().oneshot(request("GET", "")?).await?;
        assert_eq!(
            page.status(),
            if enabled {
                StatusCode::OK
            } else {
                StatusCode::NOT_FOUND
            }
        );
        if enabled {
            let refusal = app.clone().oneshot(request("POST", "bad")?).await?;
            assert_eq!(refusal.status(), StatusCode::FORBIDDEN);
        }
        let submit = app.oneshot(request("POST", csrf.as_str())?).await?;
        assert_eq!(
            submit.status(),
            if enabled {
                StatusCode::SEE_OTHER
            } else {
                StatusCode::METHOD_NOT_ALLOWED
            }
        );
        let live: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT FROM web_sessions WHERE id_hash=$1)")
                .bind(session)
                .fetch_one(&pool)
                .await?;
        assert_eq!(live, !enabled);
        crate::privacy_web::test_support::close(pool, admin, schema).await?;
        Ok(())
    }

    async fn post_delete_with_character(pool: &PgPool) -> Result<(), Box<dyn std::error::Error>> {
        let account: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale)
             VALUES('closure@example.test','!fixture','active','en') RETURNING id",
        )
        .fetch_one(pool)
        .await?;
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_master_senior'")
            .bind(account).execute(pool).await?;
        sqlx::query(
            "INSERT INTO account_email_changes
                (account_id,kind,old_email,new_email,confirmation_hash,revert_hash,
                 immediate,apply_after,expires_at,revert_until,initiated_by_staff)
             VALUES ($1,'primary','closure@example.test','proposed@example.test',
                     sha256('confirm'::bytea),sha256('revert'::bytea),false,
                     now()+interval '7 days',now()+interval '8 days',now()+interval '30 days',true)",
        )
        .bind(account)
        .execute(pool)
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
        let app = router(pool.clone(), test_game_terminations(pool)?, true, true)
            .layer(Extension(Language::En))
            .layer(Extension(ConnectInfo(peer)));
        let response = post_during_restore(
            pool,
            account,
            app.oneshot(
                Request::post("/en/account/privacy/delete")
                    .header(
                        "cookie",
                        format!("{}={}", oteryn_web::session::COOKIE_NAME, actor.0),
                    )
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(form))?,
            ),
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
        let code = "a".repeat(64);
        sqlx::query(
            "UPDATE email_outbox m SET delivered_at=now(),closure_receipt_hashes=ARRAY[$2::bytea]
                     FROM account_termination_events e WHERE m.id=e.id AND m.account_id=$1",
        )
        .bind(account)
        .bind(Sha256::digest(code.as_bytes()).to_vec())
        .execute(pool)
        .await?;
        let receipt_app = router(pool.clone(), test_game_terminations(pool)?, false, false)
            .layer(Extension(Language::En))
            .layer(Extension(ConnectInfo(peer)));
        for (lookup, expected) in [
            ("bad".to_owned(), StatusCode::UNPROCESSABLE_ENTITY),
            ("b".repeat(64), StatusCode::NOT_FOUND),
            (code.clone(), StatusCode::OK),
            (code, StatusCode::OK),
        ] {
            let response = receipt_app
                .clone()
                .oneshot(
                    Request::get(format!("/en/closure-receipt?code={lookup}"))
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), expected);
            if expected.is_success() {
                assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
                assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
                let body =
                    String::from_utf8(to_bytes(response.into_body(), 16384).await?.to_vec())?;
                assert!(body.contains("We scheduled your account for closure."));
                assert!(!body.contains("closure@example.test"));
            }
        }
        assert!(
            sqlx::query_scalar::<_, bool>(
                "SELECT cancelled_at IS NOT NULL FROM account_email_changes WHERE account_id=$1",
            )
            .bind(account)
            .fetch_one(pool)
            .await?
        );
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

#[cfg(test)]
#[path = "account_lifecycle_unsubscribe_tests.rs"]
mod unsubscribe_tests;
