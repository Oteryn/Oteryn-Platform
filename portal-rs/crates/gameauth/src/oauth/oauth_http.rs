use super::browser_attempt as browser_flow;
use super::challenge::{self, Attempt, ChallengeConfig, Completion, Outcome};
use super::*;
use askama::Template;
use axum::{
    Extension, Form, Json, Router,
    extract::{OriginalUri, Query, State},
    http::{Method, StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use fluent_bundle::{FluentBundle, FluentResource};
use std::{collections::BTreeMap, net::SocketAddr};

/// Supplied exclusively by the web session adapter after CSRF verification.
#[derive(Clone)]
pub struct Browser {
    pub account: Option<Uuid>,
    pub csrf: String,
    pub language: String,
}
/// Supplied exclusively by the web session adapter, next to [`Browser`], when the
/// browser session held a live web MFA grant for `account`. Used for rendering only;
/// code issuance revalidates [`BrowserProof`]. Never built from request input.
#[derive(Clone, Copy)]
pub struct MfaSession {
    pub account: Uuid,
}
/// Server-side session identity, revalidated under the account lock at issuance.
#[derive(Clone)]
pub struct BrowserProof {
    pub session_hash: Vec<u8>,
    pub mfa_grant_hash: Option<Vec<u8>>,
}
#[derive(Clone)]
struct HttpState {
    pool: PgPool,
    config: Config,
    challenge: ChallengeConfig,
}
pub fn browser_routes(pool: PgPool, config: Config) -> Router {
    browser_routes_with(pool, config, ChallengeConfig::from_env())
}
/// [`browser_routes`] with an explicit native login challenge policy.
pub fn browser_routes_with(pool: PgPool, config: Config, challenge: ChallengeConfig) -> Router {
    let mut router = Router::new()
        .route("/oauth/authorize", get(show).post(consent))
        .route(browser_flow::CONTINUE, get(resume))
        .route(browser_flow::RESTART, get(restart));
    // Flag off: the path stays unrouted, exactly as before the challenge existed.
    if challenge.enabled {
        router = router.route(
            "/oauth/challenge",
            get(show_challenge).post(complete_challenge),
        );
    }
    router
        .layer(axum::extract::DefaultBodyLimit::max(16 * 1024))
        .with_state(HttpState {
            pool,
            config,
            challenge,
        })
}
pub fn token_routes(pool: PgPool, config: Config) -> Router {
    token_routes_with(pool, config, ChallengeConfig::from_env())
}
/// [`token_routes`] with an explicit native login challenge policy.
pub fn token_routes_with(pool: PgPool, config: Config, challenge: ChallengeConfig) -> Router {
    Router::new()
        .route("/oauth/token", post(token))
        .layer(axum::extract::DefaultBodyLimit::max(16 * 1024))
        .with_state(HttpState {
            pool,
            config,
            challenge,
        })
}
fn response(error: Error) -> Response {
    let (status, code, description) = match error {
        Error::Disabled => (
            StatusCode::NOT_FOUND,
            "invalid_request",
            "The requested resource is unavailable.",
        ),
        Error::InvalidRequest => (
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "The request is missing a required parameter or is malformed.",
        ),
        Error::InvalidGrant | Error::BrowserAttemptExpired => (
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "The provided authorization grant is invalid.",
        ),
        Error::InvalidClient => (
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "Client authentication failed.",
        ),
        Error::UnsupportedGrant => (
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "The authorization grant type is not supported by the authorization server.",
        ),
        Error::Unavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "The authorization server is unavailable.",
        ),
    };
    no_store(
        (
            status,
            Json(serde_json::json!({"error":code,"error_description":description})),
        )
            .into_response(),
    )
}
fn no_store(mut r: Response) -> Response {
    r.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    r.headers_mut()
        .insert(header::PRAGMA, header::HeaderValue::from_static("no-cache"));
    r
}
async fn refused(state: &HttpState, account: Option<Uuid>, error: Error) -> Response {
    if audit(&state.pool, account, "oauth_refused").await.is_err() {
        return response(Error::Unavailable);
    }
    response(error)
}
#[derive(Template)]
#[template(
    path = "oauth/consent.html",
    config = "../../templates/oauth/askama.toml"
)]
struct ConsentPage {
    lang: String,
    title: String,
    description: String,
    approve: String,
    deny: String,
    csrf: String,
    skip: String,
    request: Authorization,
}
fn texts(language: &str, scope: &str) -> Result<[String; 5], Error> {
    let source = if language == "en" {
        include_str!("../../../../templates/oauth/en.ftl")
    } else {
        include_str!("../../../../templates/oauth/pl.ftl")
    };
    let locale = language
        .parse::<unic_langid::LanguageIdentifier>()
        .map_err(|_| Error::Unavailable)?;
    let mut bundle = FluentBundle::new(vec![locale]);
    let resource = FluentResource::try_new(source.to_owned()).map_err(|_| Error::Unavailable)?;
    bundle
        .add_resource(resource)
        .map_err(|_| Error::Unavailable)?;
    let mut output = Vec::new();
    for key in [
        "oauth-title",
        match scope {
            TICKET_SCOPE => "oauth-description",
            ACCOUNT_SERVICES_SCOPE => "oauth-account-services",
            ACCOUNT_READ_SCOPE => "oauth-account-read",
            _ => return Err(Error::InvalidRequest),
        },
        "oauth-approve",
        "oauth-deny",
        "oauth-skip",
    ] {
        let pattern = bundle
            .get_message(key)
            .and_then(|m| m.value())
            .ok_or(Error::Unavailable)?;
        let mut errors = Vec::new();
        output.push(
            bundle
                .format_pattern(pattern, None, &mut errors)
                .into_owned(),
        );
        if !errors.is_empty() {
            return Err(Error::Unavailable);
        }
    }
    output.try_into().map_err(|_| Error::Unavailable)
}
fn sign_in(language: &str, id: Uuid) -> Response {
    let language = if language == "en" { "en" } else { "pl" };
    no_store(Redirect::to(&format!("/{language}/login?oauth_attempt={id}")).into_response())
}

