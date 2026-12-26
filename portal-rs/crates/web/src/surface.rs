//! Shared response policy and module composition for public HTTP routes.

use axum::{
    Router,
    body::{Body, HttpBody},
    extract::{Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};

use crate::AppState;

pub(crate) const HSTS: &str = "max-age=63072000; includeSubDomains";
pub(crate) const PERMISSIONS: &str = "camera=(), microphone=(), geolocation=(), payment=(), usb=()";
pub(crate) const REFERRER: &str = "strict-origin-when-cross-origin";

/// Per-response script nonce. Handlers may read this request extension.
#[derive(Clone, Debug)]
pub struct CspNonce(pub String);

/// Transport policy. Disable HSTS only for a local HTTP development server.
#[derive(Clone, Copy, Debug)]
pub struct WebOptions {
    pub hsts: bool,
}

impl Default for WebOptions {
    fn default() -> Self {
        Self { hsts: true }
    }
}

/// Compose module route functions before applying the common response policy.
/// Each later module adds one `.merge(module_routes())` here.
pub fn module_router() -> Router<AppState> {
    Router::new()
}

pub(super) fn module_routes(module_entry_pages: bool) -> Router<AppState> {
    Router::new()
        .route("/pl", get(localized_home))
        .route("/en", get(localized_home))
        .route("/pl/", get(localized_home))
        .route("/en/", get(localized_home))
        .route("/language/{lang}", get(switch_language))
        .merge(crate::entry_points::routes(module_entry_pages))
}

pub(super) fn shop_fallback_routes() -> Router<AppState> {
    Router::new()
        .route("/static/thais/shop-pl.html", get(shop_fallback))
        .route("/static/thais/shop-en.html", get(shop_fallback))
}

async fn shop_fallback(request: Request) -> Response {
    let lang = request_language(&request);
    let mut chrome = request_chrome(&request, lang);
    let other = &chrome.alternate_lang;
    chrome.alternate_url = format!("/static/thais/shop-{other}.html?lang={other}");
    oteryn_ui::shop_fallback(&chrome)
}

/// Build the public surface with explicit transport options.
pub fn router_with_options(state: AppState, static_dir: &str, options: WebOptions) -> Router {
    crate::router(state, static_dir).layer(middleware::from_fn_with_state(options, transport))
}

pub(super) fn finish(router: Router) -> Router {
    router.layer(middleware::from_fn(policy))
}

async fn transport(State(options): State<WebOptions>, request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    if !options.hsts {
        response
            .headers_mut()
            .remove(header::STRICT_TRANSPORT_SECURITY);
    }
    response
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Supported locale, available as a request extension after language negotiation.
pub enum Language {
    Pl,
    En,
}
impl Language {
    /// Resolve the portal locale using the URL, preference cookie, then Accept-Language.
    pub fn for_request(request: &Request) -> Self {
        document_language(request.uri(), request.headers())
    }

    /// BCP 47 language code for templates and response headers.
    pub fn code(self) -> &'static str {
        match self {
            Self::Pl => "pl",
            Self::En => "en",
        }
    }
    /// Resolve the browser language preference from its cookie or Accept-Language.
    pub fn from_headers(headers: &HeaderMap) -> Self {
        negotiate(headers)
    }
    /// Translate a message from the shared Fluent catalog.
    pub fn text(self, id: &str) -> String {
        message(self, id)
    }

    /// Select the browser locale from the saved preference and Accept-Language.
    pub fn negotiate(headers: &HeaderMap) -> Self {
        negotiate(headers)
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "pl" => Some(Self::Pl),
            "en" => Some(Self::En),
            _ => None,
        }
    }
}

/// Resolve the preferred browser language from its locale cookie and headers.
pub fn negotiate(headers: &HeaderMap) -> Language {
    if oteryn_ui::preferred_language(headers) == "en" {
        Language::En
    } else {
        Language::Pl
    }
}

/// Resolve the public document language before constructing portal chrome.
pub fn document_language(uri: &axum::http::Uri, headers: &HeaderMap) -> Language {
    if let Some(fallback) = shop_path_language(uri.path()) {
        return query_language(uri)
            .and_then(|lang| Language::parse(&lang))
            .or_else(|| oteryn_ui::requested_language(headers).and_then(Language::parse))
            .unwrap_or(fallback);
    }
    if let Some(lang) = path_language(uri.path()).or_else(|| console_language(uri)) {
        return lang;
    }
    if (matches!(uri.path(), "/news" | "/today") || uri.path().starts_with("/news/"))
        && let Some(lang) = query_language(uri)
    {
        return Language::parse(&lang).unwrap_or(Language::Pl);
    }
    negotiate(headers)
}

pub(crate) fn console_language(uri: &axum::http::Uri) -> Option<Language> {
    let path = uri.path();
    if path == "/console" || path.starts_with("/console/") {
        query_language(uri).as_deref().and_then(Language::parse)
    } else {
        None
    }
}

fn query_language(uri: &axum::http::Uri) -> Option<String> {
    serde_urlencoded::from_str::<Vec<(String, String)>>(uri.query()?)
        .ok()?
        .into_iter()
        .find_map(|(key, value)| (key == "lang").then_some(value))
}

