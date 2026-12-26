//! Binary composition adapter for session pages and successful login observation.
use askama::Template;
use axum::{
    Extension, Router,
    extract::{ConnectInfo, Path, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
    routing::post,
};
use fluent_bundle::{FluentBundle, FluentResource};
use oteryn_identity::{
    security_revocations::RecentRevocation,
    sessions::{Actor, Outcome, Revocation, Sessions},
};
use oteryn_web::{
    Language,
    ratelimit::{Denial, Keys, NamedPolicy, RateLimiter},
    session::{self, BrowserSession, SessionKey, SessionLayer},
};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::net::SocketAddr;

const FLASH_KEY: &str = "sessions_inactive";
const FLASH: SessionKey<bool> = SessionKey::new(FLASH_KEY);
pub fn configured(app: Router, pool: PgPool) -> Router {
    let sections = oteryn_identity::navigation::device_sections();
    let mut layer = SessionLayer::new(pool.clone());
    layer.csrf.trusted_origins = oteryn_notify::smtp::configured_public_origin()
        .into_iter()
        .collect();
    let app = if sections != (false, false, false) {
        app.merge(devices_router(pool.clone(), layer.clone(), sections))
    } else {
        app
    };
    if !sections.0 {
        return app;
    }
    app.merge(router_with_login(
        pool.clone(),
        layer,
        oteryn_identity::login::enabled(),
    ))
    .layer(axum::middleware::from_fn_with_state(pool, observe_login))
}
type DeviceSections = (bool, bool, bool);

fn devices_router(pool: PgPool, layer: SessionLayer, sections: DeviceSections) -> Router {
    let mut routes = Router::new();
    for prefix in ["", "/pl", "/en"] {
        routes = routes.route(
            &format!("{prefix}/account/devices"),
            oteryn_web::html::get(devices),
        );
    }
    let routes = routes
        .route_layer(axum::middleware::from_fn_with_state(
            layer,
            session::middleware,
        ))
        .layer(Extension(sections))
        .with_state(pool);
    oteryn_web::ratelimit::finish_routes(routes)
}

#[derive(Template)]
#[template(
    path = "account/devices.html",
    config = "../../templates/account/mfa/askama.toml"
)]
struct Devices {
    pl: bool,
    lang: &'static str,
    sessions: Option<Vec<oteryn_identity::sessions::ActiveSession>>,
    browsers: Option<Vec<oteryn_identity::mfa::RememberedBrowser>>,
    game: Option<Vec<oteryn_identity::native_devices::Device>>,
}

async fn devices(
    State(pool): State<PgPool>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    Extension(sections): Extension<DeviceSections>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    if session.account_id().await.is_none() {
        return Ok(
            LoginAvailable(oteryn_identity::login::enabled()).signed_out(language, Method::GET)
        );
    }
    let owner = actor(&session, &headers).await?;
    let sessions = if sections.0 {
        Some(
            Sessions { pool: pool.clone() }
                .list(&owner)
                .await
                .map_err(|_| StatusCode::FORBIDDEN)?
                .0,
        )
    } else {
        None
    };
    let browsers = if sections.1 {
        match session
            .get(crate::mfa_http::GRANT)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        {
            Some(grant) => oteryn_identity::mfa::Mfa::remembered_browsers(
                &pool,
                owner.account,
                &grant,
                crate::mfa_http::device_cookie(&headers).as_deref(),
            )
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
            None => None,
        }
    } else {
        None
    };
    let game = if sections.2 {
        Some(
            oteryn_identity::native_devices::list(&pool, owner.account, None)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
                .0,
        )
    } else {
        None
    };
    let mut response = oteryn_web::render(&Devices {
        pl: language == Language::Pl,
        lang: language.code(),
        sessions,
        browsers,
        game,
    });
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}

#[cfg(test)]
fn router(pool: PgPool, layer: SessionLayer) -> Router {
    router_with_login(pool, layer, true)
}

#[derive(Clone, Copy)]
struct LoginAvailable(bool);

