//! Read the existing browser session for presentation without adding a CSRF gate.
use crate::session::SessionLayer;
use axum::{
    body::Body,
    extract::{Request, State},
    http::header,
    middleware::Next,
    response::{IntoResponse, Response},
};
use oteryn_ui::Registry;

/// Startup state: enabled navigation and the existing browser-session configuration.
#[derive(Clone, Debug)]
pub struct Shell {
    pub registry: Registry,
    pub sessions: SessionLayer,
}
pub type StaffAccess = std::sync::Arc<
    dyn Fn(sqlx::types::Uuid) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct StaffDashboard {
    pub url: String,
    pub allows: StaffAccess,
}

impl std::fmt::Debug for StaffDashboard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaffDashboard").finish_non_exhaustive()
    }
}

impl StaffDashboard {
    fn link(&self, headers: &axum::http::HeaderMap) -> String {
        let same_host = self
            .url
            .strip_prefix("https://")
            .and_then(|url| url.strip_suffix("/admin"))
            .and_then(crate::staff_host::canonical_authority)
            .is_some_and(|host| crate::staff_host::matches(headers, &host));
        if same_host {
            "/admin".to_owned()
        } else {
            self.url.clone()
        }
    }
}

pub type OwnerAccess = std::sync::Arc<
    dyn for<'a> Fn(
            sqlx::types::Uuid,
            &'a axum::http::HeaderMap,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct OwnerLink {
    pub route: &'static str,
    pub allows: OwnerAccess,
}

impl std::fmt::Debug for OwnerLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnerLink")
            .field("route", &self.route)
            .finish_non_exhaustive()
    }
}

/// CSP for portal HTML that only loads same-origin scripts and styles.
pub const PORTAL_CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; font-src 'self'; img-src 'self' data:; connect-src 'self'; form-action 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";

/// Marks a rendered form that includes the Turnstile widget.
#[derive(Clone, Debug)]
pub struct TurnstileCsp(String);

#[derive(Clone, Debug)]
pub struct AlternateUrl(pub String);

/// Omit a section when the page's validated selection cannot link to it.
#[derive(Clone, Copy, Debug)]
pub struct HiddenNavigationSection(pub &'static str);

impl AlternateUrl {
    /// The route and query come from the handler that validated the request.
    pub fn localized(lang: &str, route: &str, query: &str) -> Self {
        let other = if lang == "pl" { "en" } else { "pl" };
        Self(format!("/{other}{route}{query}"))
    }
}

/// Encode validated query fields for a link. Templates escape the resulting URL as HTML.
pub fn query_suffix(filters: impl serde::Serialize) -> String {
    match serde_urlencoded::to_string(filters) {
        Ok(query) if !query.is_empty() => format!("?{query}"),
        _ => String::new(),
    }
}

/// The browser composition has a passkey sign-in page for this request's host.
#[derive(Clone, Copy, Debug)]
pub struct PasskeySignInAvailable;

impl TurnstileCsp {
    pub fn mark(response: &mut Response, widget: &oteryn_identity::abuse::turnstile::Widget) {
        if !widget.site_key.is_empty() {
            response.extensions_mut().insert(Self(widget.nonce.clone()));
        }
    }

    pub fn extend(&self, policy: &str) -> String {
        const ORIGIN: &str = "https://challenges.cloudflare.com";
        let mut directives = Vec::new();
        let mut script = false;
        for directive in policy.split("; ") {
            if directive.starts_with("script-src ") {
                script = true;
                directives.push(format!("{directive} {ORIGIN}"));
            } else if directive.starts_with("connect-src ") {
                directives.push(format!("{directive} {ORIGIN}"));
            } else {
                directives.push(directive.to_owned());
            }
        }
        if !script {
            let mut directive = format!("script-src 'self' {ORIGIN}");
            if !self.0.is_empty() {
                directive.push_str(&format!(" 'nonce-{}'", self.0));
            }
            directives.push(directive);
            directives.push(format!("connect-src 'self' {ORIGIN}"));
            directives.push(format!("frame-src {ORIGIN} 'self'"));
        } else {
            directives.push(format!("frame-src {ORIGIN}"));
        }
        directives.join("; ")
    }
}

/// An anonymous sign-in gate held until a router dispatched through an outer
/// fallback service matches the request. An unmatched request drops it.
#[derive(Clone, Debug)]
pub struct DeferredGate(std::sync::Arc<std::sync::Mutex<Option<Response>>>);

impl DeferredGate {
    /// Answer a matched request with its pending gate, if any.
    pub fn take(request: &Request) -> Option<Response> {
        let gate = request.extensions().get::<Self>()?;
        let mut response = gate.0.lock().ok()?.take()?;
        response.extensions_mut().insert(GateAnswer);
        Some(response)
    }
}

/// Marks a response produced by a deferred gate, which the shell returns as is.
#[derive(Clone, Copy)]
struct GateAnswer;

/// A report destination validated against the mounted public sign-in surface.
#[derive(Clone, Debug)]
pub struct ReportReturn(String);

impl ReportReturn {
    fn parse(target: &str, chrome: &oteryn_ui::Chrome) -> Option<Self> {
        let section = oteryn_identity::login::report_return_section(target)?;
        (chrome.login_mounted && chrome.entries.iter().any(|entry| entry.section == section))
            .then(|| Self(target.to_owned()))
    }

    fn from_query(query: &str, chrome: &oteryn_ui::Chrome) -> Option<Self> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Query {
            report: String,
        }
        let query: Query = serde_urlencoded::from_str(query).ok()?;
        Self::parse(&query.report, chrome)
    }

    pub fn path(&self) -> &str {
        &self.0
    }

    pub fn query(&self) -> String {
        use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
        format!(
            "?report={}",
            utf8_percent_encode(self.path(), NON_ALPHANUMERIC)
        )
    }
}

fn anonymous_gate(
    shell: &Shell,
    request: &Request,
    local: &str,
    lang: &'static str,
    path: &str,
    customize: &impl Fn(&mut oteryn_ui::Chrome),
) -> Option<Response> {
    if local == "account/privacy/export" && crate::session::cookie_id(request.headers()).is_err() {
        return Some(axum::http::StatusCode::BAD_REQUEST.into_response());
    }
    if !shell.registry.login {
        // Without a mounted sign-in page there is nowhere to redirect.
        let status = axum::http::StatusCode::UNAUTHORIZED;
        let mut response = if explicitly_accepts_browser_html(request) {
            let mut chrome = shell
                .registry
                .chrome(lang, path, oteryn_ui::Account::Anonymous);
            customize(&mut chrome);
            oteryn_ui::error(&chrome, status)
        } else {
            status.into_response()
        };
        ensure_no_store(response.headers_mut());
        return Some(response);
    }
    let login = format!("/{lang}/login");
    if oteryn_identity::login::report_return_section(path).is_some() {
        let chrome = shell
            .registry
            .chrome(lang, path, oteryn_ui::Account::Anonymous);
        let target = ReportReturn::parse(request.uri().path_and_query()?.as_str(), &chrome)?;
        let mut response =
            axum::response::Redirect::to(&format!("{login}{}", target.query())).into_response();
        ensure_no_store(response.headers_mut());
        return Some(response);
    }
    Some(axum::response::Redirect::to(&login).into_response())
}

/// Install as the outermost application middleware so every module can extract Chrome.
/// Session validation and mutation authorization remain in their existing route layers.
pub async fn middleware(State(shell): State<Shell>, request: Request, next: Next) -> Response {
    with_chrome(shell, request, next, None, |_| {}).await
}

/// Customize the rendered navigation before any handler extracts the shared shell.
///
/// A HEAD request is answered from the GET representation the shell would
/// produce, so its metadata (including `Content-Length`) matches GET; the
/// inner layers see GET and only this outer layer drops the body.
pub async fn with_chrome(
    shell: Shell,
    mut request: Request,
    next: Next,
    language: Option<crate::surface::Language>,
    customize: impl Fn(&mut oteryn_ui::Chrome),
) -> Response {
    let head = head_as_get(&mut request);
    let response = render_with_chrome(shell, request, next, language, customize).await;
    if head {
        finish_head(response)
    } else {
        response
    }
}

/// Render a HEAD request on a browser path as GET so that every document
/// decorator sees the GET representation. API, internal and token routes
/// keep their own HEAD handling. Returns whether the request was converted;
/// such a caller passes its final response through [`finish_head`].
pub fn head_as_get(request: &mut Request) -> bool {
    let head = request.method() == axum::http::Method::HEAD
        && crate::surface::browser_path(request.uri().path());
    if head {
        *request.method_mut() = axum::http::Method::GET;
    }
    head
}