pub(crate) fn request_language(request: &Request) -> Language {
    document_language(request.uri(), request.headers())
}

fn message(lang: Language, id: &str) -> String {
    oteryn_ui::text(lang.code(), id)
}

pub(super) fn request_chrome(request: &Request, lang: Language) -> oteryn_ui::Chrome {
    request
        .extensions()
        .get::<oteryn_ui::Chrome>()
        .cloned()
        .unwrap_or_else(|| {
            oteryn_ui::Registry::default().chrome(
                lang.code(),
                request.uri().path(),
                oteryn_ui::Account::Anonymous,
            )
        })
}

/// Future returned by a [`HomeFeed`].
pub type HomeFuture = std::pin::Pin<Box<dyn Future<Output = oteryn_ui::HomeData> + Send>>;
/// Live home-page data, composed by the binary from module read models. The
/// web crate cannot depend on those modules, so they arrive as a request
/// extension; without one the page shows every live block as unavailable.
#[derive(Clone)]
pub struct HomeFeed(pub std::sync::Arc<dyn Fn(Language) -> HomeFuture + Send + Sync>);
impl std::fmt::Debug for HomeFeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HomeFeed")
    }
}
impl HomeFeed {
    /// Attach this feed to every home route of `router`.
    pub fn layer(self, router: Router) -> Router {
        router.layer(axum::Extension(self))
    }
}
/// The request's feed future; resolved after the request is no longer borrowed.
pub(crate) fn home_data(request: &Request, lang: Language) -> Option<HomeFuture> {
    request
        .extensions()
        .get::<HomeFeed>()
        .map(|feed| (feed.0)(lang))
}
pub(crate) async fn resolve(data: Option<HomeFuture>) -> oteryn_ui::HomeData {
    match data {
        Some(future) => future.await,
        None => oteryn_ui::HomeData::default(),
    }
}
async fn localized_home(request: Request) -> Response {
    let lang = request_language(&request);
    let chrome = request_chrome(&request, lang);
    let data = home_data(&request, lang);
    drop(request);
    let origin =
        std::env::var("OTERYN_PUBLIC_ORIGIN").unwrap_or_else(|_| "http://localhost:3000".into());
    render_home(chrome, resolve(data).await, &origin)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[derive(askama::Template)]
#[template(
    source = r#"{% extends "pages/home.html" %}{% block discovery %}{{ canonical|safe }}
  {{ alternates|safe }}{% endblock %}"#,
    ext = "html"
)]
struct LocalizedHome {
    chrome: oteryn_ui::Chrome,
    data: oteryn_ui::HomeData,
    canonical: String,
    alternates: String,
}

fn render_home(
    chrome: oteryn_ui::Chrome,
    data: oteryn_ui::HomeData,
    origin: &str,
) -> Result<Response, &'static str> {
    let seo = crate::seo::Seo::new(origin, false)?;
    Ok(crate::render(&LocalizedHome {
        canonical: seo.canonical(&chrome.home_url())?,
        alternates: seo.hreflang("/pl/", "/en/")?,
        chrome,
        data,
    }))
}
pub(crate) fn path_language(path: &str) -> Option<Language> {
    Language::parse(path.split('/').nth(1).unwrap_or_default())
}

pub(crate) fn shop_path_language(path: &str) -> Option<Language> {
    match path {
        "/static/thais/shop-pl.html" => Some(Language::Pl),
        "/static/thais/shop-en.html" => Some(Language::En),
        _ => None,
    }
}
async fn switch_language(Path(lang): Path<String>) -> Response {
    let Some(language) = Language::parse(&lang) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let mut response = Redirect::to(&format!("/{}/", language.code())).into_response();
    if let Ok(cookie) = HeaderValue::from_str(&format!(
        "portal_language={}; Path=/; Max-Age=31536000; HttpOnly; SameSite=Lax; Secure",
        language.code()
    )) {
        response.headers_mut().insert(header::SET_COOKIE, cookie);
    }
    response
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ErrorRepresentation {
    DefaultHtml,
    Html,
    Json,
    Unacceptable,
}

fn split_media_header(value: &str, delimiter: char) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    let mut escaped = false;
    value.split(move |character| {
        if escaped {
            escaped = false;
        } else if quoted && character == '\\' {
            escaped = true;
        } else if character == '"' {
            quoted = !quoted;
        } else if !quoted && character == delimiter {
            return true;
        }
        false
    })
}

fn accepts_utf8(value: &str) -> bool {
    let Some(quoted) = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
    else {
        return value.eq_ignore_ascii_case("utf-8");
    };
    let mut bytes = quoted.bytes();
    b"utf-8".iter().all(|expected| {
        let actual = match bytes.next() {
            Some(b'\\') => bytes.next(),
            other => other,
        };
        actual.is_some_and(|actual| actual.eq_ignore_ascii_case(expected))
    }) && bytes.next().is_none()
}