impl LoginAvailable {
    fn signed_out(self, language: Language, method: Method) -> Response {
        let suffix = if self.0 { "login" } else { "" };
        let target = format!("/{}/{suffix}", language.code());
        if method == Method::DELETE {
            Redirect::to(&target).into_response()
        } else {
            redirect(&target)
        }
    }
}

fn router_with_login(pool: PgPool, layer: SessionLayer, login: bool) -> Router {
    let mut routes = Router::new();
    for prefix in ["", "/pl", "/en"] {
        routes = routes
            .route(
                &format!("{prefix}/account/sessions"),
                oteryn_web::html::get(show).delete(revoke_others),
            )
            .route(
                &format!("{prefix}/account/sessions/others"),
                post(revoke_others),
            )
            .route(&format!("{prefix}/account/sessions/all"), post(revoke_all))
            .route(
                &format!("{prefix}/account/sessions/{{id}}"),
                post(revoke_one).delete(revoke_one),
            );
    }
    let routes = routes
        .route_layer(axum::middleware::from_fn_with_state(
            layer,
            session::middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            RateLimiter::new(pool.clone()),
            oteryn_web::ratelimit::supply,
        ))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(16 * 1024))
        .layer(Extension(LoginAvailable(login)))
        .with_state(pool);
    oteryn_web::ratelimit::finish_routes(routes)
}
fn redirect(path: &str) -> Response {
    let mut response = Redirect::to(path).into_response();
    *response.status_mut() = StatusCode::FOUND;
    response
}
fn cookie_hash(headers: &HeaderMap) -> Option<Vec<u8>> {
    let mut values = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|v| v.trim().split_once('='))
        .filter(|(name, _)| *name == session::COOKIE_NAME)
        .map(|(_, value)| value);
    let value = values.next()?;
    if values.next().is_some() || !valid_cookie(value) {
        return None;
    }
    Some(Sha256::digest(value.as_bytes()).to_vec())
}
fn valid_cookie(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
async fn actor(session: &BrowserSession, headers: &HeaderMap) -> Result<Actor, StatusCode> {
    Ok(Actor {
        account: session.account_id().await.ok_or(StatusCode::FORBIDDEN)?,
        hash: cookie_hash(headers).ok_or(StatusCode::FORBIDDEN)?,
    })
}
#[derive(Template)]
#[template(
    source = r##"<!doctype html><html lang="{{ lang }}"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>{{ self.text("sessions-title") }} · Oteryn</title><link rel="stylesheet" href="/static/css/tokens.css"><link rel="stylesheet" href="/static/css/components.css"></head><body class="op-theme"><a class="op-skip" href="#main">{{ self.text("skip") }}</a><header class="op-card"><a href="/{{ lang }}/">Oteryn</a></header><main class="op-card op-stack" id="main" tabindex="-1"><h1>{{ self.text("sessions-title") }}</h1><p>{{ self.text("sessions-note") }}</p>{% if let Some(message) = message %}<p role="status">{{ self.text(message) }}</p>{% endif %}
<ul class="op-stack">{% for entry in entries %}<li class="op-card op-stack"><h2>{{ entry.device }}</h2>{% if entry.current %}<p>{{ self.text("sessions-current") }}</p>{% endif %}<dl><dt>{{ self.text("sessions-ip") }}</dt><dd>{{ entry.ip }}</dd><dt>{{ self.text("sessions-seen") }}</dt><dd>{{ entry.time }}</dd></dl><form method="post" action="/{{ lang }}/account/sessions/{{ entry.id }}"><input type="hidden" name="_csrf" value="{{ csrf }}"><button class="op-button" type="submit">{{ self.text("sessions-revoke") }}</button></form></li>{% else %}<li>{{ self.text("sessions-empty") }}</li>{% endfor %}</ul>
<form method="post" action="/{{ lang }}/account/sessions/others"><input type="hidden" name="_csrf" value="{{ csrf }}"><button class="op-button" type="submit">{{ self.text("sessions-others") }}</button></form><form method="post" action="/{{ lang }}/account/sessions/all"><input type="hidden" name="_csrf" value="{{ csrf }}"><button class="op-button" type="submit">{{ self.text("sessions-all") }}</button></form>
<h2>{{ self.text("sessions-history") }}</h2><ul class="op-stack">{% for event in history %}<li class="op-card"><h3>{{ self.text(event.kind) }}</h3><p>{{ event.device }}</p><dl><dt>{{ self.text("sessions-ip") }}</dt><dd>{{ event.ip }}</dd><dt>{{ self.text("sessions-seen") }}</dt><dd>{{ event.time }}</dd></dl></li>{% else %}<li>{{ self.text("sessions-empty") }}</li>{% endfor %}</ul>
<section id="game-revocations" class="op-stack" aria-labelledby="game-revocations-title">
<h2 id="game-revocations-title">{{ self.text("revocation-title") }}</h2>
<h3>{{ self.text("revocation-game-status") }}</h3><p>{{ self.text("revocation-unavailable") }}</p>
<h3>{{ self.text("revocation-history") }}</h3>
{% if let Some(records) = game_revocations %}
<ul class="op-stack">{% for record in records %}<li>{{ self.text(record.cause_label()) }} · {{ record.effective_at }} UTC</li>{% else %}<li>{{ self.text("revocation-empty") }}</li>{% endfor %}</ul>
{% else %}<p>{{ self.text("revocation-unavailable") }}</p>{% endif %}
</section>
{% if self.mfa_enabled() %}<p><a href="/{{ lang }}/mfa#remembered-devices">{{ self.text("shell-account-remembered-devices") }}</a></p>{% endif %}
{% if self.overview_enabled() %}<p><a href="/account">{{ self.text("shell-account-overview-back") }}</a></p>{% endif %}
</main></body></html>"##,
    ext = "html"
)]
struct Page {
    lang: &'static str,
    language: Language,
    csrf: String,
    message: Option<&'static str>,
    entries: Vec<Entry>,
    history: Vec<Event>,
    game_revocations: Option<Vec<RecentRevocation>>,
}
struct Entry {
    id: uuid::Uuid,
    device: String,
    ip: String,
    time: String,
    current: bool,
}
struct Event {
    kind: &'static str,
    device: String,
    ip: String,
    time: String,
}
impl Page {
    fn overview_enabled(&self) -> bool {
        oteryn_identity::navigation::overview_enabled()
    }