/// Answer HEAD with the metadata of the finished GET response and no body.
pub fn finish_head(mut response: Response) -> Response {
    use axum::body::HttpBody;
    if let Some(length) = response.body().size_hint().exact() {
        response
            .headers_mut()
            .entry(header::CONTENT_LENGTH)
            .or_insert(axum::http::HeaderValue::from(length));
    }
    *response.body_mut() = Body::empty();
    response
}

/// Wrap a response in the browser shell without HEAD handling; a caller that
/// decorates the document further uses [`head_as_get`] and [`finish_head`].
pub async fn render_with_chrome(
    shell: Shell,
    mut request: Request,
    next: Next,
    language: Option<crate::surface::Language>,
    customize: impl Fn(&mut oteryn_ui::Chrome),
) -> Response {
    let path = request.uri().path();
    let shop = crate::surface::shop_path_language(path).is_some();
    // ServeDir keeps file bytes intact. Localized shop fallback pages are
    // rendered dynamically under /static and still need the browser shell.
    if path.starts_with("/static/") && !shop {
        return next.run(request).await;
    }
    let lang = if shop {
        crate::surface::request_language(&request)
    } else {
        language
            .or_else(|| crate::surface::path_language(path))
            .or_else(|| crate::surface::console_language(request.uri()))
            .unwrap_or_else(|| crate::surface::negotiate(request.headers()))
    }
    .code();
    let (account, account_id) = if request.method() == axum::http::Method::POST
        && request.uri().path() == "/admin/media"
    {
        // The upload preflight bounds its session lookup after origin verification.
        (oteryn_ui::Account::Anonymous, None)
    } else if let Some(deadline) = request
        .extensions()
        .get::<crate::BoundedBrowserRead>()
        .copied()
    {
        match crate::session::bounded_chrome_account(&shell.sessions, &mut request, deadline).await
        {
            Ok(account) => account,
            Err(_) => {
                let status = axum::http::StatusCode::SERVICE_UNAVAILABLE;
                let mut response = if explicitly_accepts_browser_html(&request) {
                    let mut chrome = shell.registry.chrome(
                        lang,
                        request.uri().path(),
                        oteryn_ui::Account::Anonymous,
                    );
                    customize(&mut chrome);
                    oteryn_ui::error(&chrome, status)
                } else {
                    status.into_response()
                };
                ensure_no_store(response.headers_mut());
                return response;
            }
        }
    } else {
        crate::session::chrome_account(&shell.sessions, &mut request).await
    };
    let path = request.uri().path().to_owned();
    let local = path
        .strip_prefix("/pl/")
        .or_else(|| path.strip_prefix("/en/"))
        .unwrap_or(path.trim_start_matches('/'));
    let anonymous_read = matches!(
        *request.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    ) && matches!(account, oteryn_ui::Account::Anonymous);
    // Ticket handlers reject a missing session themselves, so unmounted routes
    // and invalid path inputs keep their own responses.
    let ticket_read =
        anonymous_read && (local == "support/tickets" || local.starts_with("support/tickets/"));
    let passkey_sign_in = request
        .extensions()
        .get::<PasskeySignInAvailable>()
        .is_some();
    // The Atlas viewer can omit this optional layer when there is no session.
    if anonymous_read
        && local == "atlas/places"
        && request
            .headers()
            .get("x-oteryn-atlas-layer")
            .is_some_and(|value| value == "hunting-places")
    {
        return (
            axum::http::StatusCode::NO_CONTENT,
            [(header::CACHE_CONTROL, "private, no-store")],
        )
            .into_response();
    }
    // Let the router answer unmounted paths, including disabled features. A
    // route dispatched through an outer fallback service has no match here, so
    // its gate waits until the inner router matches it. The Places page
    // redirects guests itself, so a disabled page keeps its 503.
    let gate = if anonymous_read
        // The passkey page doubles as the anonymous passkey sign-in ceremony.
        && local != "account/passkeys"
        && (local == "account"
            || local.starts_with("account/")
            || local.starts_with("panel/")
            || local.starts_with("support/reports")
            || local == "pass")
    {
        anonymous_gate(&shell, &request, local, lang, &path, &customize)
    } else {
        None
    };
    if let Some(gate) = gate {
        if request
            .extensions()
            .get::<axum::extract::MatchedPath>()
            .is_some()
        {
            return gate;
        }
        let slot = DeferredGate(std::sync::Arc::new(std::sync::Mutex::new(Some(gate))));
        request.extensions_mut().insert(slot);
    }
    let location = request
        .uri()
        .path_and_query()
        .map_or(path.as_str(), |value| value.as_str())
        .to_owned();
    let mut chrome = shell.registry.chrome(lang, &location, account);
    if let Some(account_id) = account_id
        && let Some(dashboard) = request.extensions().get::<StaffDashboard>()
        && (dashboard.allows)(account_id).await
    {
        chrome.staff_dashboard = Some(dashboard.link(request.headers()));
    }
    let deadline = request
        .extensions()
        .get::<crate::BoundedBrowserRead>()
        .copied();
    if let (Some(id), Some(links)) = (account_id, request.extensions().get::<Vec<OwnerLink>>()) {
        for rule in links {
            let url = format!("/{lang}/{}", rule.route);
            let Some(index) = chrome
                .player_navigation
                .iter()
                .position(|link| link.url.split('?').next() == Some(url.as_str()))
            else {
                continue;
            };
            let allowed = (rule.allows)(id, request.headers());
            let allowed = match deadline {
                Some(deadline) => tokio::time::timeout_at(deadline.0, allowed)
                    .await
                    .unwrap_or(false),
                None => allowed.await,
            };
            if !allowed {
                chrome.player_navigation.remove(index);
            }
        }
    }
    customize(&mut chrome);
    if matches!(
        local,
        "login"
            | "mfa/login"
            | "mfa/challenge"
            | "account/passkeys"
            | "account/passkeys/authenticate/finish"
    ) && let Some(target) = request
        .uri()
        .query()
        .and_then(|query| ReportReturn::from_query(query, &chrome))
    {
        chrome.alternate_url = format!("/{}/{local}{}", chrome.alternate_lang, target.query());
        request.extensions_mut().insert(target);
    }
    request.extensions_mut().insert(chrome.clone());
    let browser = explicitly_accepts_browser_html(&request);
    let oauth_protocol = crate::surface::oauth_protocol_path(request.uri().path());
    let mut response = next.run(request).await;
    if response.extensions().get::<GateAnswer>().is_some() {
        return response;
    }
    let ticket_refusal = ticket_read && response.status() == axum::http::StatusCode::FORBIDDEN;
    if ticket_refusal {
        let sign_in = if shell.registry.login {
            Some("login")
        } else {
            passkey_sign_in.then_some("account/passkeys")
        };
        if let Some(sign_in) = sign_in {
            let mut redirect =
                axum::response::Redirect::to(&format!("/{lang}/{sign_in}")).into_response();
            ensure_no_store(redirect.headers_mut());
            return redirect;
        }
    }
    // Range offsets describe the original representation.
    if response.status() == axum::http::StatusCode::PARTIAL_CONTENT
        || response.headers().contains_key(header::CONTENT_RANGE)
    {
        return response;
    }
    let refusal = response.status().is_client_error() || response.status().is_server_error();
    if refusal {
        ensure_no_store(response.headers_mut());
    }
    let ticket_conflict = response.extensions().get::<TicketConflict>();
    if refusal && !oauth_protocol && (browser || ticket_conflict.is_some()) {
        let html = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/html"));
        if !html || ticket_conflict.is_some() {
            if let Some(alternate) = response.extensions().get::<AlternateUrl>() {
                chrome.alternate_url.clone_from(&alternate.0);
            }
            let status = response.status();
            let mut replacement = match (status, ticket_conflict) {
                (
                    axum::http::StatusCode::CONFLICT,
                    Some(TicketConflict::StaleVersion { recovery_path }),
                ) => oteryn_ui::ticket_conflict(&chrome, Some(recovery_path)),
                (axum::http::StatusCode::CONFLICT, Some(TicketConflict::State)) => {
                    oteryn_ui::ticket_conflict(&chrome, None)
                }
                (axum::http::StatusCode::CONFLICT, Some(TicketConflict::Moderation)) => {
                    oteryn_ui::moderation_conflict(&chrome)
                }
                (axum::http::StatusCode::FORBIDDEN, None) if ticket_refusal => {
                    oteryn_ui::error_with_message(
                        &chrome,
                        status,
                        &chrome.text("error-403-ticket-sign-in-unavailable"),
                    )
                }
                _ => response
                    .extensions()
                    .get::<oteryn_ui::RefusalMessage>()
                    .map_or_else(
                        || oteryn_ui::error(&chrome, status),
                        |message| oteryn_ui::error_with_message(&chrome, status, &message.0),
                    ),
            };
            for name in [
                header::ALLOW,
                header::RETRY_AFTER,
                header::WWW_AUTHENTICATE,
                header::CONTENT_SECURITY_POLICY,
                header::STRICT_TRANSPORT_SECURITY,
                header::X_CONTENT_TYPE_OPTIONS,
                header::REFERRER_POLICY,
                header::CONTENT_LANGUAGE,
                header::VARY,
                axum::http::HeaderName::from_static("permissions-policy"),
                axum::http::HeaderName::from_static("x-robots-tag"),
            ] {
                for value in response.headers().get_all(&name) {
                    replacement
                        .headers_mut()
                        .append(name.clone(), value.clone());
                }
            }
            for name in [header::SET_COOKIE, header::CACHE_CONTROL, header::PRAGMA] {
                for value in response.headers().get_all(&name) {
                    replacement.headers_mut().append(&name, value.clone());
                }
            }
            for (name, value) in [
                ("content-security-policy", PORTAL_CONTENT_SECURITY_POLICY),
                (
                    "strict-transport-security",
                    "max-age=63072000; includeSubDomains",
                ),
                ("x-content-type-options", "nosniff"),
                ("referrer-policy", "strict-origin-when-cross-origin"),
                (
                    "permissions-policy",
                    "camera=(), microphone=(), geolocation=()",
                ),
            ] {
                replacement
                    .headers_mut()
                    .entry(axum::http::HeaderName::from_static(name))
                    .or_insert(axum::http::HeaderValue::from_static(value));
            }
            replacement
                .headers_mut()
                .entry(header::CONTENT_LANGUAGE)
                .or_insert(axum::http::HeaderValue::from_static(lang));
            response = replacement;
        }
    }
    let mut response =
        wrap_document(response, &shell.registry, &location, &chrome, customize).await;
    if response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/html"))
    {
        let headers = response.headers_mut();
        let policies: Vec<_> = headers
            .get_all(header::CONTENT_SECURITY_POLICY)
            .iter()
            .map(|value| {
                value
                    .to_str()
                    .ok()
                    .and_then(|policy| {
                        let updated = policy
                            .split(',')
                            .map(shell_asset_policy)
                            .collect::<Vec<_>>()
                            .join(",");
                        updated.parse().ok()
                    })
                    .unwrap_or_else(|| value.clone())
            })
            .collect();
        headers.remove(header::CONTENT_SECURITY_POLICY);
        for policy in policies {
            headers.append(header::CONTENT_SECURITY_POLICY, policy);
        }
    }
    response
}