#[derive(Template)]
#[template(
    path = "oauth/step_up.html",
    config = "../../templates/oauth/askama.toml"
)]
struct StepUpPage {
    lang: &'static str,
    title: String,
    action: String,
    csrf: String,
    id: Uuid,
}

fn reauthenticate(language: &str, id: Uuid, csrf: String) -> Response {
    let lang = if language == "en" { "en" } else { "pl" };
    let Ok([title, action]) = messages(lang, ["oauth-step-up-title", "oauth-step-up-action"])
    else {
        return response(Error::Unavailable);
    };
    match (StepUpPage {
        lang,
        title,
        action,
        csrf,
        id,
    })
    .render()
    {
        Ok(html) => no_store(Html(html).into_response()),
        Err(_) => response(Error::Unavailable),
    }
}

#[derive(Deserialize)]
struct ResumeQuery {
    oauth_attempt: Uuid,
    lang: Option<String>,
}

async fn resume(
    State(state): State<HttpState>,
    Extension(browser): Extension<Browser>,
    Query(query): Query<ResumeQuery>,
) -> Response {
    if !state.config.enabled {
        return response(Error::Disabled);
    }
    let attempt = match browser_flow::load(&state.pool, query.oauth_attempt).await {
        Ok(Some(attempt)) => attempt,
        Ok(None) => return refused(&state, browser.account, Error::InvalidRequest).await,
        Err(error) => return refused(&state, browser.account, error).await,
    };
    if attempt.challenge && challenge_off(&state) {
        return response(Error::Disabled);
    }
    if !attempt.permits(browser.account) {
        return refused(&state, browser.account, Error::InvalidRequest).await;
    }
    if !attempt.live {
        return expired(
            &state,
            browser.account,
            query.lang.as_deref().unwrap_or(&browser.language),
        )
        .await;
    }
    let Some(target) = attempt.target.filter(|target| {
        target
            .parse()
            .is_ok_and(|uri| state.config.accepts_browser_return(&uri, &state.challenge))
    }) else {
        return refused(&state, browser.account, Error::InvalidRequest).await;
    };
    no_store(Redirect::to(&target).into_response())
}

#[derive(Deserialize)]
struct RestartQuery {
    lang: Option<String>,
}

async fn restart(
    State(state): State<HttpState>,
    Extension(browser): Extension<Browser>,
    Query(query): Query<RestartQuery>,
) -> Response {
    if !state.config.enabled {
        return response(Error::Disabled);
    }
    expired(
        &state,
        browser.account,
        query.lang.as_deref().unwrap_or(&browser.language),
    )
    .await
}

