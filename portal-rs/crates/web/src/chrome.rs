//! Read the existing browser session for presentation without adding a CSRF gate.
use crate::{
    session::{BrowserMutationDeadline, SessionLayer},
    surface::Language,
};
use axum::{
    body::Body,
    extract::{Request, State},
    http::header,
    middleware::Next,
    response::Response,
};
use oteryn_ui::Registry;

/// Startup state: enabled navigation and the existing browser-session configuration.
#[derive(Clone, Debug)]
pub struct Shell {
    pub registry: Registry,
    pub sessions: SessionLayer,
}
/// CSP for portal HTML that only loads same-origin scripts and styles.
pub const PORTAL_CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; font-src 'self'; img-src 'self' data:; connect-src 'self'; form-action 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";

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

/// Unprefixed panel routes can request a locale before their guards run.
fn panel_locale(uri: &axum::http::Uri) -> Option<Language> {
    #[derive(serde::Deserialize)]
    struct LocaleQuery {
        lang: Option<String>,
    }
    if !matches!(
        uri.path(),
        "/admin/media"
            | "/console"
            | "/console/dashboard"
            | "/console/worlds"
            | "/console/nodes"
            | "/console/database"
            | "/admin/store-catalog"
            | "/admin/store-activation"
            | "/admin/payment-review"
            | "/admin/commerce/reconcile"
    ) {
        return None;
    }
    let axum::extract::Query(query) =
        axum::extract::Query::<LocaleQuery>::try_from_uri(uri).ok()?;
    match query.lang.as_deref() {
        Some("pl") => Some(Language::Pl),
        Some("en") => Some(Language::En),
        _ => None,
    }
}

/// Marks a rendered form that includes the Turnstile widget.
#[derive(Clone, Debug)]
pub struct TurnstileCsp(String);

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

/// Install as the outermost application middleware so every module can extract Chrome.
/// Session validation and mutation authorization remain in their existing route layers.
pub async fn middleware(State(shell): State<Shell>, request: Request, next: Next) -> Response {
    with_chrome(shell, request, next, None, |_| {}).await
}