/// Whether this request expects the shared browser document.
pub fn accepts_html(request: &Request) -> bool {
    request.method() == axum::http::Method::GET && explicitly_accepts_browser_html(request)
}

fn explicitly_accepts_browser_html(request: &Request) -> bool {
    crate::surface::browser_path(request.uri().path())
        && crate::surface::error_representation(request.headers())
            == crate::surface::ErrorRepresentation::Html
}

// The shell requires only local fonts and images. Preserve every existing explicit
// directive, including stricter image policies, and never permit scripts or inline styles.
fn shell_asset_policy(policy: &str) -> String {
    let mut result = policy.to_owned();
    for name in ["font-src", "img-src"] {
        if !policy
            .split(';')
            .any(|value| value.trim_start().starts_with(&format!("{name} ")))
        {
            result.push_str(&format!("; {name} 'self'"));
        }
    }
    result
}

/// Largest module document the shell adapter buffers; larger bodies pass through unchanged.
const WRAP_LIMIT: usize = 4 * 1024 * 1024;
const STATUS_NOTICE_SCRIPT: &str = r#"<script src="/static/status/status.js" defer></script>"#;

fn permits_status_notices(policy: &str) -> bool {
    fn sources<'a>(
        policy: &'a str,
        fallback: &[&str],
    ) -> Option<std::str::SplitAsciiWhitespace<'a>> {
        fallback.iter().find_map(|name| {
            policy.split(';').find_map(|directive| {
                let mut tokens = directive.split_ascii_whitespace();
                tokens.next()?.eq_ignore_ascii_case(name).then_some(tokens)
            })
        })
    }

    policy.split(',').all(|policy| {
        let script = sources(policy, &["script-src-elem", "script-src", "default-src"]);
        let connect = sources(policy, &["connect-src", "default-src"]);
        script.is_none_or(|mut sources| {
            !sources
                .clone()
                .any(|source| source.eq_ignore_ascii_case("'strict-dynamic'"))
                && sources.any(|source| source.eq_ignore_ascii_case("'self'"))
        }) && connect
            .is_none_or(|mut sources| sources.any(|source| source.eq_ignore_ascii_case("'self'")))
    })
}

#[derive(askama::Template)]
#[template(
    source = r#"<section class="op-panel" aria-label="{{ oteryn_ui::text(lang, "staff-help-title") }}">
<details class="op-disclosure" data-staff-help>
<summary>{{ oteryn_ui::text(lang, "staff-help-title") }}</summary>
<p>{{ oteryn_ui::text(lang, topic) }}</p>
{% if let Some(origin) = origin %}
<p>{{ oteryn_ui::text(lang, "staff-help-privacy") }}</p>
<a rel="noreferrer" href="{{ origin }}/{{ lang }}/support/tickets/create?entry=bug">{{ oteryn_ui::text(lang, "staff-help-report") }}</a>
{% endif %}</details></section>"#,
    ext = "html"
)]
struct StaffHelp<'a> {
    lang: &'a str,
    topic: &'static str,
    origin: Option<String>,
}

fn staff_topic(location: &str) -> Option<&'static str> {
    let path = location.split('?').next()?;
    let mut parts = path
        .trim_start_matches('/')
        .split('/')
        .filter(|part| !matches!(*part, "pl" | "en"));
    if !matches!(parts.next(), Some("admin" | "console")) || path.contains("/preview/") {
        return None;
    }
    Some(match parts.next() {
        Some("announcements" | "news" | "pages" | "events") => "staff-help-editor",
        Some("forum") => "staff-help-forum",
        Some("roles" | "access" | "invitations") => "staff-help-access",
        Some("support" | "tickets") => "staff-help-case",
        _ => "staff-help-default",
    })
}

/// Give a module page that renders its own HTML document the shared header, footer and theme.
/// Pages already built on the shared layout, non-HTML, encoded and oversized bodies pass through.
async fn wrap_document(
    response: Response,
    registry: &Registry,
    path: &str,
    chrome: &oteryn_ui::Chrome,
    customize: impl Fn(&mut oteryn_ui::Chrome),
) -> Response {
    let html = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/html"));
    if !html || response.headers().contains_key(header::CONTENT_ENCODING) {
        return response;
    }
    let status_notices = response
        .headers()
        .get_all(header::CONTENT_SECURITY_POLICY)
        .iter()
        .all(|value| value.to_str().is_ok_and(permits_status_notices));
    let (mut parts, body) = response.into_parts();
    let bytes = match crate::decoration::buffer(body, WRAP_LIMIT, None).await {
        Ok(bytes) => bytes,
        Err(body) => return Response::from_parts(parts, body),
    };
    let wrapped = std::str::from_utf8(&bytes).ok().and_then(|page| {
        let lang = document_locale(page);
        let mut localized = lang.filter(|lang| *lang != chrome.lang).map(|lang| {
            let mut localized = registry.chrome(lang, path, chrome.account.clone());
            localized
                .staff_dashboard
                .clone_from(&chrome.staff_dashboard);
            customize(&mut localized);
            localized
        });
        if let Some(alternate) = parts.extensions.get::<AlternateUrl>() {
            localized
                .get_or_insert_with(|| chrome.clone())
                .alternate_url
                .clone_from(&alternate.0);
        }
        if let Some(hidden) = parts.extensions.get::<HiddenNavigationSection>() {
            let chrome = localized.get_or_insert_with(|| chrome.clone());
            chrome.entries.retain(|link| link.section != hidden.0);
            for group in &mut chrome.groups {
                group.links.retain(|link| link.section != hidden.0);
            }
            chrome.groups.retain(|group| !group.links.is_empty());
        }
        let mut composed = oteryn_ui::shell_parts(localized.as_ref().unwrap_or(chrome))
            .and_then(|(top, bottom)| inject(page, &top, &bottom));
        let help = chrome
            .staff_dashboard
            .as_ref()
            .filter(|_| parts.status.is_success())
            .and_then(|_| staff_topic(path))
            .and_then(|topic| {
                let origin = (std::env::var("OTERYN_SUPPORT_TICKETS").as_deref() == Ok("true"))
                    .then(oteryn_notify::smtp::configured_public_origin)
                    .flatten();
                askama::Template::render(&StaffHelp {
                    lang: lang.unwrap_or(&chrome.lang),
                    topic,
                    origin,
                })
                .ok()
            });
        if let Some(help) = help {
            let document = composed.get_or_insert_with(|| page.to_owned());
            if let Some(end) = document.rfind("</main>") {
                document.insert_str(end + "</main>".len(), &help);
            }
        }
        match composed {
            Some(page) if !status_notices => Some((page.replace(STATUS_NOTICE_SCRIPT, ""), lang)),
            Some(page) => Some((page, lang)),
            None if !status_notices && page.contains(STATUS_NOTICE_SCRIPT) => {
                Some((page.replace(STATUS_NOTICE_SCRIPT, ""), None))
            }
            None => None,
        }
    });
    match wrapped {
        Some((page, lang)) => {
            parts.headers.remove(header::CONTENT_LENGTH);
            if let Some(lang) = lang {
                parts.headers.insert(
                    header::CONTENT_LANGUAGE,
                    axum::http::HeaderValue::from_static(lang),
                );
            }
            Response::from_parts(parts, Body::from(page))
        }
        None => Response::from_parts(parts, Body::from(bytes)),
    }
}