#[derive(Template)]
#[template(
    path = "oauth/restart.html",
    config = "../../templates/oauth/askama.toml"
)]
struct RestartPage {
    lang: &'static str,
    title: String,
    instruction: String,
}

async fn expired(state: &HttpState, account: Option<Uuid>, language: &str) -> Response {
    if audit(&state.pool, account, "oauth_refused").await.is_err() {
        return response(Error::Unavailable);
    }
    let lang = if language == "en" { "en" } else { "pl" };
    let Ok([title, instruction]) =
        messages(lang, ["oauth-expired-title", "oauth-expired-instruction"])
    else {
        return response(Error::Unavailable);
    };
    match (RestartPage {
        lang,
        title,
        instruction,
    })
    .render()
    {
        Ok(html) => no_store((StatusCode::GONE, Html(html)).into_response()),
        Err(_) => response(Error::Unavailable),
    }
}

/// Use the same relative path bound for initial requests, retries and returns.
fn browser_target(uri: &axum::http::Uri) -> Option<&str> {
    let target = uri.path_and_query()?.as_str();
    (uri.scheme().is_none()
        && uri.authority().is_none()
        && target.len() <= 8192
        && target
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b'#' && b != b'\\'))
    .then_some(target)
}

fn unique_fields(pairs: Vec<(String, String)>) -> Option<BTreeMap<String, String>> {
    let mut fields = BTreeMap::new();
    for (key, value) in pairs {
        if fields.insert(key, value).is_some() {
            return None;
        }
    }
    Some(fields)
}

fn browser_authorization(
    mut fields: BTreeMap<String, String>,
) -> Option<(Authorization, Option<i64>)> {
    let deadline = match fields.remove("attempt_expires_at") {
        Some(raw) => {
            let seconds = raw.parse::<i64>().ok()?;
            if !(1..=253_402_300_799).contains(&seconds) || seconds.to_string() != raw {
                return None;
            }
            Some(seconds)
        }
        None => None,
    };
    let request = serde_json::from_value(serde_json::json!(fields)).ok()?;
    Some((request, deadline))
}

pub(super) fn authorization_query(uri: &axum::http::Uri) -> Option<(Authorization, Option<i64>)> {
    let Query(pairs) = Query::<Vec<(String, String)>>::try_from_uri(uri).ok()?;
    browser_authorization(unique_fields(pairs)?)
}