pub(crate) fn error_representation(headers: &HeaderMap) -> ErrorRepresentation {
    use ErrorRepresentation::*;
    if !headers.contains_key(header::ACCEPT) {
        return DefaultHtml;
    }

    let mut html = (0, false, 0.0_f32);
    let mut json = (0, false, 0.0_f32);
    'media_range: for item in headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| split_media_header(value, ','))
    {
        let mut parts = split_media_header(item, ';').map(str::trim);
        let range = parts.next().unwrap_or_default();
        let mut quality = 1.0;
        let mut requires_utf8 = false;
        for parameter in parts.filter(|part| !part.is_empty()) {
            let Some((name, value)) = parameter.split_once('=') else {
                continue 'media_range;
            };
            let (name, value) = (name.trim(), value.trim());
            if name.eq_ignore_ascii_case("q") {
                quality = value
                    .parse::<f32>()
                    .ok()
                    .filter(|q| (0.0..=1.0).contains(q))
                    .unwrap_or(0.0);
            } else if name.eq_ignore_ascii_case("charset") && accepts_utf8(value) {
                requires_utf8 = true;
            } else {
                continue 'media_range;
            }
        }

        // HTML emits charset=utf-8. JSON has no media-type parameters.
        // Apply the most specific matching range, including a q=0 exclusion.
        for (exact, range_type, score) in [
            ("text/html", "text/*", &mut html),
            ("application/json", "application/*", &mut json),
        ] {
            if requires_utf8 && exact != "text/html" {
                continue;
            }
            let specificity = if range.eq_ignore_ascii_case(exact) {
                3
            } else if range.eq_ignore_ascii_case(range_type) {
                2
            } else if range == "*/*" {
                1
            } else {
                continue;
            };
            if (specificity, requires_utf8, quality) > *score {
                *score = (specificity, requires_utf8, quality);
            }
        }
    }

    match (html, json) {
        ((_, _, 0.0), (_, _, 0.0)) => Unacceptable,
        ((1, false, h), (1, false, j)) if h == j => DefaultHtml,
        ((hs, hp, h), (js, jp, j)) if (h, hs, hp) > (j, js, jp) => Html,
        _ => Json,
    }
}

pub(crate) fn oauth_protocol_path(path: &str) -> bool {
    matches!(path, "/oauth/authorize" | "/oauth/token")
}

/// Whether the browser shell owns the response for this path.
pub(crate) fn browser_path(path: &str) -> bool {
    !matches!(path, "/api" | "/internal" | "/oauth/token")
        && !path.starts_with("/api/")
        && !path.starts_with("/internal/")
}