/// Customize the rendered navigation before any handler extracts the shared shell.
pub async fn with_chrome(
    shell: Shell,
    mut request: Request,
    next: Next,
    language: Option<crate::surface::Language>,
    customize: impl Fn(&mut oteryn_ui::Chrome),
) -> Response {
    if request.uri().path().starts_with("/static/")
        || !crate::surface::browser_path(request.uri().path())
    {
        return next.run(request).await;
    }
    let language = language
        .or_else(|| panel_locale(request.uri()))
        .unwrap_or_else(|| crate::surface::request_language(&request));
    request.extensions_mut().insert(language);
    let lang = language.code();
    let browser_navigation = request.method() == axum::http::Method::GET
        && !request.uri().path().starts_with("/api/")
        && !request.uri().path().starts_with("/internal/")
        && request
            .headers()
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("text/html"));
    let deadline = request
        .extensions()
        .get::<BrowserMutationDeadline>()
        .copied();
    let anonymous = (oteryn_ui::Account::Anonymous, None);
    let (account, account_id) = if request.method() == axum::http::Method::POST
        && request.uri().path() == "/admin/media"
    {
        // Upload authorization owns the initial session lookup and its deadline.
        anonymous
    } else if let Some(read_deadline) = request
        .extensions()
        .get::<crate::BoundedBrowserRead>()
        .copied()
    {
        match crate::session::bounded_chrome_account(&shell.sessions, &mut request, read_deadline)
            .await
        {
            Ok(account) => account,
            Err(_) => {
                return axum::response::IntoResponse::into_response(
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                );
            }
        }
    } else {
        let account = crate::session::chrome_account(&shell.sessions, &mut request);
        match deadline {
            Some(deadline) => deadline.within(account).await.unwrap_or(anonymous),
            None => account.await,
        }
    };
    let uri = request.uri().clone();
    let path = uri.path();
    let local = path
        .strip_prefix("/pl/")
        .or_else(|| path.strip_prefix("/en/"))
        .unwrap_or(path.trim_start_matches('/'));
    if matches!(*request.method(), axum::http::Method::GET | axum::http::Method::HEAD)
        && matches!(account, oteryn_ui::Account::Anonymous)
        // The passkey page doubles as the anonymous passkey sign-in ceremony.
        && local != "account/passkeys"
        && (local == "account"
            || local.starts_with("account/")
            || local.starts_with("panel/")
            || local.starts_with("support/tickets")
            || local.starts_with("support/reports")
            || matches!(local, "pass" | "atlas/places"))
    {
        use axum::response::IntoResponse;
        return axum::response::Redirect::to(&format!("/{lang}/login")).into_response();
    }
    let staff_dashboard = if browser_navigation
        && let (Some(id), Some(staff)) = (account_id, request.extensions().get::<StaffDashboard>())
        && (staff.allows)(id).await
    {
        Some(
            if shell
                .registry
                .staff_host
                .as_ref()
                .is_some_and(|host| crate::staff_host::matches(request.headers(), host))
            {
                "/admin".to_owned()
            } else {
                staff.url.clone()
            },
        )
    } else {
        None
    };
    let mut chrome = shell.registry.chrome(lang, request.uri().path(), account);
    chrome.staff_dashboard = staff_dashboard;
    if matches!(local, "login" | "mfa/login")
        && let Some(host) = &shell.registry.staff_host
        && crate::staff_host::dashboard_return_requested(
            request.uri().query(),
            request.headers(),
            host,
        )
    {
        chrome.alternate_url = format!(
            "/{}{}",
            chrome.alternate_lang,
            crate::staff_host::DASHBOARD_LOGIN_PATH
        );
    }
    if let (Some(id), Some(links)) = (account_id, request.extensions().get::<Vec<OwnerLink>>()) {
        for rule in links {
            let url = format!("/{lang}/{}", rule.route);
            let Some(index) = chrome
                .player_navigation
                .iter()
                .position(|link| link.url == url)
            else {
                continue;
            };
            let allowed = (rule.allows)(id, request.headers());
            let allowed = match deadline {
                Some(deadline) => deadline.within(allowed).await.unwrap_or(false),
                None => allowed.await,
            };
            if !allowed {
                chrome.player_navigation.remove(index);
            }
        }
    }
    let browser_method = matches!(
        request.method(),
        &axum::http::Method::GET | &axum::http::Method::POST
    );
    let browser = !crate::surface::oauth_protocol_path(path)
        && crate::surface::error_representation(request.headers())
            == crate::surface::ErrorRepresentation::Html;
    customize(&mut chrome);
    request.extensions_mut().insert(chrome.clone());
    let mut response = next.run(request).await;
    // Range offsets describe the original representation.
    if response.status() == axum::http::StatusCode::PARTIAL_CONTENT
        || response.headers().contains_key(header::CONTENT_RANGE)
    {
        return response;
    }
    let ticket_conflict = response.extensions().get::<TicketConflict>();
    if browser
        && (browser_method || ticket_conflict.is_some())
        && (response.status().is_client_error() || response.status().is_server_error())
    {
        let html = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/html"));
        if !html {
            let status = response.status();
            let mut replacement = match (status, ticket_conflict) {
                (
                    axum::http::StatusCode::CONFLICT,
                    Some(TicketConflict::StaleVersion { recovery_path }),
                ) => oteryn_ui::stale_form(&chrome, recovery_path),
                (axum::http::StatusCode::CONFLICT, Some(TicketConflict::State)) => {
                    oteryn_ui::error_with_message(
                        &chrome,
                        status,
                        &chrome.text("error-409-ticket-state-description"),
                    )
                }
                _ => oteryn_ui::error(&chrome, status),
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
            ensure_no_store(replacement.headers_mut());
            replacement
                .headers_mut()
                .entry(header::CONTENT_LANGUAGE)
                .or_insert(header::HeaderValue::from_static(lang));
            response = replacement;
        }
    }
    if response.status() == axum::http::StatusCode::SERVICE_UNAVAILABLE {
        ensure_no_store(response.headers_mut());
    }
    let mut response = wrap_document(response, &shell.registry, path, &chrome, customize).await;
    if response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/html"))
        && let Some(policy) = response
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok())
        && let Ok(value) = shell_asset_policy(policy).parse()
    {
        response
            .headers_mut()
            .insert(header::CONTENT_SECURITY_POLICY, value);
    }
    response
}

/// A ticket mutation's conflict reason from the authorized, locked domain check.
#[derive(Clone, Debug)]
pub enum TicketConflict {
    StaleVersion {
        /// Server-built same-origin GET path of the current ticket form.
        recovery_path: String,
    },
    State,
}