// Standalone portal templates declare their effective locale on the opening HTML tag.
fn document_locale(page: &str) -> Option<&'static str> {
    let lower = page.to_ascii_lowercase();
    let (before, _) = lower.split_once("<html")?;
    let rest = &page[before.len() + "<html".len()..];
    if before.contains("<body") || !rest.starts_with(|c: char| c.is_ascii_whitespace()) {
        return None;
    }
    let (tag, _) = rest.split_once('>')?;
    match attribute(tag, "lang")? {
        lang if lang.eq_ignore_ascii_case("pl") => Some("pl"),
        lang if lang.eq_ignore_ascii_case("en") => Some("en"),
        _ => None,
    }
}

/// Insert the shell into a complete HTML document. Returns None when the page already has
/// the shell or is not a full document (fragments, widgets).
pub(crate) fn inject(page: &str, header: &str, footer: &str) -> Option<String> {
    let lower = page.to_ascii_lowercase();
    let html_open = lower.find("<html")?;
    if !lower.contains("<body") {
        let start = BODY_STARTS.iter().filter_map(|tag| lower.find(tag)).min()?;
        let end = lower.rfind("</html>").unwrap_or(page.len());
        if end < start {
            return None;
        }
        let explicit = format!(
            "{}<body>{}</body>{}",
            &page[..start],
            &page[start..end],
            &page[end..]
        );
        return inject(&explicit, header, footer);
    }
    let body_open = lower.find("<body")?;
    let body_end = body_open + lower[body_open..].find('>')?;
    let body_close = lower.rfind("</body>").unwrap_or(page.len());
    if body_close < body_end {
        return None;
    }
    let html_end = html_open + lower[html_open..].find('>')?;
    let html_tag = &page[html_open..html_end];
    let body_tag = &page[body_open..body_end];
    if has_shell_classes(body_tag) {
        return None;
    }
    // An explicit dark body already scopes the palette to the whole shell.
    let theme = if attribute(&body_tag[5..], "data-theme") == Some("dark")
        && attribute(&html_tag[5..], "data-theme").is_none()
    {
        ""
    } else {
        " data-theme=\"dark\""
    };
    let html_tag = without_attribute(html_tag, "data-theme");
    let body_tag = match body_tag.to_ascii_lowercase().find("class=\"") {
        Some(at) => format!(
            "{}class=\"{} {}",
            &body_tag[..at],
            oteryn_ui::SHELL_MARKER,
            &body_tag[at + 7..]
        ),
        None => format!("{body_tag} class=\"{}\"", oteryn_ui::SHELL_MARKER),
    };
    let head = brand_title(&page[html_end + 1..body_open]);
    let mut styles = String::new();
    if !lower.contains("/static/css/components.css") {
        styles.push_str("<link rel=\"stylesheet\" href=\"/static/css/tokens.css\"><link rel=\"stylesheet\" href=\"/static/css/components.css\">");
    }
    if !lower.contains("/static/css/home.css") {
        styles.push_str("<link rel=\"stylesheet\" href=\"/static/css/home.css\">");
    }
    for stylesheet in ["/static/thais/shell.css", "/static/thais/interior.css"] {
        if !head.contains(stylesheet) {
            styles.push_str("<link rel=\"stylesheet\" href=\"");
            styles.push_str(stylesheet);
            styles.push_str("\">");
        }
    }
    let head = match head.to_ascii_lowercase().find("</head>") {
        Some(at) => format!("{}{styles}{}", &head[..at], &head[at..]),
        None => format!("{styles}{head}"),
    };
    let content = content_landmark(&without_module_skip(&page[body_end + 1..body_close]));
    let target = if content.contains("id=\"main\"") || content.contains("id='main'") {
        ""
    } else {
        " id=\"main\" tabindex=\"-1\""
    };
    Some(format!(
        "{}{html_tag}{theme}>{head}{body_tag}>{header}<div class=\"op-shell__page\"{target}>{}</div>{footer}{}",
        &page[..html_open],
        content,
        &page[body_close..]
    ))
}

fn brand_title(head: &str) -> std::borrow::Cow<'_, str> {
    const SUFFIX: &str = " · Oteryn";
    let lower = head.to_ascii_lowercase();
    if let Some(start) = lower.find("<title>").map(|at| at + "<title>".len())
        && let Some(end) = lower[start..].find("</title>").map(|at| start + at)
    {
        let title = head[start..end].trim_end();
        if !title.trim_start().is_empty()
            && !title.ends_with(SUFFIX)
            && !title.ends_with(" · Oteryn Wiki")
        {
            return format!("{}{title}{SUFFIX}{}", &head[..start], &head[end..]).into();
        }
    }
    head.into()
}

// Inspect only actual attributes of the opening body element.
fn has_shell_classes(tag: &str) -> bool {
    attribute(&tag[5..], "class").is_some_and(|value| {
        ["op-theme", "op-shell"]
            .iter()
            .all(|class| value.split_ascii_whitespace().any(|token| token == *class))
    })
}

// Inspect opening-tag attributes without matching names embedded in another value.
fn attribute<'a>(mut rest: &'a str, wanted: &str) -> Option<&'a str> {
    while !rest.trim_start().is_empty() {
        rest = rest.trim_start();
        let end = rest
            .find(|c: char| c.is_ascii_whitespace() || c == '=')
            .unwrap_or(rest.len());
        let name = &rest[..end];
        rest = rest[end..].trim_start();
        if !rest.starts_with('=') {
            continue;
        }
        rest = rest[1..].trim_start();
        let (value, tail) = if rest.starts_with(['"', '\'']) {
            let quote = rest.as_bytes()[0] as char;
            let value = &rest[1..];
            let end = value.find(quote).unwrap_or(value.len());
            (&value[..end], value.get(end + 1..).unwrap_or_default())
        } else {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            (&rest[..end], &rest[end..])
        };
        if name.eq_ignore_ascii_case(wanted) {
            return Some(value);
        }
        rest = tail;
    }
    None
}

// Older standalone documents have a main landmark but no skip-link target.
fn content_landmark(content: &str) -> String {
    let lower = content.to_ascii_lowercase();
    let Some(start) = lower.find("<main") else {
        return content.to_owned();
    };
    let Some(end) = lower[start..].find('>') else {
        return content.to_owned();
    };
    let end = start + end;
    let id = if lower[start..end].contains(" id=") {
        ""
    } else {
        " id=\"main\""
    };
    let focus = if lower[start..end].contains("tabindex=") {
        ""
    } else {
        " tabindex=\"-1\""
    };
    format!("{}{id}{focus}{}", &content[..end], &content[end..])
}

// Standalone modules keep their skip link when rendered alone. The composed shell
// supplies that same landmark, so retain exactly one when adapting a document.
fn without_module_skip(content: &str) -> String {
    let marker = "<a class=\"op-skip\" href=\"#main\">";
    let Some(start) = content.find(marker) else {
        return content.to_owned();
    };
    let Some(end) = content[start..].find("</a>") else {
        return content.to_owned();
    };
    format!("{}{}", &content[..start], &content[start + end + 4..])
}