    fn mfa_enabled(&self) -> bool {
        oteryn_identity::navigation::mfa_enabled()
    }

    fn text(&self, key: &str) -> String {
        if !key.starts_with("sessions-") && !key.starts_with("revocation-") {
            return self.language.text(key);
        }
        let source = if self.language == Language::En {
            include_str!("sessions_en.ftl")
        } else {
            include_str!("sessions_pl.ftl")
        };
        let Ok(resource) = FluentResource::try_new(source.into()) else {
            return String::new();
        };
        let Ok(locale) = self.lang.parse::<unic_langid::LanguageIdentifier>() else {
            return String::new();
        };
        let mut bundle = FluentBundle::new(vec![locale]);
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
}
async fn show(
    State(pool): State<PgPool>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    headers: HeaderMap,
    Extension(login): Extension<LoginAvailable>,
) -> Result<Response, StatusCode> {
    if session.account_id().await.is_none() {
        return Ok(login.signed_out(language, Method::GET));
    }
    let actor = actor(&session, &headers).await?;
    let sessions = Sessions { pool };
    let (entries, history) = sessions
        .list(&actor)
        .await
        .map_err(|_| StatusCode::FORBIDDEN)?;
    let message = sqlx::query_scalar::<_, sqlx::types::Json<bool>>(
        "WITH notice AS (
            SELECT data->$3 AS value FROM web_sessions
            WHERE id_hash=$1 AND account_id=$2 AND jsonb_exists(data,$3)
              AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()
            FOR UPDATE
         )
         UPDATE web_sessions SET data=data-$3,updated_at=clock_timestamp()
         FROM notice WHERE id_hash=$1 RETURNING notice.value",
    )
    .bind(&actor.hash)
    .bind(actor.account)
    .bind(FLASH_KEY)
    .fetch_optional(&sessions.pool)
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    .map(|sqlx::types::Json(inactive)| inactive)
    .map(|inactive| {
        if inactive {
            "sessions-inactive"
        } else {
            "sessions-done"
        }
    });
    let mut page = Page {
        lang: language.code(),
        language,
        csrf: session
            .csrf_token()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
        message,
        entries: Vec::new(),
        history: Vec::new(),
        game_revocations: sessions.game_revocations(&actor).await.ok(),
    };
    let unknown = page.text("sessions-unknown");
    let device = |value: String| {
        if value.trim().is_empty() {
            unknown.clone()
        } else {
            value
        }
    };
    page.entries = entries
        .into_iter()
        .map(|e| Entry {
            id: e.session_id,
            device: device(e.user_agent_summary),
            ip: e.ip.unwrap_or_default(),
            time: e.last_seen_at.to_string(),
            current: e.current,
        })
        .collect();
    page.history = history
        .into_iter()
        .map(|e| Event {
            kind: match e.kind.as_str() {
                "login_succeeded" => "sessions-login",
                "session_revoked" => "sessions-one",
                "other_sessions_revoked" => "sessions-other-event",
                _ => "sessions-all-event",
            },
            device: device(e.device),
            ip: e.ip.unwrap_or_default(),
            time: e.created_at.to_string(),
        })
        .collect();
    Ok(oteryn_web::render(&page))
}
fn revocation_redirect(method: Method, mut response: Response) -> Response {
    // A browser must read the destination after DELETE, never repeat DELETE there.
    if method == Method::DELETE && response.status() == StatusCode::FOUND {
        *response.status_mut() = StatusCode::SEE_OTHER;
    }
    response
}
async fn mutate(
    pool: PgPool,
    language: Language,
    session: BrowserSession,
    limiter: RateLimiter,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    request: Request,
    selection: Revocation,
) -> Result<Response, StatusCode> {
    let (parts, _) = request.into_parts();
    let headers = parts.headers;
    let redirect = |path: &str| {
        if parts.method == Method::DELETE {
            Redirect::to(path).into_response()
        } else {
            redirect(path)
        }
    };
    let login = parts
        .extensions
        .get::<LoginAvailable>()
        .copied()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let actor = actor(&session, &headers).await?;
    let Some(Extension(ConnectInfo(peer))) = peer else {
        return Ok(Denial::Unavailable.response(language, false));
    };
    let source = match limiter.trusted_proxies.client_ip(peer, &headers) {
        Ok(ip) => ip,
        Err(e) => return Ok(e.response(language, false)),
    };
    let mut keys = Keys::source(source);
    keys.account = Some(actor.account.to_string());
    if let Err(e) = limiter
        .check(NamedPolicy::IdentitySessionRevoke, &[keys])
        .await
    {
        return Ok(e.response(language, false));
    }
    let outcome = Sessions { pool }
        .revoke(&actor, selection)
        .await
        .map_err(|_| StatusCode::FORBIDDEN)?;
    if outcome == Outcome::SignedOut {
        if !login.0 {
            session::rotate(&session, session::PrivilegeChange::LogoutUnlessRotated)
                .await
                .map_err(|error| match error {
                    sqlx::Error::RowNotFound => StatusCode::CONFLICT,
                    _ => StatusCode::SERVICE_UNAVAILABLE,
                })?;
        }
        return Ok(login.signed_out(language, parts.method));
    }
    session
        .set(FLASH, &(outcome == Outcome::Inactive))
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(redirect(&format!("/{}/account/sessions", language.code())))
}
macro_rules! bulk_handler {
    ($name:ident,$selection:expr) => {
        async fn $name(
            State(pool): State<PgPool>,
            Extension(language): Extension<Language>,
            Extension(session): Extension<BrowserSession>,
            Extension(limiter): Extension<RateLimiter>,
            peer: Option<Extension<ConnectInfo<SocketAddr>>>,
            request: Request,
        ) -> Result<Response, StatusCode> {
            mutate(pool, language, session, limiter, peer, request, $selection).await
        }
    };
}
bulk_handler!(revoke_others, Revocation::Others);
bulk_handler!(revoke_all, Revocation::All);
async fn revoke_one(
    State(pool): State<PgPool>,
    Extension(language): Extension<Language>,
    Extension(session): Extension<BrowserSession>,
    Extension(limiter): Extension<RateLimiter>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, StatusCode> {
    let id = uuid::Uuid::parse_str(&id).map_err(|_| StatusCode::BAD_REQUEST)?;
    let method = request.method().clone();
    let response = mutate(
        pool,
        language,
        session,
        limiter,
        peer,
        request,
        Revocation::One(id),
    )
    .await?;
    Ok(revocation_redirect(method, response))
}
#[derive(Clone, Copy)]
pub(crate) struct LoginRecorded;

/// T04 remains unchanged: this composition middleware observes only login redirects
/// carrying a newly rotated authenticated cookie. Refusals never create login events.
async fn observe_login(State(pool): State<PgPool>, request: Request, next: Next) -> Response {
    let login = request.method() == Method::POST
        && ["/login", "/pl/login", "/en/login"].contains(&request.uri().path());
    let response = next.run(request).await;
    if !login
        || response.status() != StatusCode::FOUND
        || response.extensions().get::<LoginRecorded>().is_some()
    {
        return response;
    }
    let hash = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|v| v.split(';').next())
        .filter_map(|v| v.split_once('='))
        .find(|(name, value)| *name == session::COOKIE_NAME && valid_cookie(value))
        .map(|(_, value)| Sha256::digest(value.as_bytes()).to_vec());
    let Some(hash) = hash else {
        return response;
    };
    let account = match signed_in_account(&pool, &hash).await {
        Err(error) => match oteryn_db::reconnected(&pool, &error).await {
            Some(mut connection) => signed_in_account(&mut *connection, &hash).await,
            None => Err(error),
        },
        account => account,
    };
    let result = match account {
        Ok(Some(account)) => {
            Sessions { pool: pool.clone() }
                .record_login(&Actor {
                    account,
                    hash: hash.clone(),
                })
                .await
        }
        Ok(None) => return response,
        Err(error) => Err(error.into()),
    };
    if result.is_err() {
        // Never release a successful cookie when its security record could not commit.
        let _ = async {
            let mut tx = pool.begin().await?;
            oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
            sqlx::query("DELETE FROM web_sessions WHERE id_hash=$1")
                .bind(hash)
                .execute(&mut *tx)
                .await?;
            tx.commit().await
        }
        .await;
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    response
}

async fn signed_in_account(
    pool: impl sqlx::PgExecutor<'_>,
    hash: &[u8],
) -> Result<Option<uuid::Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT account_id FROM web_sessions WHERE id_hash=$1 AND account_id IS NOT NULL",
    )
    .bind(hash)
    .fetch_optional(pool)
    .await
}