async fn policy(mut request: Request, next: Next) -> Response {
    let lang = request_language(&request);
    let chrome = request_chrome(&request, lang);
    let representation = error_representation(request.headers());
    let json = matches!(representation, ErrorRepresentation::Json);
    let path = request.uri().path().to_owned();
    let is_head = request.method() == axum::http::Method::HEAD;
    let mut random = [0_u8; 32];
    let nonce = if getrandom::fill(&mut random).is_ok() {
        random
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    } else {
        tracing::error!("response nonce generation failed");
        String::new()
    };
    request.extensions_mut().insert(CspNonce(nonce.clone()));
    request.extensions_mut().insert(lang);
    let mut response = next.run(request).await;
    if path == "/" && response.status() == StatusCode::OK {
        response = Redirect::to(&format!("/{}/", lang.code())).into_response();
    }
    if nonce.is_empty() {
        response = StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let status = response.status();
    let form_refusal = !json
        && response
            .extensions()
            .get::<crate::RenderedFormRefusal>()
            .is_some();
    let registration_paused = !json
        && status == StatusCode::SERVICE_UNAVAILABLE
        && response
            .extensions()
            .get::<crate::register::PausedRegistration>()
            .is_some();
    if !oauth_protocol_path(&path)
        && !matches!(
            path.as_str(),
            oteryn_gameauth::locator::PATH
                | oteryn_gameauth::event_instances::PATH
                | "/internal/v1/game-auth/native-runtime-status"
                | "/internal/v1/game-auth/native-scope-assignments"
                | "/internal/v1/game-auth/native-scope-revocations"
        )
        && !registration_paused
        && (matches!(
            status.as_u16(),
            400 | 403 | 404 | 405 | 413 | 422 | 429 | 500 | 503
        ) || (status == StatusCode::UNAUTHORIZED
            && representation == ErrorRepresentation::Html
            && browser_path(&path)))
        && !form_refusal
        && !(status == StatusCode::UNPROCESSABLE_ENTITY
            && response.extensions().get::<crate::RenderedPage>().is_some())
        && !(status == StatusCode::SERVICE_UNAVAILABLE
            && !json
            && response
                .extensions()
                .get::<crate::search::SourceUnavailable>()
                .is_some())
    {
        let mut replacement = match representation {
            ErrorRepresentation::Json => {
                let error = serde_json::json!({"status": status.as_u16(), "error": message(lang, &format!("error-{}-title", status.as_u16()))});
                (status, axum::Json(error)).into_response()
            }
            ErrorRepresentation::Html | ErrorRepresentation::DefaultHtml => response
                .extensions()
                .get::<oteryn_ui::RefusalMessage>()
                .map_or_else(
                    || oteryn_ui::error(&chrome, status),
                    |message| oteryn_ui::error_with_message(&chrome, status, &message.0),
                ),
            ErrorRepresentation::Unacceptable => status.into_response(),
        };
        // Preserve protocol metadata, but discard internal content and entity headers.
        for name in [
            header::ALLOW,
            header::RETRY_AFTER,
            header::WWW_AUTHENTICATE,
            header::CONTENT_SECURITY_POLICY,
            header::REFERRER_POLICY,
        ] {
            if response.headers().contains_key(&name) {
                replacement.headers_mut().remove(&name);
                for value in response.headers().get_all(&name) {
                    replacement.headers_mut().append(&name, value.clone());
                }
            }
        }
        for name in [header::SET_COOKIE, header::CACHE_CONTROL] {
            for value in response.headers().get_all(&name) {
                replacement.headers_mut().append(&name, value.clone());
            }
        }
        response = replacement;
    }
    let csp = format!(
        "default-src 'none'; script-src 'self' 'nonce-{nonce}'; style-src 'self'; img-src 'self' data:; font-src 'self'; connect-src 'self'; form-action 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'"
    );
    let csp = if let Some(turnstile) = response.extensions().get::<crate::chrome::TurnstileCsp>() {
        turnstile.extend(&csp)
    } else {
        csp
    };
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&csp) {
        headers
            .entry(header::CONTENT_SECURITY_POLICY)
            .or_insert(value);
    }
    headers.insert(
        header::STRICT_TRANSPORT_SECURITY,
        HeaderValue::from_static(HSTS),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if crate::verify::is_verification_path(&path) {
        headers.insert(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        );
    } else {
        headers
            .entry(header::REFERRER_POLICY)
            .or_insert(HeaderValue::from_static(REFERRER));
    }
    headers.insert("permissions-policy", HeaderValue::from_static(PERMISSIONS));
    headers.insert(
        "cross-origin-opener-policy",
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        header::CONTENT_LANGUAGE,
        HeaderValue::from_static(lang.code()),
    );
    headers.append(
        header::VARY,
        HeaderValue::from_static("Accept, Accept-Language, Cookie"),
    );
    let html = headers
        .get(header::CONTENT_TYPE)
        .is_some_and(|value| value.as_bytes().starts_with(b"text/html"));
    if path.starts_with("/static/") && status.is_success() && !html {
        let cache = if hashed_name(&path) {
            "public, max-age=31536000, immutable"
        } else {
            "public, max-age=300, must-revalidate"
        };
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    } else {
        crate::chrome::ensure_no_store(headers);
    }
    if is_head {
        if let Some(length) = response.body().size_hint().exact().filter(|&size| size > 0) {
            response
                .headers_mut()
                .entry(header::CONTENT_LENGTH)
                .or_insert(HeaderValue::from(length));
        }
        *response.body_mut() = Body::empty();
    }
    response
}

fn hashed_name(path: &str) -> bool {
    path.rsplit('/').next().is_some_and(|name| {
        name.split(['.', '-'])
            .any(|part| part.len() >= 8 && part.bytes().all(|b| b.is_ascii_hexdigit()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn app() -> Result<Router, sqlx::Error> {
        let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
        Ok(crate::router(AppState { db: pool }, "../../static"))
    }
    async fn html(response: Response) -> Result<String, Box<dyn std::error::Error>> {
        Ok(String::from_utf8(
            to_bytes(response.into_body(), crate::MAX_BODY_BYTES * 2)
                .await?
                .to_vec(),
        )?)
    }

    #[tokio::test]
    async fn home_aliases_share_configured_canonicals() -> TestResult {
        let app = app()?;
        let origin = std::env::var("OTERYN_PUBLIC_ORIGIN")
            .unwrap_or_else(|_| "http://localhost:3000".into());
        let origin = origin.trim_end_matches('/');
        for lang in ["pl", "en"] {
            for suffix in ["", "/"] {
                let response = app
                    .clone()
                    .oneshot(
                        HttpRequest::get(format!("/{lang}{suffix}"))
                            .header(header::HOST, "other.example")
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(response.status(), StatusCode::OK);
                let body = html(response).await?;
                assert!(body.contains(&format!(r#"rel="canonical" href="{origin}/{lang}/""#)));
                for other in ["pl", "en"] {
                    assert!(
                        body.contains(&format!(r#"hreflang="{other}" href="{origin}/{other}/""#))
                    );
                }
                let info = oteryn_ui::text(lang, "thais-home-client-info");
                assert!(!info.is_empty() && body.contains(&info));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn shop_fallback_serves_a_complete_localized_document() -> TestResult {
        let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
        let mut registry = oteryn_ui::Registry::default();
        registry.login = true;
        let app = crate::router(AppState { db: pool.clone() }, "../../static").layer(
            middleware::from_fn_with_state(
                crate::chrome::Shell {
                    registry,
                    sessions: crate::session::SessionLayer::new(pool),
                },
                crate::chrome::middleware,
            ),
        );
        for lang in ["pl", "en"] {
            let path = format!("/static/thais/shop-{lang}.html");
            let response = app
                .clone()
                .oneshot(HttpRequest::get(&path).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_LANGUAGE], lang);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            let body = html(response).await?;
            let title = oteryn_ui::text(lang, "shop-fallback-title");
            assert!(!title.is_empty());
            assert!(body.contains(&format!("<h1>{title}</h1>")));
            assert!(body.contains("id=\"portal-header\""));
            assert!(body.contains("role=\"status\""));
            assert!(body.contains(&format!(
                "href=\"/{lang}/login\">{}</a>",
                oteryn_ui::text(lang, "shell-login")
            )));

            let response = app
                .clone()
                .oneshot(HttpRequest::head(&path).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            assert!(html(response).await?.is_empty());
        }
        Ok(())
    }

    #[tokio::test]
    async fn shop_fallback_uses_browser_preference_and_allows_explicit_switch() -> TestResult {
        let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
        let app = crate::router(AppState { db: pool.clone() }, "../../static").layer(
            middleware::from_fn_with_state(
                crate::chrome::Shell {
                    registry: oteryn_ui::Registry::default(),
                    sessions: crate::session::SessionLayer::new(pool),
                },
                crate::chrome::middleware,
            ),
        );
        for (path, lang, other) in [
            ("/static/thais/shop-en.html", "pl", "en"),
            ("/static/thais/shop-en.html?lang=en", "en", "pl"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    HttpRequest::get(path)
                        .header(header::ACCEPT_LANGUAGE, "pl")
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_LANGUAGE], lang);
            let body = html(response).await?;
            assert!(body.contains(&format!("<html lang=\"{lang}\"")));
            assert!(body.contains(&oteryn_ui::text(lang, "skip")));
            assert!(body.contains(&format!(
                "href=\"/static/thais/shop-{other}.html?lang={other}\""
            )));
        }
        Ok(())
    }
    #[tokio::test]
    async fn r7_device_keeps_contract_error() -> TestResult {
        let response = app()?
            .oneshot(HttpRequest::post("/api/v1/game-auth/device-sessions").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            html(response).await?,
            r#"{"error":"device_authorization_unavailable"}"#
        );
        Ok(())
    }

    #[tokio::test]
    async fn r7_locator_keeps_empty_body() -> TestResult {
        let response = app()?
            .oneshot(
                HttpRequest::post("/internal/v1/game-auth/native-recovery-locators")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            html(response).await?.is_empty(),
            "locator 503 must be empty"
        );
        Ok(())
    }

    #[tokio::test]
    async fn native_wire_refusals_keep_empty_bodies() -> TestResult {
        use oteryn_internal_api::guard::{Identity, VerifiedClient};

        let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
        let config = |key: &str| {
            Some(match key {
                "GAME_AUTH_NATIVE_RUNTIME_STATUS_ENABLED"
                | oteryn_gameauth::event_instances::ENABLED
                | "GAME_AUTH_NATIVE_SCOPE_ASSIGNMENT_ENABLED" => "true",
                "GAME_AUTH_NATIVE_RUNTIME_STATUS_IDENTITIES" => {
                    r#"{"node":["01934f10-7c02-7001-805b-3b1122334401/01934f10-7c02-7001-805b-3b1122334402"]}"#
                }
                "GAME_AUTH_NATIVE_SCOPE_ASSIGNMENT_IDENTITIES" => {
                    r#"{"authority":["01934f10-7c02-7001-805b-3b1122334401/01934f10-7c02-7001-805b-3b1122334402"]}"#
                }
                _ => return None,
            }.to_owned())
        };
        let disabled = app()?;
        let enabled = finish(
            oteryn_gameauth::runtime::configured_routes(pool.clone(), config)
                .merge(oteryn_gameauth::scopes::configured_routes(pool, config)),
        );

        for (path, peer) in [
            ("/internal/v1/game-auth/native-runtime-status", "node"),
            (oteryn_gameauth::event_instances::PATH, "node"),
            (
                "/internal/v1/game-auth/native-scope-assignments",
                "authority",
            ),
            (
                "/internal/v1/game-auth/native-scope-revocations",
                "authority",
            ),
        ] {
            let verified = VerifiedClient::from_verified_tls13_http11(Identity::san(peer)?);
            for accept in ["text/html", "application/json"] {
                for (router, identity, status) in [
                    (&disabled, None, StatusCode::SERVICE_UNAVAILABLE),
                    (&enabled, None, StatusCode::UNAUTHORIZED),
                    (&enabled, Some(verified.clone()), StatusCode::BAD_REQUEST),
                ] {
                    let mut request = HttpRequest::post(path)
                        .header(header::ACCEPT, accept)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from("{"))?;
                    if let Some(identity) = identity {
                        request.extensions_mut().insert(identity);
                    }
                    let response = router.clone().oneshot(request).await?;
                    assert_eq!(response.status(), status, "{path} ({accept})");
                    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
                    assert!(
                        html(response).await?.is_empty(),
                        "{path} ({accept}, {status})"
                    );
                }
            }
        }
        Ok(())
    }

    fn assert_headers(response: &Response) {
        for name in [
            "content-security-policy",
            "strict-transport-security",
            "x-content-type-options",
            "referrer-policy",
            "permissions-policy",
            "cross-origin-opener-policy",
        ] {
            assert!(response.headers().contains_key(name), "missing {name}");
        }
        let csp = response.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap_or_default();
        assert!(csp.contains("frame-ancestors 'none'"));
        assert!(csp.contains("'nonce-"));
        assert!(!csp.contains("unsafe-inline"));
    }

    #[tokio::test]
    async fn explicit_response_policy_survives_surface_rendering() -> TestResult {
        const EXPLICIT_CSP: &str =
            "default-src 'none'; frame-ancestors 'none'; font-src 'self'; img-src 'self'";
        const SCRIPT_CSP: &str = "script-src 'none'; font-src 'self'; img-src 'self'";
        let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
        let app = finish(Router::new().route(
            "/en/{status}",
            get(|Path(status): Path<u16>| async move {
                let mut response = (
                    StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST),
                    [
                        (header::CONTENT_SECURITY_POLICY, EXPLICIT_CSP),
                        (header::REFERRER_POLICY, "no-referrer"),
                    ],
                    axum::response::Html("<html><body><main>Policy test</main></body></html>"),
                )
                    .into_response();
                response.headers_mut().append(
                    header::CONTENT_SECURITY_POLICY,
                    HeaderValue::from_static(SCRIPT_CSP),
                );
                response
            }),
        ))
        .layer(axum::middleware::from_fn_with_state(
            crate::chrome::Shell {
                registry: oteryn_ui::Registry::default(),
                sessions: crate::session::SessionLayer::new(pool),
            },
            crate::chrome::middleware,
        ));
        for status in [StatusCode::OK, StatusCode::NOT_FOUND] {
            let response = app
                .clone()
                .oneshot(
                    HttpRequest::get(format!("/en/{}", status.as_u16()))
                        .header(header::ACCEPT, "text/html")
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), status);
            assert_eq!(
                response
                    .headers()
                    .get_all(header::CONTENT_SECURITY_POLICY)
                    .iter()
                    .collect::<Vec<_>>(),
                [EXPLICIT_CSP, SCRIPT_CSP]
            );
            assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
        }
        Ok(())
    }

    #[tokio::test]
    async fn html_json_static_have_policy_and_types() -> TestResult {
        for (uri, accept, status, content_type) in [
            ("/en/", "text/html", StatusCode::OK, "text/html"),
            (
                "/missing",
                "application/json",
                StatusCode::NOT_FOUND,
                "application/json",
            ),
            ("/static/css/surface.css", "*/*", StatusCode::OK, "text/css"),
            (
                "/static/missing",
                "application/json",
                StatusCode::NOT_FOUND,
                "application/json",
            ),
        ] {
            let response = app()?
                .oneshot(
                    HttpRequest::get(uri)
                        .header(header::ACCEPT, accept)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), status);
            assert_headers(&response);
            assert!(
                response.headers()[header::CONTENT_TYPE]
                    .to_str()?
                    .starts_with(content_type)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn console_fallback_uses_its_explicit_language() -> TestResult {
        let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
        let app = app()?.layer(axum::middleware::from_fn_with_state(
            crate::chrome::Shell {
                registry: oteryn_ui::Registry::default(),
                sessions: crate::session::SessionLayer::new(pool),
            },
            crate::chrome::middleware,
        ));
        for (path, lang, title) in [
            ("/console/missing?lang=en", "en", "Page not found"),
            ("/console/missing?lang=pl", "pl", "Nie znaleziono strony"),
            (
                "/console/missing?lang=invalid",
                "pl",
                "Nie znaleziono strony",
            ),
            ("/other?lang=en", "pl", "Nie znaleziono strony"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    HttpRequest::get(path)
                        .header(header::ACCEPT, "text/html")
                        .header(header::COOKIE, "portal_language=pl")
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
            assert_eq!(response.headers()[header::CONTENT_LANGUAGE], lang, "{path}");
            let body = html(response).await?;
            assert!(body.contains(&format!(r#"<html lang="{lang}""#)), "{path}");
            assert!(body.contains(title), "{path}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn head_refusal_keeps_the_get_length_without_a_body() -> TestResult {
        let app = finish(Router::new().route("/failure", get(|| async { StatusCode::FORBIDDEN })));
        let get = app
            .clone()
            .oneshot(HttpRequest::get("/failure").body(Body::empty())?)
            .await?;
        let get = to_bytes(get.into_body(), 128 * 1024).await?;
        let head = app
            .oneshot(HttpRequest::head("/failure").body(Body::empty())?)
            .await?;
        assert_eq!(head.status(), StatusCode::FORBIDDEN);
        assert!(!get.is_empty());
        assert_eq!(
            head.headers()[header::CONTENT_LENGTH],
            HeaderValue::from(get.len())
        );
        assert!(to_bytes(head.into_body(), 128 * 1024).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn rendered_form_refusal_keeps_status_and_retry_for_html_only() -> TestResult {
        #[derive(askama::Template)]
        #[template(source = "<a href='/en/mfa'>Retry verification</a>", ext = "html")]
        struct Retry;

        let app = finish(
            Router::new()
                .route(
                    "/en/bad",
                    axum::routing::post(|| async {
                        crate::render_form_refusal(StatusCode::BAD_REQUEST, &Retry)
                    }),
                )
                .route(
                    "/en/forbidden",
                    axum::routing::post(|| async {
                        crate::render_form_refusal(StatusCode::FORBIDDEN, &Retry)
                    }),
                ),
        );
        for (uri, expected) in [
            ("/en/bad", StatusCode::BAD_REQUEST),
            ("/en/forbidden", StatusCode::FORBIDDEN),
        ] {
            for (accept, retry) in [("text/html", true), ("application/json", false)] {
                let response = app
                    .clone()
                    .oneshot(
                        HttpRequest::post(uri)
                            .header(header::ACCEPT, accept)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(response.status(), expected);
                assert_headers(&response);
                assert!(
                    response.headers()[header::CONTENT_TYPE]
                        .to_str()?
                        .starts_with(accept)
                );
                assert_eq!(html(response).await?.contains("Retry verification"), retry);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn localized_layout_is_semantic_and_has_no_inline_scripts() -> TestResult {
        let response = app()?
            .oneshot(HttpRequest::get("/en/").body(Body::empty())?)
            .await?;
        let body = html(response).await?;
        for expected in [
            "<html lang=\"en\" data-theme=\"dark\">",
            "<header ",
            "<nav ",
            "<main ",
            "<footer ",
            "href=\"#main\"",
            "<h1 id=\"hero-title\">Home</h1>",
            "<h2>News</h2>",
            "href=\"/pl/\"",
        ] {
            assert!(body.contains(expected), "missing {expected}");
        }
        assert_eq!(body.matches("<script").count(), 2);
        assert!(body.contains("src=\"/static/thais/home.js\""));
        assert!(body.contains("src=\"/static/status/status.js\""));
        assert!(!body.contains("style="));
        Ok(())
    }

    #[tokio::test]
    async fn legacy_start_resolves_to_a_localized_guide() -> TestResult {
        let app = app()?;
        let response = app
            .clone()
            .oneshot(HttpRequest::get("/getting-started").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(response.headers()[header::LOCATION], "/pl/start");
        for lang in ["pl", "en"] {
            let response = app
                .clone()
                .oneshot(HttpRequest::get(format!("/{lang}/start")).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_LANGUAGE], lang);
            assert!(html(response).await?.contains("id=\"jak-zaczac\""));
        }
        let response = app
            .oneshot(HttpRequest::get("/de/start").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        Ok(())
    }

    #[tokio::test]
    async fn console_fallback_uses_explicit_locale_in_chrome_and_response_headers() -> TestResult {
        let app = app()?;
        for (path, lang, title) in [
            ("/console/missing?lang=en", "en", "Page not found"),
            ("/console/missing?lang=pl", "pl", "Nie znaleziono strony"),
            (
                "/console/missing?lang=invalid",
                "pl",
                "Nie znaleziono strony",
            ),
            ("/other?lang=en", "pl", "Nie znaleziono strony"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    HttpRequest::get(path)
                        .header(header::ACCEPT, "text/html")
                        .header(header::ACCEPT_LANGUAGE, "pl")
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert_eq!(response.headers()[header::CONTENT_LANGUAGE], lang);
            let body = html(response).await?;
            assert!(body.contains(&format!("<html lang=\"{lang}\"")), "{path}");
            assert!(body.contains(title), "{path}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn head_refusal_keeps_content_length_without_a_body() -> TestResult {
        let path = "/static/t31-missing.css";
        let app = app()?;
        let get = app
            .clone()
            .oneshot(HttpRequest::get(path).body(Body::empty())?)
            .await?;
        let head = app
            .oneshot(HttpRequest::head(path).body(Body::empty())?)
            .await?;
        assert_eq!(get.status(), StatusCode::NOT_FOUND);
        assert_eq!(head.status(), get.status());
        let length = html(get).await?.len();
        assert!(length > 0);
        assert_eq!(head.headers()[header::CONTENT_LENGTH], length.to_string());
        assert!(html(head).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn errors_hide_details_and_keep_protocol_headers() -> TestResult {
        let failures = Router::new()
            .route(
                "/failure",
                get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "private database detail") }),
            )
            .route(
                "/unavailable",
                get(|| async {
                    let mut headers = HeaderMap::new();
                    headers.append(
                        header::CACHE_CONTROL,
                        HeaderValue::from_static("private, no-store"),
                    );
                    headers.append(header::CACHE_CONTROL, HeaderValue::from_static("max-age=0"));
                    (StatusCode::SERVICE_UNAVAILABLE, headers, "private failure")
                }),
            )
            .route(
                "/limited",
                get(|| async {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [(header::RETRY_AFTER, "30")],
                        "private limiter detail",
                    )
                }),
            );
        let failures = finish(failures);
        for (uri, status, title) in [
            ("/missing", StatusCode::NOT_FOUND, "Page not found"),
            (
                "/unavailable",
                StatusCode::SERVICE_UNAVAILABLE,
                "Temporarily unavailable",
            ),
            (
                "/failure",
                StatusCode::INTERNAL_SERVER_ERROR,
                "Something went wrong",
            ),
            (
                "/limited",
                StatusCode::TOO_MANY_REQUESTS,
                "Too many requests",
            ),
        ] {
            for accept in ["text/html", "application/json"] {
                let response = failures
                    .clone()
                    .oneshot(
                        HttpRequest::get(uri)
                            .header(header::ACCEPT, accept)
                            .header(header::ACCEPT_LANGUAGE, "en")
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(response.status(), status);
                assert_headers(&response);
                if status == StatusCode::TOO_MANY_REQUESTS {
                    assert_eq!(response.headers()[header::RETRY_AFTER], "30");
                }
                if status == StatusCode::SERVICE_UNAVAILABLE {
                    assert_eq!(
                        response
                            .headers()
                            .get_all(header::CACHE_CONTROL)
                            .iter()
                            .collect::<Vec<_>>(),
                        ["private, no-store", "max-age=0"],
                    );
                }
                let body = html(response).await?;
                assert!(body.contains(title));
                for detail in [
                    "private database detail",
                    "private failure",
                    "private limiter detail",
                ] {
                    assert!(!body.contains(detail));
                }
                if accept == "text/html" {
                    assert!(body.contains("<main "));
                } else {
                    let value: serde_json::Value = serde_json::from_str(&body)?;
                    assert_eq!(value["status"], status.as_u16());
                }
            }
        }
        let response = app()?
            .oneshot(HttpRequest::post("/en/").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert!(response.headers().contains_key(header::ALLOW));
        assert!(html(response).await?.contains("Method not allowed"));
        let response = app()?
            .oneshot(
                HttpRequest::post("/en/")
                    .header(header::CONTENT_LENGTH, crate::MAX_BODY_BYTES + 1)
                    .body(Body::from(vec![0; crate::MAX_BODY_BYTES + 1]))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(html(response).await?.contains("Request too large"));
        Ok(())
    }

    #[tokio::test]
    async fn language_cookie_header_fallback_and_switch() -> TestResult {
        for (cookie, accept, expected) in [
            ("portal_language=en", "pl", "/en/"),
            ("portal_language=pl", "en", "/pl/"),
            ("portal_language=de", "en-GB;q=0.9,pl;q=0.4", "/en/"),
            ("", "de,fr", "/pl/"),
            ("", "en;q=0,pl;q=0.5", "/pl/"),
            ("", "en;q=bad", "/pl/"),
        ] {
            let response = app()?
                .oneshot(
                    HttpRequest::get("/")
                        .header(header::COOKIE, cookie)
                        .header(header::ACCEPT_LANGUAGE, accept)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            assert_eq!(response.headers()[header::LOCATION], expected);
        }
        let response = app()?
            .oneshot(HttpRequest::get("/language/en").body(Body::empty())?)
            .await?;
        assert_eq!(response.headers()[header::LOCATION], "/en/");
        assert!(
            response.headers()[header::SET_COOKIE]
                .to_str()?
                .contains("portal_language=en;")
        );
        let response = app()?
            .oneshot(HttpRequest::get("/language/de").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!response.headers().contains_key(header::SET_COOKIE));
        assert!(html(response).await?.contains("Nieprawidłowe żądanie"));
        Ok(())
    }

    #[tokio::test]
    async fn nonces_are_unique_and_available_to_handlers() -> TestResult {
        let app = finish(Router::new().route(
            "/nonce",
            get(|axum::Extension(nonce): axum::Extension<CspNonce>| async move { nonce.0 }),
        ));
        let mut previous = String::new();
        for _ in 0..2 {
            let response = app
                .clone()
                .oneshot(HttpRequest::get("/nonce").body(Body::empty())?)
                .await?;
            let csp = response.headers()[header::CONTENT_SECURITY_POLICY]
                .to_str()?
                .to_owned();
            let nonce = html(response).await?;
            assert_eq!(nonce.len(), 64);
            assert!(csp.contains(&format!("'nonce-{nonce}'")));
            assert_ne!(previous, nonce);
            previous = nonce;
        }
        Ok(())
    }

    #[tokio::test]
    async fn static_caching_head_and_local_transport() -> TestResult {
        let dir = std::env::temp_dir().join(format!("portal-static-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("app.0123456789abcdef.js"), "'use strict';")?;
        let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
        let app = router_with_options(
            AppState { db: pool },
            dir.to_str().ok_or("invalid path")?,
            WebOptions { hsts: false },
        );
        let response = app
            .oneshot(HttpRequest::head("/static/app.0123456789abcdef.js").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        assert!(
            !response
                .headers()
                .contains_key(header::STRICT_TRANSPORT_SECURITY)
        );
        assert!(html(response).await?.is_empty());
        std::fs::remove_dir_all(dir)?;
        let response = self::app()?
            .oneshot(HttpRequest::get("/static/css/surface.css").body(Body::empty())?)
            .await?;
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "public, max-age=300, must-revalidate"
        );
        assert!(!hashed_name("/static/plain.css"));
        Ok(())
    }

    #[tokio::test]
    async fn readiness_uses_real_postgres_when_configured() -> TestResult {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED database readiness test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(());
        };
        let pool = oteryn_db::lazy_pool(&url)?;
        let response = crate::router(AppState { db: pool.clone() }, "../../static")
            .oneshot(HttpRequest::get("/readyz").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_headers(&response);
        pool.close().await;
        Ok(())
    }
}
