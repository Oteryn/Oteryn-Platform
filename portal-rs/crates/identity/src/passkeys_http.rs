//! Browser composition adapter; identity does not depend on the web crate.
use crate::coin_purchases::CheckoutAvailability;
use axum::{
    Extension, Form, Json, Router,
    extract::{ConnectInfo, FromRequest, Path, Request, State},
    http::{HeaderMap, StatusCode, Uri, header, uri::Authority},
    response::{IntoResponse, Redirect, Response},
    routing::post,
};
use oteryn_identity::passkeys::{Completion, Error, Passkeys};
use oteryn_web::{
    Language,
    chrome::ReportReturn,
    ratelimit::{Denial, Keys, NamedPolicy, RateLimiter},
    session::{self, BrowserSession, SessionLayer},
};
use serde::Deserialize;
use sqlx::PgPool;
use std::net::SocketAddr;
use uuid::Uuid;

fn enabled() -> bool {
    std::env::var("OTERYN_ACCOUNT_PASSKEYS").as_deref() == Ok("true")
}

pub(crate) fn sign_in_available(uri: &Uri, headers: &HeaderMap) -> bool {
    if !enabled() {
        return false;
    }
    let Some(origin) = std::env::var("OTERYN_PUBLIC_ORIGIN")
        .ok()
        .and_then(|value| value.parse::<Uri>().ok())
    else {
        return false;
    };
    let mut hosts = headers.get_all(header::HOST).iter();
    let host = match (hosts.next(), hosts.next()) {
        (None, _) => uri.authority().cloned(),
        (Some(value), None) => value
            .to_str()
            .ok()
            .and_then(|value| value.parse::<Authority>().ok()),
        _ => None,
    };
    host.zip(origin.authority()).is_some_and(|(host, public)| {
        host.host().eq_ignore_ascii_case(public.host())
            && host.port_u16().unwrap_or(443) == public.port_u16().unwrap_or(443)
    })
}

pub fn configured_router(pool: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    if !enabled() {
        return Ok(Router::new());
    }
    let origin = std::env::var("OTERYN_PUBLIC_ORIGIN")?;
    let rp = std::env::var("OTERYN_WEBAUTHN_RP_ID")?;
    let service =
        Passkeys::new(pool.clone(), &rp, &origin).map_err(|_| "invalid WebAuthn configuration")?;
    let mut sessions = SessionLayer::new(pool.clone());
    sessions.csrf.trusted_origins = vec![origin];
    Ok(router(service, sessions))
}
fn router(service: Passkeys, sessions: SessionLayer) -> Router {
    let limiter = RateLimiter::new(service.pool.clone());
    let routes = Router::new()
        .route("/{lang}/account/passkeys", oteryn_web::html::get(page))
        .route(
            "/{lang}/account/passkeys/manage",
            oteryn_web::html::get(manage),
        )
        .route(
            "/{lang}/account/passkeys/register/start",
            post(register_start),
        )
        .route(
            "/{lang}/account/passkeys/register/finish",
            post(register_finish),
        )
        .route(
            "/{lang}/account/passkeys/authenticate/start",
            post(authenticate_start),
        )
        .route(
            "/{lang}/account/passkeys/authenticate/finish",
            post(authenticate_finish),
        )
        .route("/{lang}/account/passkeys/{id}/rename", post(rename))
        .route("/{lang}/account/passkeys/{id}/remove", post(remove))
        .route_layer(axum::middleware::from_fn_with_state(
            sessions,
            session::middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            limiter,
            oteryn_web::ratelimit::supply,
        ))
        .layer(axum::middleware::from_fn(
            oteryn_identity::sessions::alert_browser,
        ))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(32 * 1024))
        .with_state(service);
    oteryn_web::ratelimit::finish_routes(routes).layer(axum::middleware::from_fn(headers))
}
fn language(lang: &str) -> Result<Language, StatusCode> {
    match lang {
        "pl" => Ok(Language::Pl),
        "en" => Ok(Language::En),
        _ => Err(StatusCode::NOT_FOUND),
    }
}
#[derive(askama::Template)]
#[template(
    path = "account/passkeys/page.html",
    config = "../../templates/account/passkeys/askama.toml"
)]
struct Page {
    lang: &'static str,
    csrf: String,
    login_query: String,
    account: bool,
    keys: Vec<oteryn_identity::passkeys::ListedPasskey>,
}
impl Page {
    fn overview_enabled(&self) -> bool {
        oteryn_identity::navigation::overview_enabled()
    }