pub fn delivery(
    pool: PgPool,
) -> Result<Option<oteryn_notify::Delivery>, Box<dyn std::error::Error>> {
    // SMTP configures the shared consumer independently of producer flags.
    // Existing security producers still require configuration when enabled.
    if std::env::var_os("OTERYN_SMTP_HOST").is_none()
        && ![
            "OTERYN_ACCOUNT_SESSIONS",
            "OTERYN_ACCOUNT_LOGIN",
            "OTERYN_ACCOUNT_PASSKEYS",
            "OTERYN_ACCOUNT_CREDENTIALS",
        ]
        .iter()
        .any(|flag| std::env::var(flag).is_ok_and(|v| v == "true"))
    {
        return Ok(None);
    }
    let notifications = oteryn_identity::sessions::security_notifications(pool)
        .map_err(|_| "security notifications unavailable")?;
    let sender = oteryn_notify::SmtpSender::configured_with_portal_sender()
        .map_err(|_| "SMTP configuration invalid")?;
    Ok(Some(
        oteryn_notify::Delivery::new(
            notifications,
            std::sync::Arc::new(sender),
            std::env::var("OTERYN_NOTIFY_UNSUBSCRIBE_URL")
                .ok()
                .as_deref(),
        )
        .map_err(|_| "OTERYN_NOTIFY_UNSUBSCRIBE_URL is not a usable portal unsubscribe route")?,
    ))
}

#[cfg(test)]
#[path = "sessions_http_tests.rs"]
mod tests;