/// Elements that open an implied HTML5 body when a document omits the body tag.
const BODY_STARTS: [&str; 9] = [
    "<header", "<main", "<nav", "<section", "<article", "<div", "<h1", "<p", "<form",
];

fn without_attribute(tag: &str, name: &str) -> String {
    let lower = tag.to_ascii_lowercase();
    let Some(at) = lower.find(&format!(" {name}=\"")) else {
        return tag.to_owned();
    };
    let value = at + name.len() + 3;
    match tag[value..].find('"') {
        Some(end) => format!("{}{}", &tag[..at], &tag[value + end + 1..]),
        None => tag.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{WRAP_LIMIT, content_landmark, inject, shell_asset_policy, wrap_document};

    #[test]
    fn article_shell_phrase_does_not_suppress_composition() -> Result<(), &'static str> {
        let page =
            "<html><body data-note='op-theme op-shell'><p>op-theme op-shell</p></body></html>";
        let out = inject(
            page,
            "<header>Navigation</header>",
            "<footer>Footer</footer>",
        )
        .ok_or("article must be composed")?;
        assert_eq!(out.matches("<header>Navigation</header>").count(), 1);
        assert_eq!(out.matches("<footer>Footer</footer>").count(), 1);
        assert!(out.contains("components.css"));
        assert!(inject(&out, "H", "F").is_none());
        for classes in [
            "class='op-shell other op-theme'",
            "CLASS=op-shell",
            "class=\"op-shell op-theme\"",
        ] {
            let page = format!("<html><body {classes}><p>article</p></body></html>");
            assert_eq!(
                inject(&page, "H", "F").is_none(),
                classes != "CLASS=op-shell"
            );
        }
        Ok(())
    }

    #[test]
    fn skip_target_is_focusable_without_duplicate_landmark_ids() {
        assert_eq!(
            content_landmark("<main class=\"panel\"><h1>Account</h1></main>"),
            "<main class=\"panel\" id=\"main\" tabindex=\"-1\"><h1>Account</h1></main>"
        );
        let existing = "<main id=\"main\" tabindex=\"-1\">Content</main>";
        assert_eq!(content_landmark(existing), existing);
        let custom = "<html><body><main id=\"console-main\">Console</main></body></html>";
        let adapted = inject(custom, "H", "F").unwrap_or_default();
        assert!(adapted.contains("<div class=\"op-shell__page\" id=\"main\" tabindex=\"-1\">"));
        assert!(adapted.contains("<main id=\"console-main\" tabindex=\"-1\">Console</main>"));
    }

    #[test]
    fn adapted_policy_permits_local_shell_assets_and_preserves_restrictions() {
        let policy = shell_asset_policy(
            "default-src 'none'; style-src 'self'; form-action 'self'; frame-ancestors 'none'",
        );
        assert_eq!(
            policy,
            "default-src 'none'; style-src 'self'; form-action 'self'; frame-ancestors 'none'; font-src 'self'; img-src 'self'"
        );
        let strict = "default-src 'none'; img-src 'none'; font-src 'self'";
        assert_eq!(shell_asset_policy(strict), strict);
        assert!(!policy.contains("unsafe-inline"));
        assert!(!policy.contains("script-src"));
    }

    #[test]
    fn wraps_standalone_documents_once() -> Result<(), &'static str> {
        let page = "<!doctype html><html lang=\"pl\" data-theme=\"light\"><head><title>x</title></head><body class=\"page\"><main>tresc</main></body></html>";
        let out = inject(page, "<header>H</header>", "<footer>F</footer>")
            .ok_or("standalone page must be wrapped")?;
        assert!(out.contains("<html lang=\"pl\" data-theme=\"dark\">"));
        let head = out.split_once("</head>").ok_or("composed head")?.0;
        assert!(
            head.contains(
                "components.css\"><link rel=\"stylesheet\" href=\"/static/css/home.css\">"
            )
        );
        for path in ["/static/thais/shell.css", "/static/thais/interior.css"] {
            assert!(head.contains(path));
            assert_eq!(out.matches(path).count(), 1);
        }
        assert!(out.contains("<body class=\"op-theme op-shell page\"><header>H</header><div class=\"op-shell__page\"><main id=\"main\" tabindex=\"-1\">tresc</main></div><footer>F</footer></body></html>"));
        assert!(out.contains("<title>x · Oteryn</title>"));
        assert!(inject(&out, "<header>H</header>", "<footer>F</footer>").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn shell_uses_the_document_language_for_a_fixed_locale_alias()
    -> Result<(), Box<dyn std::error::Error>> {
        use axum::response::IntoResponse;

        let registry = oteryn_ui::Registry::default();
        for (document, request) in [("pl", "en"), ("en", "pl")] {
            let path = "/legacy";
            let chrome = registry.chrome(request, path, oteryn_ui::Account::Anonymous);
            let response = axum::response::Html(format!(
                "<!doctype html><html data-language='ignored' LANG = '{document}'><head><title>Legacy</title></head><body><main>Text</main></body></html>"
            )).into_response();
            let html = wrap_document(response, &registry, path, &chrome, |_| {}).await;
            let bytes = axum::body::to_bytes(html.into_body(), WRAP_LIMIT).await?;
            let body = std::str::from_utf8(&bytes)?;
            assert!(body.contains(&format!("LANG = '{document}'")));
            assert!(body.contains(&oteryn_ui::text(document, "skip")));
            assert!(!body.contains(&oteryn_ui::text(request, "skip")));
        }
        Ok(())
    }

    #[test]
    fn staff_help_matches_panel_and_ticket_availability() -> Result<(), askama::Error> {
        use super::{StaffHelp, staff_topic};
        use askama::Template;
        assert_eq!(staff_topic("/en/forum"), None);
        assert_eq!(staff_topic("/admin/news/1/preview/en/2"), None);
        assert_eq!(
            staff_topic("/console/access?lang=en"),
            Some("staff-help-access")
        );
        assert_eq!(
            staff_topic("/pl/admin/support/tickets"),
            Some("staff-help-case")
        );
        for (lang, title, report) in [
            ("en", "Help with this page", "Report a panel bug"),
            ("pl", "Pomoc na tej stronie", "Zgłoś błąd panelu"),
        ] {
            let mut help = StaffHelp {
                lang,
                topic: "staff-help-forum",
                origin: None,
            };
            let off = help.render()?;
            assert!(off.contains(title));
            assert!(!off.contains("<a "));
            help.origin = Some("https://portal.test".into());
            let on = help.render()?;
            assert!(on.contains(report));
            assert!(on.contains(&format!(
                "https://portal.test/{lang}/support/tickets/create?entry=bug"
            )));
        }
        Ok(())
    }

    #[tokio::test]
    async fn staff_help_follows_the_document_on_staff_pages()
    -> Result<(), Box<dyn std::error::Error>> {
        use axum::response::IntoResponse;
        let registry = oteryn_ui::Registry::default();
        for (path, staff, shown) in [
            ("/admin/announcements", true, true),
            ("/admin/forum", false, false),
            ("/pl/forum", true, false),
        ] {
            let mut chrome = registry.chrome("en", path, oteryn_ui::Account::Anonymous);
            chrome.staff_dashboard = staff.then(|| "/admin".into());
            let response = axum::response::Html(
                r#"<!doctype html><html lang="pl"><head><title>Forum</title></head><body><main>Forum</main></body></html>"#
            ).into_response();
            let html = wrap_document(response, &registry, path, &chrome, |_| {}).await;
            let bytes = axum::body::to_bytes(html.into_body(), WRAP_LIMIT).await?;
            let body = std::str::from_utf8(&bytes)?;
            assert_eq!(body.contains("data-staff-help"), shown);
            assert_eq!(body.contains("Przed publikacją sprawdź"), shown);
        }
        Ok(())
    }

    #[test]
    fn title_branding_keeps_existing_suffix_and_escaped_text() {
        use super::brand_title;

        assert_eq!(
            brand_title("<head><title>News &amp; updates </title></head>"),
            "<head><title>News &amp; updates · Oteryn</title></head>"
        );
        for head in [
            "<title>Sign in · Oteryn</title>",
            "<title>Swamp guardian · Oteryn Wiki</title>",
            "<title> </title>",
            "<meta charset=\"utf-8\">",
        ] {
            assert_eq!(brand_title(head), head);
        }
    }

    #[test]
    fn composed_document_has_only_the_shared_skip_link() -> Result<(), &'static str> {
        let skip = "<a class=\"op-skip\" href=\"#main\">Skip</a>";
        let page =
            format!("<html><body>{skip}<main id=\"main\"><h1>Account</h1></main></body></html>");
        let out = inject(&page, skip, "F").ok_or("document must be wrapped")?;
        assert_eq!(out.matches("class=\"op-skip\"").count(), 1);
        assert!(out.contains("<main id=\"main\" tabindex=\"-1\"><h1>Account</h1></main>"));
        Ok(())
    }

    #[test]
    fn leaves_fragments_alone() -> Result<(), &'static str> {
        assert!(inject("<section>widget</section>", "h", "f").is_none());
        let page = "<html><body><p>a</p></body></html>";
        let out = inject(page, "H", "F").ok_or("bare document must be wrapped")?;
        assert!(out.contains("<body class=\"op-theme op-shell\">H<div class=\"op-shell__page\" id=\"main\" tabindex=\"-1\"><p>a</p></div>F</body>"));
        let implied = "<!doctype html><html lang=\"pl\"><meta charset=\"utf-8\"><title>t</title><main>m</main></html>";
        let out =
            inject(implied, "H", "F").ok_or("document with an implied body must be wrapped")?;
        assert!(out.find("components.css") < out.find("<body"));
        assert!(out.contains("<html lang=\"pl\" data-theme=\"dark\"><link rel=\"stylesheet\" href=\"/static/css/tokens.css\">"));
        assert!(out.contains("<body class=\"op-theme op-shell\">H<div class=\"op-shell__page\"><main id=\"main\" tabindex=\"-1\">m</main></div>F</body></html>"));
        Ok(())
    }
}