    fn text(&self, key: &str) -> String {
        if !key.starts_with("passkeys-") {
            return if self.lang == "en" {
                Language::En
            } else {
                Language::Pl
            }
            .text(key);
        }
        use fluent_bundle::{FluentBundle, FluentResource};
        let source = if self.lang == "en" {
            include_str!("../../../templates/account/passkeys/en.ftl")
        } else {
            include_str!("../../../templates/account/passkeys/pl.ftl")
        };
        let Ok(resource) = FluentResource::try_new(source.to_owned()) else {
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
async fn manage(
    state: State<Passkeys>,
    lang: Path<String>,
    Extension(session): Extension<BrowserSession>,
    uri: Uri,
) -> Result<Response, StatusCode> {
    language(&lang)?;
    if session.account_id().await.is_none() {
        return Err(StatusCode::FORBIDDEN);
    }
    page(state, lang, uri, Extension(session), None).await
}

async fn page(
    State(service): State<Passkeys>,
    Path(lang): Path<String>,
    uri: Uri,
    Extension(session): Extension<BrowserSession>,
    report: Option<Extension<ReportReturn>>,
) -> Result<Response, StatusCode> {
    let lang = language(&lang)?;
    let account = session.account_id().await;
    let attempt = crate::login_http::LoginAttempt::parse(&uri, false)?;
    let target = attempt
        .target(&session)
        .await?
        .or_else(|| report.as_deref().map(|report| report.path().to_owned()));
    if account.is_some()
        && let Some(target) = target
    {
        return Ok(Redirect::to(&target).into_response());
    }
    let keys = if let Some(id) = account {
        service.entries(id).await.map_err(|error| match error {
            Error::Refused => StatusCode::FORBIDDEN,
            Error::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
        })?
    } else {
        Vec::new()
    };
    let native_query = attempt.query();
    let page = Page {
        lang: lang.code(),
        csrf: session
            .csrf_token()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
        login_query: if native_query.is_empty() {
            crate::login_http::report_query(report.as_deref())
        } else {
            native_query
        },
        account: account.is_some(),
        keys,
    };
    let mut response = oteryn_web::render(&page);
    response.headers_mut().insert(
        "cache-control",
        "no-store"
            .parse()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
    );
    Ok(response)
}
/// Both absent peer information and untrusted proxy state deny before any ceremony work.
async fn charge(
    service: &Passkeys,
    limiter: &RateLimiter,
    session: &BrowserSession,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: &HeaderMap,
    lang: Language,
) -> Result<(), Box<Response>> {
    let Some(Extension(ConnectInfo(peer))) = peer else {
        return Err(Box::new(Denial::Unavailable.response(lang, true)));
    };
    let ip = limiter
        .trusted_proxies
        .client_ip(peer, headers)
        .map_err(|e| Box::new(e.response(lang, true)))?;
    let mut keys = Keys::source(ip);
    limiter
        .check(NamedPolicy::IdentityLoginSource, &[keys.clone()])
        .await
        .map_err(|e| Box::new(e.response(lang, true)))?;
    if let Some(account) = session.account_id().await {
        keys.account = Some(account.to_string());
        limiter
            .check(NamedPolicy::IdentitySecurityMutation, &[keys])
            .await
            .map_err(|e| Box::new(e.response(lang, true)))?;
    }
    service
        .audit(session.account_id().await, "passkey.attempt")
        .await
        .map_err(|_| Box::new(StatusCode::SERVICE_UNAVAILABLE.into_response()))?;
    Ok(())
}
async fn refused(
    service: &Passkeys,
    session: &BrowserSession,
    result: Result<serde_json::Value, Error>,
) -> Response {
    match result {
        Ok(value) => {
            let mut response = Json(value).into_response();
            response.headers_mut().insert(
                "cache-control",
                axum::http::HeaderValue::from_static("no-store"),
            );
            response
        }
        Err(error) => {
            if let Some(account) = session.account_id().await
                && service
                    .audit(Some(account), "passkey.refused")
                    .await
                    .is_err()
            {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            match error {
                Error::Refused => StatusCode::FORBIDDEN.into_response(),
                Error::Storage(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Password {
    password: String,
    /// Authenticator or backup code with TOTP, otherwise the confirmed
    /// recovery key; required when either exists.
    #[serde(default)]
    step_up: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}
async fn confirm(
    service: &Passkeys,
    session: &BrowserSession,
    password: String,
) -> Result<oteryn_identity::login::Authorization, Error> {
    let account = session.account_id().await.ok_or(Error::Refused)?;
    service.confirm_password(account, password).await
}
// Each endpoint charges the shared limiter before credential verification.
macro_rules! endpoint {
    ($name:ident, $body:ident, $payload:ty $(, $extra:ident: $extractor:ty)?) => {
        async fn $name(
            State(service): State<Passkeys>,
            Path(path): Path<std::collections::HashMap<String, String>>,
            Extension(session): Extension<BrowserSession>,
            Extension(limiter): Extension<RateLimiter>,
            peer: Option<Extension<ConnectInfo<SocketAddr>>>,
            (headers, uri, $($extra,)?): (HeaderMap, Uri, $($extractor,)?),
            payload: Result<Json<$payload>, axum::extract::rejection::JsonRejection>,
        ) -> Response {
            let Ok(lang) = language(path.get("lang").map_or("", String::as_str)) else {
                return StatusCode::NOT_FOUND.into_response();
            };
            if let Err(response) = charge(&service, &limiter, &session, peer, &headers, lang).await
            {
                return *response;
            }
            let result = async {
                let Json(input) = payload.map_err(|_| Error::Refused)?;
                let binding = session.csrf_token().await?;
                $body(&service, &session, &binding, input, &path, &uri $(, $extra)?).await
            }
            .await;
            refused(&service, &session, result).await
        }
    };
}
async fn begin_register(
    service: &Passkeys,
    session: &BrowserSession,
    binding: &str,
    input: Password,
    _: &std::collections::HashMap<String, String>,
    _: &Uri,
) -> Result<serde_json::Value, Error> {
    let account = confirm(service, session, input.password).await?;
    serde_json::to_value(
        service
            .begin_registration_with_step_up(binding, account, &input.step_up)
            .await?,
    )
    .map_err(|_| Error::Refused)
}
async fn end_register(
    service: &Passkeys,
    session: &BrowserSession,
    binding: &str,
    input: Completion,
    path: &std::collections::HashMap<String, String>,
    _: &Uri,
) -> Result<serde_json::Value, Error> {
    let account = session.account_id().await.ok_or(Error::Refused)?;
    service.finish_registration(binding, account, input).await?;
    let lang = path.get("lang").ok_or(Error::Refused)?;
    Ok(
        serde_json::json!({"ok":true, "location":sign_in_path(lang, oteryn_identity::login::enabled())}),
    )
}
/// Where a browser goes once its passkey state changed: password sign-in when
/// that route exists, otherwise back to the passkey page it came from.
fn sign_in_path(lang: &str, login_enabled: bool) -> String {
    if login_enabled {
        format!("/{lang}/login")
    } else {
        format!("/{lang}/account/passkeys")
    }
}
/// How long a sign-in ceremony may last when its browser binding allows it.
const CEREMONY_SECONDS: u32 = 300;
async fn begin_authenticate(
    service: &Passkeys,
    session: &BrowserSession,
    binding: &str,
    _: Empty,
    _: &std::collections::HashMap<String, String>,
    _: &Uri,
) -> Result<serde_json::Value, Error> {
    if session.account_id().await.is_some() {
        return Err(Error::Refused);
    }
    let mut tx = oteryn_db::transaction::begin_mutation(&service.pool).await?;
    let deadline = session
        .anonymous_deadline_in(&mut tx)
        .await?
        .ok_or(Error::Refused)?;
    // A ceremony must not outlive the browser binding that finishes it.
    let enough: bool = sqlx::query_scalar("SELECT $1>=clock_timestamp()+make_interval(secs=>$2)")
        .bind(deadline)
        .bind(f64::from(CEREMONY_SECONDS))
        .fetch_one(&mut *tx)
        .await?;
    let rotation = if enough {
        None
    } else {
        // Renewal that would drop a pending sign-in keeps the binding; the
        // ceremony then ends with it instead of outliving its continuation.
        match session
            .renew_anonymous_in(&mut tx, CEREMONY_SECONDS)
            .await?
            .ok_or(Error::Refused)?
        {
            session::AnonymousRenewal::Renewed(rotation, deadline) => Some((rotation, deadline)),
            session::AnonymousRenewal::Unchanged => None,
        }
    };
    let (binding, deadline) = rotation
        .as_ref()
        .map_or((binding, deadline), |(rotation, deadline)| {
            (rotation.csrf(), *deadline)
        });
    let challenge = service
        .begin_authentication_in(&mut tx, binding, deadline)
        .await?;
    let mut response = serde_json::to_value(challenge).map_err(|_| Error::Refused)?;
    if rotation.is_some() {
        response["csrf"] = binding.into();
    }
    if let Some((rotation, _)) = rotation {
        session::commit_rotation(session, tx, rotation).await?;
    } else {
        tx.commit().await?;
    }
    Ok(response)
}
async fn end_authenticate(
    service: &Passkeys,
    session: &BrowserSession,
    binding: &str,
    input: Completion,
    _: &std::collections::HashMap<String, String>,
    uri: &Uri,
    (checkout, report): (CheckoutAvailability, Option<Extension<ReportReturn>>),
) -> Result<serde_json::Value, Error> {
    if session.account_id().await.is_some() {
        return Err(Error::Refused);
    }
    let target = crate::login_http::LoginAttempt::parse(uri, false)
        .map_err(|_| Error::Refused)?
        .target(session)
        .await
        .map_err(|status| {
            if status == StatusCode::BAD_REQUEST {
                Error::Refused
            } else {
                Error::Storage(sqlx::Error::Protocol(
                    "native login continuation unavailable".into(),
                ))
            }
        })?;
    let mut tx = oteryn_db::transaction::begin_mutation(&service.pool).await?;
    let proof = match service.finish_authorized_in(&mut tx, binding, input).await {
        Err(Error::Refused) => {
            // Commit the consumed ceremony so an invalid assertion stays burned.
            tx.commit().await?;
            crate::login_http::record_failure(&service.pool).await;
            return Err(Error::Refused);
        }
        result => result?,
    };
    let account = proof.account;
    let rotation = session::rotate_guest_login_in_transaction(
        session,
        &mut tx,
        account,
        proof.generation(),
        &[
            crate::mfa_http::PENDING.name(),
            crate::mfa_http::GRANT.name(),
        ],
    )
    .await?;
    oteryn_identity::sessions::Sessions {
        pool: service.pool(),
    }
    .record_login_in(
        &mut tx,
        &oteryn_identity::sessions::Actor {
            account,
            hash: rotation.identity_hash(),
        },
    )
    .await
    .map_err(|_| Error::Refused)?;
    let target = target.or_else(|| report.as_deref().map(|report| report.path().to_owned()));
    let target =
        crate::login_http::selected_return(&mut tx, &rotation.identity_hash(), target, checkout)
            .await?;
    session::commit_rotation(session, tx, rotation).await?;
    let mut result = serde_json::json!({"ok":true});
    if let Some(target) = target {
        result["location"] = target.into();
    }
    Ok(result)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemovalForm {
    _csrf: String,
    password: String,
    #[serde(default)]
    step_up: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameForm {
    _csrf: String,
    label: String,
}

async fn rename(
    State(service): State<Passkeys>,
    Path((lang, id)): Path<(String, String)>,
    Extension(session): Extension<BrowserSession>,
    Extension(limiter): Extension<RateLimiter>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    request: Request,
) -> Result<Response, StatusCode> {
    let language = language(&lang)?;
    if let Err(response) = charge(
        &service,
        &limiter,
        &session,
        peer,
        request.headers(),
        language,
    )
    .await
    {
        return Ok(*response);
    }
    let owner = session.account_id().await.ok_or(StatusCode::FORBIDDEN)?;
    let binding = session
        .csrf_token()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let actor = oteryn_identity::mutation_actor::MutationActor::browser(owner, binding);
    let id = Uuid::parse_str(&id).map_err(|_| StatusCode::BAD_REQUEST)?;
    let Form(input) = Form::<RenameForm>::from_request(request, &())
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    service
        .rename(actor, id, &input.label)
        .await
        .map_err(|e| match e {
            Error::Refused => StatusCode::UNPROCESSABLE_ENTITY,
            Error::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
        })?;
    Ok(Redirect::to(&format!("/{lang}/account/passkeys/manage")).into_response())
}

async fn remove(
    State(service): State<Passkeys>,
    Path((lang, id)): Path<(String, String)>,
    Extension(session): Extension<BrowserSession>,
    Extension(limiter): Extension<RateLimiter>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    request: Request,
) -> Response {
    let Ok(lang) = language(&lang) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Err(response) = charge(&service, &limiter, &session, peer, request.headers(), lang).await
    {
        return *response;
    }
    let browser_form = request
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.split(';').next() == Some("application/x-www-form-urlencoded"));
    let result = async {
        let id = Uuid::parse_str(&id).map_err(|_| Error::Refused)?;
        let input = if browser_form {
            let Form(input) = Form::<RemovalForm>::from_request(request, &())
                .await
                .map_err(|_| Error::Refused)?;
            Password {
                password: input.password,
                step_up: input.step_up,
            }
        } else {
            let Json(input) = Json::<Password>::from_request(request, &())
                .await
                .map_err(|_| Error::Refused)?;
            input
        };
        let binding = session.csrf_token().await?;
        let account = confirm(&service, &session, input.password).await?;
        service
            .remove_with_step_up(&binding, account, id, &input.step_up)
            .await?;
        Ok(serde_json::json!({"ok":true}))
    }
    .await;
    if result.is_ok() && browser_form {
        return Redirect::to(&sign_in_path(
            lang.code(),
            oteryn_identity::login::enabled(),
        ))
        .into_response();
    }
    refused(&service, &session, result).await
}
endpoint!(register_start, begin_register, Password);
endpoint!(register_finish, end_register, Completion);
endpoint!(authenticate_start, begin_authenticate, Empty);
endpoint!(authenticate_finish, end_authenticate, Completion, continuation: (CheckoutAvailability, Option<Extension<ReportReturn>>));

async fn headers(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let mut response = next.run(request).await;
    for (name, value) in [
        (
            "content-security-policy",
            "default-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'",
        ),
        (
            "strict-transport-security",
            "max-age=63072000; includeSubDomains",
        ),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "strict-origin"),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=()",
        ),
        ("cache-control", "no-store"),
    ] {
        response
            .headers_mut()
            .insert(name, axum::http::HeaderValue::from_static(value));
    }
    response
}

#[cfg(test)]
#[path = "passkeys_http_tests.rs"]
mod tests;