/// True only for a server-supplied proof bound to the same account.
fn mfa_proven(mfa: Option<Extension<MfaSession>>, account: Uuid) -> bool {
    mfa.is_some_and(|Extension(m)| m.account == account)
}
async fn show(
    State(state): State<HttpState>,
    Extension(browser): Extension<Browser>,
    mfa: Option<Extension<MfaSession>>,
    OriginalUri(uri): OriginalUri,
    method: Method,
) -> Response {
    if !state.config.enabled {
        return response(Error::Disabled);
    }
    if method != Method::GET {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let Some(target) = browser_target(&uri) else {
        return refused(&state, browser.account, Error::InvalidRequest).await;
    };
    let Some((request, deadline)) = authorization_query(&uri) else {
        return refused(&state, browser.account, Error::InvalidRequest).await;
    };
    if !request.valid(&state.config) {
        return refused(&state, browser.account, Error::InvalidRequest).await;
    }
    let digest = browser_flow::authorization_hash(&request);
    let attempt = match browser_flow::start(&state.pool, &digest, target, false, deadline).await {
        Ok(attempt) => attempt,
        Err(error) => return refused(&state, browser.account, error).await,
    };
    if !attempt.permits(browser.account) {
        return refused(&state, browser.account, Error::InvalidRequest).await;
    }
    if !attempt.live {
        return expired(&state, browser.account, &browser.language).await;
    }
    let Some(account) = browser.account else {
        return sign_in(&browser.language, attempt.id);
    };
    let mfa = mfa_proven(mfa, account);
    let language = browser.language.clone();
    let csrf = browser.csrf.clone();
    let result = async {
        let mut tx = state.pool.begin().await?;
        let proof = step_up(&mut tx, account, mfa).await?;
        let current = browser_flow::by_hash(&mut *tx, &digest).await?;
        if !current
            .as_ref()
            .is_some_and(|attempt| attempt.live && attempt.permits(Some(account)))
        {
            return Err(Error::BrowserAttemptExpired);
        }
        if proof.is_none() {
            tx.commit().await?;
            return Ok(None);
        }
        event(&mut tx, Some(account), "consent_presented").await?;
        tx.commit().await?;
        let [title, description, approve, deny, skip] = texts(&browser.language, &request.scope)?;
        let origin = url::Url::parse(&request.redirect_uri)
            .map_err(|_| Error::InvalidRequest)?
            .origin()
            .ascii_serialization();
        let page = ConsentPage {
            lang: browser.language,
            title,
            description,
            approve,
            deny,
            csrf: browser.csrf,
            skip,
            request,
        };
        let mut response = Html(page.render().map_err(|_| Error::Unavailable)?).into_response();
        response.extensions_mut().insert(ConsentOrigin(origin));
        Ok(Some(response))
    }
    .await;
    match result {
        Ok(Some(response)) => no_store(response),
        Ok(None) => reauthenticate(&language, attempt.id, csrf),
        Err(Error::BrowserAttemptExpired) => expired(&state, Some(account), &language).await,
        Err(e) => refused(&state, Some(account), e).await,
    }
}
async fn consent(
    State(state): State<HttpState>,
    Extension(browser): Extension<Browser>,
    proof: Option<Extension<BrowserProof>>,
    form: Result<Form<Vec<(String, String)>>, axum::extract::rejection::FormRejection>,
) -> Response {
    if !state.config.enabled {
        return response(Error::Disabled);
    }
    let Some(account) = browser.account else {
        return refused(&state, None, Error::InvalidGrant).await;
    };
    let Ok(Form(pairs)) = form else {
        return refused(&state, Some(account), Error::InvalidRequest).await;
    };
    let Some(mut fields) = unique_fields(pairs) else {
        return refused(&state, Some(account), Error::InvalidRequest).await;
    };
    let csrf = fields.remove("_csrf").unwrap_or_default();
    if !same(csrf.as_bytes(), browser.csrf.as_bytes()) || csrf.len() != 64 {
        return refused(&state, Some(account), Error::InvalidRequest).await;
    }
    let decision = fields.remove("decision").unwrap_or_default();
    let Some((request, _)) = browser_authorization(fields) else {
        return refused(&state, Some(account), Error::InvalidRequest).await;
    };
    if !request.valid(&state.config) || !matches!(decision.as_str(), "approve" | "deny") {
        return refused(&state, Some(account), Error::InvalidRequest).await;
    }
    let digest = browser_flow::authorization_hash(&request);
    let attempt = match browser_flow::by_hash(&state.pool, &digest).await {
        Ok(Some(attempt)) if attempt.permits(Some(account)) => attempt,
        Ok(_) => return refused(&state, Some(account), Error::InvalidGrant).await,
        Err(error) => return refused(&state, Some(account), error).await,
    };
    if !attempt.live {
        return expired(&state, Some(account), &browser.language).await;
    }
    let mut redirect = match url::Url::parse(&request.redirect_uri) {
        Ok(u) => u,
        Err(_) => return refused(&state, Some(account), Error::InvalidRequest).await,
    };
    let Some(Extension(proof)) = proof else {
        return refused(&state, Some(account), Error::InvalidGrant).await;
    };
    if decision == "deny" {
        let result = async {
            let mut tx = state.pool.begin().await?;
            credentials(&mut tx, account).await?;
            lock_browser_session(&mut tx, account, &proof).await?;
            event(&mut tx, Some(account), "consent_denied").await?;
            browser_flow::finish(&mut tx, &digest, account).await?;
            tx.commit().await?;
            Ok::<_, Error>(())
        }
        .await;
        match result {
            Ok(()) => {}
            Err(Error::BrowserAttemptExpired) => {
                return expired(&state, Some(account), &browser.language).await;
            }
            Err(error) => return refused(&state, Some(account), error).await,
        }
        redirect
            .query_pairs_mut()
            .append_pair("error", "access_denied")
            .append_pair("state", &request.state);
    } else {
        match approve_browser(&state.pool, &state.config, account, &proof, &request).await {
            Ok(None) => return reauthenticate(&browser.language, attempt.id, browser.csrf),
            Ok(Some(code)) => {
                redirect
                    .query_pairs_mut()
                    .append_pair("code", &code)
                    .append_pair("state", &request.state);
            }
            Err(Error::BrowserAttemptExpired) => {
                return expired(&state, Some(account), &browser.language).await;
            }
            Err(e) => return refused(&state, Some(account), e).await,
        }
    }
    let mut r = Redirect::to(redirect.as_str()).into_response();
    *r.status_mut() = StatusCode::FOUND;
    no_store(r)
}
async fn token(
    State(state): State<HttpState>,
    peer: Option<Extension<axum::extract::ConnectInfo<SocketAddr>>>,
    headers: axum::http::HeaderMap,
    form: Result<Form<TokenRequest>, axum::extract::rejection::FormRejection>,
) -> Response {
    if !state.config.enabled {
        return response(Error::Disabled);
    }
    let source = || {
        peer.and_then(|Extension(axum::extract::ConnectInfo(peer))| {
            oteryn_internal_api::proxy::TrustedProxies::configured()
                .ok()?
                .client_ip(peer, &headers)
                .ok()
        })
    };
    let Ok(Form(input)) = form else {
        // A malformed request still counts for its source, usable or not.
        if let (true, Some(source)) = (state.challenge.enabled, source())
            && challenge::charge_source(&state.pool, &state.challenge, source)
                .await
                .is_err()
        {
            return refused(&state, None, Error::Unavailable).await;
        }
        return refused(&state, None, Error::InvalidRequest).await;
    };
    if !state.challenge.enabled || input.grant_type != "authorization_code" {
        // Flag off: the retry fields are refused exactly as unknown fields were.
        if !state.challenge.enabled && input.has_challenge_fields() {
            return refused(&state, None, Error::InvalidRequest).await;
        }
        // A missing or unknown grant type is refused below, but with the flag
        // on it counts for its source first, as a malformed form does. The
        // refresh grant keeps its own path.
        if state.challenge.enabled
            && input.grant_type != "refresh_token"
            && let Some(source) = source()
            && challenge::charge_source(&state.pool, &state.challenge, source)
                .await
                .is_err()
        {
            return refused(&state, None, Error::Unavailable).await;
        }
        return match exchange(&state.pool, &state.config, &input).await {
            Ok(tokens) => no_store(Json(tokens).into_response()),
            Err(e) => refused(&state, None, e).await,
        };
    }
    let Some(source) = source() else {
        return refused(&state, None, Error::Unavailable).await;
    };
    if !state.challenge.usable() {
        // Enabled but unusable: the attempt still counts for its source, so
        // a replica with a broken policy keeps the evidence the others act on;
        // the answer is 503 whether or not the charge lands.
        let _ = challenge::charge_source(&state.pool, &state.challenge, source).await;
        return refused(&state, None, Error::Unavailable).await;
    }
    match challenge::exchange(&state.pool, &state.config, &state.challenge, &input, source).await {
        Ok(Outcome::Tokens(tokens)) => no_store(Json(tokens).into_response()),
        Ok(Outcome::Challenge { id, expires_in }) => challenge_required(id, expires_in),
        Err(e) => refused(&state, None, e).await,
    }
}
/// OTERYN_NATIVE_LOGIN_CHALLENGE_V1: exactly these members, in this order.
#[derive(serde::Serialize)]
struct ChallengeRequired {
    error: &'static str,
    challenge_id: String,
    expires_in: i32,
}
fn challenge_required(id: Uuid, expires_in: i32) -> Response {
    no_store(
        (
            StatusCode::FORBIDDEN,
            Json(ChallengeRequired {
                error: "oteryn_challenge_required",
                challenge_id: id.hyphenated().to_string(),
                expires_in,
            }),
        )
            .into_response(),
    )
}

#[derive(Template)]
#[template(
    path = "oauth/challenge.html",
    config = "../../templates/oauth/askama.toml"
)]
struct ChallengePage {
    lang: String,
    title: String,
    intro: String,
    code_label: String,
    code: String,
    alternative_label: String,
    alternative: String,
    answer_label: String,
    submit: String,
    skip: String,
    error: Option<String>,
    csrf: String,
    attempt: Attempt,
}
fn messages<const N: usize>(language: &str, keys: [&str; N]) -> Result<[String; N], Error> {
    let source = if language == "en" {
        include_str!("../../../../templates/oauth/en.ftl")
    } else {
        include_str!("../../../../templates/oauth/pl.ftl")
    };
    let locale = language
        .parse::<unic_langid::LanguageIdentifier>()
        .map_err(|_| Error::Unavailable)?;
    let mut bundle = FluentBundle::new(vec![locale]);
    let resource = FluentResource::try_new(source.to_owned()).map_err(|_| Error::Unavailable)?;
    bundle
        .add_resource(resource)
        .map_err(|_| Error::Unavailable)?;
    let mut output = Vec::new();
    for key in keys {
        let pattern = bundle
            .get_message(key)
            .and_then(|m| m.value())
            .ok_or(Error::Unavailable)?;
        let mut errors = Vec::new();
        output.push(
            bundle
                .format_pattern(pattern, None, &mut errors)
                .into_owned(),
        );
        if !errors.is_empty() {
            return Err(Error::Unavailable);
        }
    }
    output.try_into().map_err(|_| Error::Unavailable)
}
/// The digits spelled out: the text alternative for the displayed code.
fn spelled(language: &str, code: &str) -> String {
    const EN: [&str; 10] = [
        "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
    ];
    const PL: [&str; 10] = [
        "zero",
        "jeden",
        "dwa",
        "trzy",
        "cztery",
        "pięć",
        "sześć",
        "siedem",
        "osiem",
        "dziewięć",
    ];
    let words = if language == "en" { EN } else { PL };
    code.bytes()
        .filter_map(|b| words.get(usize::from(b.wrapping_sub(b'0'))).copied())
        .collect::<Vec<_>>()
        .join(", ")
}
fn challenge_page(
    browser: &Browser,
    attempt: Attempt,
    code: &str,
    failed: bool,
) -> Result<Response, Error> {
    let [
        title,
        intro,
        code_label,
        alternative_label,
        answer_label,
        submit,
        skip,
        error,
    ] = messages(
        &browser.language,
        [
            "challenge-title",
            "challenge-intro",
            "challenge-code-label",
            "challenge-alternative-label",
            "challenge-answer-label",
            "challenge-submit",
            "oauth-skip",
            "challenge-error",
        ],
    )?;
    let origin = url::Url::parse(&attempt.redirect_uri)
        .map_err(|_| Error::InvalidRequest)?
        .origin()
        .ascii_serialization();
    let page = ChallengePage {
        lang: browser.language.clone(),
        title,
        intro,
        code_label,
        code: code.chars().map(String::from).collect::<Vec<_>>().join(" "),
        alternative_label,
        alternative: spelled(&browser.language, code),
        answer_label,
        submit,
        skip,
        error: failed.then_some(error),
        csrf: browser.csrf.clone(),
        attempt,
    };
    let mut response = Html(page.render().map_err(|_| Error::Unavailable)?).into_response();
    // The form's redirect target is the loopback return URI.
    response.extensions_mut().insert(ConsentOrigin(origin));
    Ok(no_store(response))
}
fn challenge_off(state: &HttpState) -> bool {
    !state.config.enabled || !state.challenge.enabled
}
async fn show_challenge(
    State(state): State<HttpState>,
    Extension(browser): Extension<Browser>,
    proof: Option<Extension<BrowserProof>>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    query: Result<Query<Attempt>, axum::extract::rejection::QueryRejection>,
) -> Response {
    if challenge_off(&state) {
        return response(Error::Disabled);
    }
    if !state.challenge.usable() {
        return refused(&state, browser.account, Error::Unavailable).await;
    }
    if method != Method::GET {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let Ok(Query(attempt)) = query else {
        return refused(&state, browser.account, Error::InvalidRequest).await;
    };
    let Some(id) = attempt.valid(&state.config) else {
        return refused(&state, browser.account, Error::InvalidRequest).await;
    };
    let Some(target) = browser_target(&uri) else {
        return refused(&state, browser.account, Error::InvalidRequest).await;
    };
    let Some(account) = browser.account else {
        match challenge::browser_deadline(&state.pool, &state.challenge, id, &attempt).await {
            Ok(Some(deadline)) => {
                let digest = hash(
                    &serde_json::json!([
                        "challenge",
                        id,
                        attempt.client_id,
                        attempt.redirect_uri,
                        attempt.state
                    ])
                    .to_string(),
                );
                return match browser_flow::start(&state.pool, &digest, target, true, Some(deadline))
                    .await
                {
                    Ok(attempt) if attempt.live => sign_in(&browser.language, attempt.id),
                    Ok(_) => expired(&state, None, &browser.language).await,
                    Err(error) => refused(&state, None, error).await,
                };
            }
            Ok(None) => return refused(&state, None, Error::InvalidRequest).await,
            Err(error) => return refused(&state, None, error).await,
        }
    };
    let Some(Extension(proof)) = proof else {
        return refused(&state, Some(account), Error::InvalidRequest).await;
    };
    match challenge::show(&state.pool, &state.challenge, account, &proof, id, &attempt).await {
        Ok(prompt) => match challenge_page(&browser, attempt, &prompt.code, false) {
            Ok(page) => page,
            Err(e) => refused(&state, Some(account), e).await,
        },
        Err(e) => refused(&state, Some(account), e).await,
    }
}
async fn complete_challenge(
    State(state): State<HttpState>,
    Extension(browser): Extension<Browser>,
    proof: Option<Extension<BrowserProof>>,
    form: Result<Form<Vec<(String, String)>>, axum::extract::rejection::FormRejection>,
) -> Response {
    if challenge_off(&state) {
        return response(Error::Disabled);
    }
    if !state.challenge.usable() {
        return refused(&state, browser.account, Error::Unavailable).await;
    }
    let Some(account) = browser.account else {
        return refused(&state, None, Error::InvalidGrant).await;
    };
    let Ok(Form(pairs)) = form else {
        return refused(&state, Some(account), Error::InvalidRequest).await;
    };
    let mut fields = BTreeMap::new();
    for (key, value) in pairs {
        if fields.insert(key, value).is_some() {
            return refused(&state, Some(account), Error::InvalidRequest).await;
        }
    }
    let csrf = fields.remove("_csrf").unwrap_or_default();
    if !same(csrf.as_bytes(), browser.csrf.as_bytes()) || csrf.len() != 64 {
        return refused(&state, Some(account), Error::InvalidRequest).await;
    }
    let answer = fields.remove("answer").unwrap_or_default();
    let Ok(attempt) = serde_json::from_value::<Attempt>(serde_json::json!(fields)) else {
        return refused(&state, Some(account), Error::InvalidRequest).await;
    };
    let Some(id) = attempt.valid(&state.config) else {
        return refused(&state, Some(account), Error::InvalidRequest).await;
    };
    let Some(Extension(proof)) = proof else {
        return refused(&state, Some(account), Error::InvalidRequest).await;
    };
    let answer: String = answer.chars().filter(|c| !c.is_whitespace()).collect();
    match challenge::complete(
        &state.pool,
        &state.challenge,
        account,
        &proof,
        id,
        &attempt,
        &answer,
    )
    .await
    {
        Ok(Completion::Redirect(target)) => {
            let mut r = Redirect::to(&target).into_response();
            *r.status_mut() = StatusCode::FOUND;
            no_store(r)
        }
        Ok(Completion::Retry(prompt)) => {
            match challenge_page(&browser, attempt, &prompt.code, true) {
                Ok(page) => page,
                Err(e) => refused(&state, Some(account), e).await,
            }
        }
        Err(e) => refused(&state, Some(account), e).await,
    }
}

#[derive(Clone)]
struct ConsentOrigin(String);

/// OAuth owns its protocol error envelope; the site HTML error renderer must not replace it.
pub async fn secure_response(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let mut response = no_store(next.run(request).await);
    // A no-referrer document gives native form POSTs an opaque Origin. Keep the
    // consent query out of Referer while preserving the browser's real origin
    // for the independent CSRF origin check. Protocol JSON stays no-referrer.
    let referrer = if response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/html"))
    {
        "strict-origin"
    } else {
        "no-referrer"
    };
    let mut form_action = String::from("'self'");
    if let Some(ConsentOrigin(origin)) = response.extensions_mut().remove::<ConsentOrigin>() {
        form_action.push(' ');
        form_action.push_str(&origin);
    }
    let policy = format!(
        "default-src 'none'; style-src 'self'; form-action {form_action}; base-uri 'none'; frame-ancestors 'none'"
    );
    let Ok(policy) = header::HeaderValue::from_str(&policy) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    response
        .headers_mut()
        .insert(header::CONTENT_SECURITY_POLICY, policy);
    for (name, value) in [
        (
            "strict-transport-security",
            "max-age=63072000; includeSubDomains",
        ),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", referrer),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=()",
        ),
    ] {
        response.headers_mut().insert(
            axum::http::HeaderName::from_static(name),
            header::HeaderValue::from_static(value),
        );
    }
    response
}