#[cfg(test)]
mod response_tests {
    use super::*;
    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
        routing::get,
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn protected_gets_require_authentication_without_disabled_login_redirects()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
        let protected = [
            "account",
            "account/privacy",
            "panel/items/world/character",
            "support/reports",
        ];
        // These handlers answer guests themselves, so the shell passes them through.
        let self_guarded = ["support/tickets", "support/tickets/42", "atlas/places"];
        for login in [false, true] {
            let mut registry = Registry::default();
            registry.login = login;
            let mut app = Router::new();
            for path in protected.iter().chain(&self_guarded) {
                app = app.route(
                    &format!("/{{lang}}/{path}"),
                    get(|| async { StatusCode::OK }),
                );
            }
            let app = app.layer(axum::middleware::from_fn_with_state(
                Shell {
                    registry,
                    sessions: SessionLayer::new(pool.clone()),
                },
                middleware,
            ));
            for lang in ["pl", "en"] {
                for path in protected {
                    let response = app
                        .clone()
                        .oneshot(Request::get(format!("/{lang}/{path}")).body(Body::empty())?)
                        .await?;
                    if login {
                        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{lang}/{path}");
                        assert_eq!(
                            response.headers()[header::LOCATION],
                            format!("/{lang}/login")
                        );
                    } else {
                        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{lang}/{path}");
                        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
                        assert!(!response.headers().contains_key(header::LOCATION));
                        assert!(!response.headers().contains_key(header::SET_COOKIE));
                    }
                }
                for path in self_guarded {
                    let response = app
                        .clone()
                        .oneshot(Request::get(format!("/{lang}/{path}")).body(Body::empty())?)
                        .await?;
                    assert_eq!(response.status(), StatusCode::OK, "{lang}/{path}");
                    assert!(!response.headers().contains_key(header::LOCATION));
                }
                // An unmounted protected page stays a plain not-found answer.
                let response = app
                    .clone()
                    .oneshot(Request::get(format!("/{lang}/pass")).body(Body::empty())?)
                    .await?;
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
                assert!(!response.headers().contains_key(header::LOCATION));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn anonymous_ticket_reads_follow_available_sign_in()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
        for lang in ["pl", "en"] {
            for path in [
                format!("/{lang}/support/tickets"),
                format!("/{lang}/support/tickets/0190b1b2-0000-7000-8000-000000000001"),
            ] {
                // (tickets mounted, password login, passkey sign-in)
                for (tickets, login, passkey) in [
                    (true, true, false),
                    (true, false, true),
                    (true, false, false),
                    (false, true, false),
                    (false, false, true),
                ] {
                    let mut registry = Registry::default();
                    registry.login = login;
                    let mut app = Router::new();
                    if tickets {
                        app = app
                            .route(
                                "/{lang}/support/tickets",
                                get(|| async { StatusCode::FORBIDDEN }),
                            )
                            .route(
                                "/{lang}/support/tickets/{id}",
                                get(|| async { StatusCode::FORBIDDEN }),
                            );
                    }
                    let app = app
                        .layer(axum::middleware::from_fn_with_state(
                            Shell {
                                registry,
                                sessions: SessionLayer::new(pool.clone()),
                            },
                            middleware,
                        ))
                        .layer(axum::middleware::from_fn(
                            move |mut request: Request<Body>, next: Next| async move {
                                if passkey {
                                    request.extensions_mut().insert(PasskeySignInAvailable);
                                }
                                next.run(request).await
                            },
                        ));
                    let response = app
                        .oneshot(
                            Request::get(&path)
                                .header(header::ACCEPT, "text/html")
                                .body(Body::empty())?,
                        )
                        .await?;
                    let case = format!("{path} tickets={tickets} login={login} passkey={passkey}");
                    if !tickets {
                        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{case}");
                        assert!(!response.headers().contains_key(header::LOCATION), "{case}");
                        continue;
                    }
                    assert_eq!(
                        response.headers()[header::CACHE_CONTROL],
                        "no-store",
                        "{case}"
                    );
                    if login || passkey {
                        let target = if login { "login" } else { "account/passkeys" };
                        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{case}");
                        assert_eq!(
                            response.headers()[header::LOCATION],
                            format!("/{lang}/{target}"),
                            "{case}"
                        );
                        continue;
                    }
                    assert_eq!(response.status(), StatusCode::FORBIDDEN, "{case}");
                    assert!(!response.headers().contains_key(header::LOCATION), "{case}");
                    let html = String::from_utf8(
                        axum::body::to_bytes(response.into_body(), 100_000)
                            .await?
                            .to_vec(),
                    )?;
                    assert!(
                        html.contains(if lang == "en" {
                            "Sign-in is currently unavailable."
                        } else {
                            "Logowanie jest obecnie niedostępne."
                        }),
                        "{case}"
                    );
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn partial_html_preserves_payload_and_range() -> Result<(), Box<dyn std::error::Error>> {
        const PAGE: &str = "<html><body><main>Feature</main></body></html>";
        let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
        let app = Router::new()
            .route(
                "/feature",
                get(|request: Request<Body>| async move {
                    let mut response =
                        axum::response::IntoResponse::into_response(axum::response::Html(PAGE));
                    if request.headers().contains_key(header::RANGE) {
                        *response.status_mut() = StatusCode::PARTIAL_CONTENT;
                        response.headers_mut().insert(
                            header::CONTENT_RANGE,
                            format!("bytes 0-{}/{}", PAGE.len() - 1, PAGE.len() + 100)
                                .parse()
                                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
                        );
                        response
                            .headers_mut()
                            .insert(header::CONTENT_LENGTH, PAGE.len().into());
                    }
                    Ok::<_, StatusCode>(response)
                }),
            )
            .layer(axum::middleware::from_fn_with_state(
                Shell {
                    registry: Registry::default(),
                    sessions: SessionLayer::new(pool),
                },
                middleware,
            ));
        let full = app
            .clone()
            .oneshot(Request::get("/feature").body(Body::empty())?)
            .await?;
        assert_eq!(full.status(), StatusCode::OK);
        let body = axum::body::to_bytes(full.into_body(), 100_000).await?;
        assert!(std::str::from_utf8(&body)?.contains("op-shell"));

        let response = app
            .oneshot(
                Request::get("/feature")
                    .header(header::RANGE, format!("bytes=0-{}", PAGE.len() - 1))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response.headers()[header::CONTENT_RANGE],
            format!("bytes 0-{}/{}", PAGE.len() - 1, PAGE.len() + 100)
        );
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH].to_str()?,
            PAGE.len().to_string()
        );
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 100_000).await?,
            PAGE
        );
        Ok(())
    }

    #[tokio::test]
    async fn head_matches_get_metadata_for_shell_wrapped_pages()
    -> Result<(), Box<dyn std::error::Error>> {
        const PAGE: &str = "<html><body><main>Feature</main></body></html>";
        let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
        let app = crate::surface::finish(
            Router::new().route("/en/feature", get(|| async { axum::response::Html(PAGE) })),
        )
        .layer(axum::middleware::from_fn_with_state(
            Shell {
                registry: Registry::default(),
                sessions: SessionLayer::new(pool),
            },
            middleware,
        ));
        let get = app
            .clone()
            .oneshot(Request::get("/en/feature").body(Body::empty())?)
            .await?;
        let head = app
            .oneshot(Request::head("/en/feature").body(Body::empty())?)
            .await?;
        assert_eq!(get.status(), StatusCode::OK);
        assert_eq!(head.status(), get.status());
        assert_eq!(
            head.headers().get(header::CONTENT_TYPE),
            get.headers().get(header::CONTENT_TYPE)
        );
        let body = axum::body::to_bytes(get.into_body(), 100_000).await?;
        assert!(std::str::from_utf8(&body)?.contains("op-shell"));
        assert_eq!(
            head.headers()[header::CONTENT_LENGTH].to_str()?,
            body.len().to_string()
        );
        assert!(
            axum::body::to_bytes(head.into_body(), 100_000)
                .await?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn head_keeps_explicit_api_handlers() -> Result<(), Box<dyn std::error::Error>> {
        let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
        let gets = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = gets.clone();
        let app = Router::new()
            .route(
                "/api/v1/feature",
                get(move || async move {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    "minted"
                })
                .head(|| async { StatusCode::METHOD_NOT_ALLOWED }),
            )
            .layer(axum::middleware::from_fn_with_state(
                Shell {
                    registry: Registry::default(),
                    sessions: SessionLayer::new(pool),
                },
                middleware,
            ));
        for accept in ["text/html", "application/json"] {
            let head = app
                .clone()
                .oneshot(
                    Request::head("/api/v1/feature")
                        .header(header::ACCEPT, accept)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(head.status(), StatusCode::METHOD_NOT_ALLOWED);
        }
        assert_eq!(gets.load(std::sync::atomic::Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn static_html_uses_the_same_representation_for_full_and_range_requests()
    -> Result<(), Box<dyn std::error::Error>> {
        let path = "/static/design/index.html";
        let static_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../static");
        let raw = include_bytes!("../../../static/design/index.html");
        let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
        let app = Router::new()
            .nest_service("/static", tower_http::services::ServeDir::new(static_dir))
            .layer(axum::middleware::from_fn_with_state(
                Shell {
                    registry: Registry::default(),
                    sessions: SessionLayer::new(pool),
                },
                middleware,
            ));
        let full = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty())?)
            .await?;
        assert_eq!(full.status(), StatusCode::OK);
        let range = app
            .oneshot(
                Request::get(path)
                    .header(header::RANGE, "bytes=0-63")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(range.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            range.headers()[header::CONTENT_RANGE],
            format!("bytes 0-63/{}", raw.len())
        );
        let full = axum::body::to_bytes(full.into_body(), 100_000).await?;
        assert!(
            full.as_ref() == raw,
            "full HTML must preserve the file bytes"
        );
        assert_eq!(
            axum::body::to_bytes(range.into_body(), 64).await?.as_ref(),
            &raw[..64]
        );
        Ok(())
    }

    #[tokio::test]
    async fn shell_notices_respect_each_enforced_policy() -> Result<(), Box<dyn std::error::Error>>
    {
        let registry = Registry::default();
        let chrome = registry.chrome("en", "/en/", oteryn_ui::Account::Anonymous);
        for (policies, visible) in [
            (vec!["script-src 'self'; connect-src 'self'"], true),
            (vec!["default-src 'self'", "script-src-elem 'none'"], false),
            (vec!["default-src 'self', connect-src 'none'"], false),
            (
                vec!["script-src 'self' 'strict-dynamic'; connect-src 'self'"],
                false,
            ),
        ] {
            let page = format!(
                "<html lang=\"en\"><body><main>Content</main>{}</body></html>",
                super::STATUS_NOTICE_SCRIPT
            );
            let mut response = axum::response::Html(page).into_response();
            for policy in &policies {
                response.headers_mut().append(
                    header::CONTENT_SECURITY_POLICY,
                    header::HeaderValue::from_static(policy),
                );
            }
            let response = wrap_document(response, &registry, "/en/", &chrome, |_| {}).await;
            assert_eq!(
                response
                    .headers()
                    .get_all(header::CONTENT_SECURITY_POLICY)
                    .iter()
                    .count(),
                policies.len()
            );
            let body = axum::body::to_bytes(response.into_body(), WRAP_LIMIT).await?;
            let body = std::str::from_utf8(&body)?;
            assert!(body.contains("Content"));
            assert_eq!(body.contains(super::STATUS_NOTICE_SCRIPT), visible);
        }
        Ok(())
    }

    #[tokio::test]
    async fn composed_shell_uses_the_document_locale() -> Result<(), Box<dyn std::error::Error>> {
        let pool =
            sqlx::postgres::PgPoolOptions::new().connect_lazy("postgresql://localhost/unused")?;
        let app = Router::new()
            .route(
                "/feature",
                get(|| async {
                    axum::response::Html(
                        "<html lang=\"en\"><body><main>Feature</main></body></html>",
                    )
                }),
            )
            .layer(axum::middleware::from_fn_with_state(
                Shell {
                    registry: Registry::default(),
                    sessions: SessionLayer::new(pool),
                },
                |State(shell): State<Shell>, request: Request<Body>, next: Next| async move {
                    with_chrome(shell, request, next, None, |chrome| {
                        chrome.alternate_url = format!("/feature?lang={}", chrome.alternate_lang);
                    })
                    .await
                },
            ));
        let response = app
            .oneshot(
                Request::get("/feature")
                    .header(header::ACCEPT_LANGUAGE, "pl")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.headers()[header::CONTENT_LANGUAGE], "en");
        let bytes = axum::body::to_bytes(response.into_body(), 100_000).await?;
        let html = std::str::from_utf8(&bytes)?;
        assert!(html.contains(r#"href="/en/""#));
        assert!(html.contains(r#"href="/feature?lang=pl""#));
        Ok(())
    }

    #[tokio::test]
    async fn article_phrase_keeps_shared_navigation_and_footer()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool =
            sqlx::postgres::PgPoolOptions::new().connect_lazy("postgresql://localhost/unused")?;
        let app = Router::new()
            .route(
                "/en/wiki/articles/phrase",
                get(|| async {
                    axum::response::Html(
                        "<html><body><article><p>op-theme op-shell</p></article></body></html>",
                    )
                }),
            )
            .layer(axum::middleware::from_fn_with_state(
                Shell {
                    registry: Registry::default(),
                    sessions: SessionLayer::new(pool),
                },
                middleware,
            ));
        let response = app
            .oneshot(Request::get("/en/wiki/articles/phrase").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 100000).await?;
        let html = std::str::from_utf8(&bytes)?;
        assert_eq!(html.matches("id=\"portal-header\"").count(), 1);
        assert_eq!(html.matches("class=\"foot foot-interior\"").count(), 1);
        assert!(html.contains("components.css"));
        assert!(html.contains("<p>op-theme op-shell</p>"));
        Ok(())
    }

    #[test]
    fn no_store_must_be_a_directive_not_quoted_text() {
        for value in [
            r#"private, ext="v,no-store,v""#,
            r#"private, ext="escaped\",no-store,text""#,
        ] {
            assert!(!has_no_store(&header::HeaderValue::from_static(value)));
        }
        assert!(has_no_store(&header::HeaderValue::from_static(
            r#"private, ext="v,no-store,v", NO-STORE"#
        )));
    }

    #[tokio::test]
    async fn unavailable_responses_preserve_cache_directives()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool =
            sqlx::postgres::PgPoolOptions::new().connect_lazy("postgresql://localhost/unused")?;
        let app = Router::new()
            .route(
                "/en/analytics/data",
                get(|| async {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        [
                            (header::CACHE_CONTROL, "no-store, private"),
                            (header::PRAGMA, "no-cache"),
                        ],
                    )
                }),
            )
            .route(
                "/en/private",
                get(|| async {
                    let mut headers = axum::http::HeaderMap::new();
                    for value in ["private", "max-age=0"] {
                        headers.append(
                            header::CACHE_CONTROL,
                            header::HeaderValue::from_static(value),
                        );
                    }
                    (StatusCode::SERVICE_UNAVAILABLE, headers)
                }),
            )
            .layer(axum::middleware::from_fn_with_state(
                Shell {
                    registry: Registry::default(),
                    sessions: SessionLayer::new(pool),
                },
                middleware,
            ));
        for accept in ["text/html", "application/json"] {
            for (path, expected) in [
                ("/en/analytics/data", &["no-store, private"][..]),
                ("/en/private", &["private", "max-age=0", "no-store"][..]),
            ] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::get(path)
                            .header(header::ACCEPT, accept)
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
                let actual = response
                    .headers()
                    .get_all(header::CACHE_CONTROL)
                    .iter()
                    .map(|value| value.to_str())
                    .collect::<Result<Vec<_>, _>>()?;
                assert_eq!(actual, expected);
                if path == "/en/analytics/data" {
                    assert_eq!(response.headers()[header::PRAGMA], "no-cache");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn existing_no_store_is_not_duplicated() {
        let mut headers = axum::http::HeaderMap::new();
        headers.append(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("private"),
        );
        headers.append(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-cache, No-Store"),
        );
        super::ensure_no_store(&mut headers);
        assert_eq!(
            headers
                .get_all(header::CACHE_CONTROL)
                .iter()
                .collect::<Vec<_>>(),
            ["private", "no-cache, No-Store"],
        );
    }

    #[tokio::test]
    async fn public_refusals_are_documents_and_api_statuses_stay_intact()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool =
            sqlx::postgres::PgPoolOptions::new().connect_lazy("postgresql://localhost/unused")?;
        let mut registry = Registry::default();
        registry.login = true;
        let app = Router::new()
            .route(
                "/{lang}/cold",
                get(|| async {
                    let mut headers = axum::http::HeaderMap::new();
                    for (name, value) in [
                        (header::RETRY_AFTER, "17"),
                        (header::CACHE_CONTROL, "private, no-cache"),
                        (
                            header::CACHE_CONTROL,
                            r#"extension="a,no-store,b", max-age=0"#,
                        ),
                        (header::STRICT_TRANSPORT_SECURITY, "max-age=7"),
                        (header::REFERRER_POLICY, "no-referrer"),
                        (header::SET_COOKIE, "probe=value; Secure; HttpOnly"),
                    ] {
                        headers.append(name, axum::http::HeaderValue::from_static(value));
                    }
                    (StatusCode::SERVICE_UNAVAILABLE, headers, "")
                }),
            )
            .route(
                "/{lang}/refused",
                get(|| async {
                    (
                        StatusCode::UNAUTHORIZED,
                        [(header::WWW_AUTHENTICATE, "Bearer")],
                        "private unauthorized detail",
                    )
                })
                .post(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "private database detail") }),
            )
            .route("/api/refused", get(|| async { StatusCode::FORBIDDEN }))
            .route(
                "/oauth/authorize",
                get(|| async {
                    (
                        StatusCode::BAD_REQUEST,
                        axum::Json(serde_json::json!({"error": "invalid_request"})),
                    )
                }),
            )
            .route(
                "/{lang}/account/privacy",
                get(|| async { StatusCode::FORBIDDEN }).post(|| async { StatusCode::FORBIDDEN }),
            )
            .route("/{lang}/account/passkeys", get(|| async { StatusCode::OK }))
            .layer(axum::middleware::from_fn_with_state(
                Shell {
                    registry,
                    sessions: SessionLayer::new(pool),
                },
                middleware,
            ));
        let oauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/oauth/authorize")
                    .header(header::ACCEPT, "text/html")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(oauth.status(), StatusCode::BAD_REQUEST);
        assert_eq!(oauth.headers()[header::CONTENT_TYPE], "application/json");
        assert_eq!(oauth.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(
            axum::body::to_bytes(oauth.into_body(), WRAP_LIMIT).await?,
            r#"{"error":"invalid_request"}"#,
        );
        for method in ["GET", "HEAD"] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri("/en/cold")
                        .header(header::ACCEPT, "application/json")
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(
                response
                    .headers()
                    .get_all(header::CACHE_CONTROL)
                    .iter()
                    .collect::<Vec<_>>(),
                [
                    "private, no-cache",
                    r#"extension="a,no-store,b", max-age=0"#,
                    "no-store"
                ],
            );
            assert_eq!(response.headers()[header::RETRY_AFTER], "17");
        }
        for lang in ["pl", "en"] {
            let response = app
                .clone()
                .oneshot(
                    Request::get(format!("/{lang}/cold"))
                        .header(header::ACCEPT, "text/html")
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert!(
                response.headers()[header::CONTENT_TYPE]
                    .to_str()?
                    .starts_with("text/html")
            );
            assert_eq!(
                response
                    .headers()
                    .get_all(header::CACHE_CONTROL)
                    .iter()
                    .collect::<Vec<_>>(),
                [
                    "private, no-cache",
                    r#"extension="a,no-store,b", max-age=0"#,
                    "no-store"
                ],
            );
            assert_eq!(
                response.headers()[header::X_CONTENT_TYPE_OPTIONS],
                "nosniff"
            );
            assert_eq!(
                response.headers()[header::STRICT_TRANSPORT_SECURITY],
                "max-age=7"
            );
            assert_eq!(response.headers()[header::RETRY_AFTER], "17");
            assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
            assert_eq!(
                response.headers()[header::SET_COOKIE],
                "probe=value; Secure; HttpOnly"
            );
            assert!(
                response.headers()[header::CONTENT_SECURITY_POLICY]
                    .to_str()?
                    .contains("frame-ancestors 'none'")
            );
            let html = String::from_utf8(
                axum::body::to_bytes(response.into_body(), 100000)
                    .await?
                    .to_vec(),
            )?;
            assert!(html.contains(&format!("lang=\"{lang}\"")));
            assert!(html.contains("id=\"portal-header\""));
            assert!(html.contains("class=\"foot foot-interior\""));
            assert!(html.contains("/static/thais/interior.css"));
            for (method, status, title) in [
                (
                    axum::http::Method::GET,
                    StatusCode::UNAUTHORIZED,
                    if lang == "pl" {
                        "Wymagane logowanie"
                    } else {
                        "Sign-in required"
                    },
                ),
                (
                    axum::http::Method::POST,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    if lang == "pl" {
                        "Wystąpił błąd"
                    } else {
                        "Something went wrong"
                    },
                ),
            ] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method(method)
                            .uri(format!("/{lang}/refused"))
                            .header(header::ACCEPT, "text/html")
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(response.status(), status);
                assert_eq!(response.headers()[header::CONTENT_LANGUAGE], lang);
                assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
                if status == StatusCode::UNAUTHORIZED {
                    assert_eq!(response.headers()[header::WWW_AUTHENTICATE], "Bearer");
                }
                let body = axum::body::to_bytes(response.into_body(), 100000).await?;
                let body = std::str::from_utf8(&body)?;
                assert!(body.contains("id=\"portal-header\""));
                assert!(body.contains(&format!("<h1>{title}</h1>")));
                assert!(!body.contains("private unauthorized detail"));
                assert!(!body.contains("private database detail"));
            }
            let response = app
                .clone()
                .oneshot(Request::get(format!("/{lang}/account/privacy")).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            assert_eq!(
                response.headers()[header::LOCATION],
                format!("/{lang}/login")
            );
            let response = app
                .clone()
                .oneshot(Request::post(format!("/{lang}/account/privacy")).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            let response = app
                .clone()
                .oneshot(Request::get(format!("/{lang}/account/passkeys")).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
        }
        let response = app
            .oneshot(
                Request::get("/api/refused")
                    .header(header::ACCEPT, "application/json")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(!response.headers().contains_key(header::CONTENT_TYPE));
        Ok(())
    }
}

pub(crate) fn ensure_no_store(headers: &mut axum::http::HeaderMap) {
    let no_store = headers
        .get_all(header::CACHE_CONTROL)
        .iter()
        .any(has_no_store);
    if !no_store {
        headers.append(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
    }
}

fn has_no_store(value: &header::HeaderValue) -> bool {
    let mut quoted = false;
    let mut escaped = false;
    value
        .as_bytes()
        .split(|byte| {
            if escaped {
                escaped = false;
                return false;
            }
            match byte {
                b'"' => quoted = !quoted,
                b'\\' if quoted => escaped = true,
                b',' if !quoted => return true,
                _ => {}
            }
            false
        })
        .any(|directive| directive.trim_ascii().eq_ignore_ascii_case(b"no-store"))
}

/// A ticket mutation's conflict reason from the authorized, locked domain check.
#[derive(Clone, Debug)]
pub enum TicketConflict {
    StaleVersion {
        /// Server-built same-origin GET path of the current ticket form.
        recovery_path: String,
    },
    State,
    Moderation,
}