fn is_html(response: &Response) -> bool {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/html"))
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

/// Render a service refusal outside request deadlines without a session lookup.
pub async fn unavailable_response(
    State(registry): State<Registry>,
    request: Request,
    next: Next,
) -> Response {
    let browser = accepts_html(&request);
    let lang = crate::surface::request_language(&request).code();
    let path = browser.then(|| request.uri().path().to_owned());
    let mut response = next.run(request).await;
    if response.status() == axum::http::StatusCode::SERVICE_UNAVAILABLE {
        if let Some(path) = path
            && !is_html(&response)
        {
            let chrome = registry.chrome(lang, &path, oteryn_ui::Account::Anonymous);
            let mut replacement = oteryn_ui::error(&chrome, response.status());
            for name in [
                header::CACHE_CONTROL,
                header::RETRY_AFTER,
                header::SET_COOKIE,
                header::VARY,
                header::CONTENT_LANGUAGE,
                header::CONTENT_SECURITY_POLICY,
            ] {
                for value in response.headers().get_all(&name) {
                    replacement.headers_mut().append(&name, value.clone());
                }
            }
            ensure_no_store(replacement.headers_mut());
            return replacement;
        }
        ensure_no_store(response.headers_mut());
    }
    response
}

/// Whether this request expects the shared browser document.
pub fn accepts_html(request: &Request) -> bool {
    request.method() == axum::http::Method::GET
        && !request.uri().path().starts_with("/api/")
        && !request.uri().path().starts_with("/internal/")
        && request
            .headers()
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("text/html"))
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

fn allows_same_origin(policy: &str, directives: &[&str]) -> bool {
    directives
        .iter()
        .find_map(|name| {
            policy.split(';').find_map(|directive| {
                let mut tokens = directive.split_ascii_whitespace();
                (tokens.next()? == *name).then_some(tokens)
            })
        })
        .is_none_or(|mut sources| sources.any(|source| source == "'self'"))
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
        .all(|value| {
            value.to_str().is_ok_and(|policy| {
                allows_same_origin(policy, &["script-src-elem", "script-src", "default-src"])
                    && allows_same_origin(policy, &["connect-src", "default-src"])
            })
        });
    let (mut parts, body) = response.into_parts();
    let bytes = match crate::decoration::buffer(body, WRAP_LIMIT, None).await {
        Ok(bytes) => bytes,
        Err(body) => return Response::from_parts(parts, body),
    };
    let wrapped = std::str::from_utf8(&bytes).ok().and_then(|page| {
        let lang = document_locale(page);
        let localized = lang.filter(|lang| *lang != chrome.lang).map(|lang| {
            let mut localized = registry.chrome(lang, path, chrome.account.clone());
            customize(&mut localized);
            localized
        });
        let shell = oteryn_ui::shell_parts(localized.as_ref().unwrap_or(chrome))
            .and_then(|(top, bottom)| inject(page, &top, &bottom));
        if status_notices {
            return shell.map(|page| (page, lang));
        }
        if let Some(page) = shell {
            Some((page.replace(STATUS_NOTICE_SCRIPT, ""), lang))
        } else if page.contains(STATUS_NOTICE_SCRIPT) {
            Some((page.replace(STATUS_NOTICE_SCRIPT, ""), None))
        } else {
            None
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
    let (before, rest) = page.split_once("<html")?;
    if before.contains("<body") {
        return None;
    }
    let (tag, _) = rest.split_once('>')?;
    tag.split_ascii_whitespace()
        .find_map(|attribute| match attribute {
            "lang=\"pl\"" | "lang='pl'" => Some("pl"),
            "lang=\"en\"" | "lang='en'" => Some("en"),
            _ => None,
        })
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
    let html_tag = without_attribute(&page[html_open..html_end], "data-theme");
    let body_tag = &page[body_open..body_end];
    if has_shell_classes(body_tag) {
        return None;
    }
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
        "{}{html_tag} data-theme=\"dark\">{head}{body_tag}>{header}<div class=\"op-shell__page\"{target}>{}</div>{footer}{}",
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
        assert!(out.contains(
            "components.css\"><link rel=\"stylesheet\" href=\"/static/css/home.css\"></head>"
        ));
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
                "/{lang}/account/privacy",
                get(|| async { StatusCode::FORBIDDEN }).post(|| async { StatusCode::FORBIDDEN }),
            )
            .route("/{lang}/account/passkeys", get(|| async { StatusCode::OK }))
            .layer(axum::middleware::from_fn_with_state(
                Shell {
                    registry: Registry::default(),
                    sessions: SessionLayer::new(pool),
                },
                middleware,
            ));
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

    #[tokio::test]
    async fn anonymous_head_uses_the_same_localized_gate_as_get()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool =
            sqlx::postgres::PgPoolOptions::new().connect_lazy("postgresql://localhost/unused")?;
        let site = Router::new()
            .route(
                "/{lang}/account/sessions",
                get(|| async { StatusCode::NO_CONTENT }),
            )
            .layer(axum::middleware::from_fn_with_state(
                Shell {
                    registry: Registry::default(),
                    sessions: SessionLayer::new(pool),
                },
                middleware,
            ));
        for lang in ["en", "pl"] {
            for method in [axum::http::Method::GET, axum::http::Method::HEAD] {
                let response = site
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method(method)
                            .uri(format!("/{lang}/account/sessions"))
                            .body(Body::empty())?,
                    )
                    .await?;
                assert_eq!(response.status(), StatusCode::SEE_OTHER);
                assert_eq!(
                    response.headers()[header::LOCATION],
                    format!("/{lang}/login")
                );
                assert!(
                    axum::body::to_bytes(response.into_body(), 0)
                        .await?
                        .is_empty()
                );
            }
        }
        Ok(())
    }
}
