//! Published pages and staff editorial workflows. Unknown publication state is never public.
use askama::Template;
use axum::{
    Extension, Router,
    extract::{Path, Query, State},
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Deserialize;
use sqlx::{PgPool, Row};
use url::Url;
pub mod legal;
mod staff;
#[cfg(test)]
mod tests;
pub use staff::{LegalEdition, configured_router, publish_legal_edition, staff_router};

const MAX_SLUG_LENGTH: usize = 160;
const FAQ_PREFIX: &str = "faq-";

pub(crate) fn reserved(slug: &str) -> bool {
    matches!(
        slug,
        "rules"
            | "terms-of-service"
            | "privacy-policy"
            | "cookie-policy"
            | "server-information"
            | "report-a-bug"
            | "getting-started"
            | "support"
    )
}
pub(crate) fn legal(slug: &str) -> bool {
    matches!(
        slug,
        "terms-of-service" | "privacy-policy" | "cookie-policy"
    )
}
pub(crate) fn valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= MAX_SLUG_LENGTH
        && slug.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}
pub(crate) fn faq_page_slug(slug: &str) -> Option<String> {
    (valid_slug(slug) && slug.len() <= MAX_SLUG_LENGTH - FAQ_PREFIX.len())
        .then(|| format!("{FAQ_PREFIX}{slug}"))
}
pub(crate) fn text(lang: &str, key: &str) -> String {
    use fluent_bundle::{FluentResource, concurrent::FluentBundle};
    use std::sync::LazyLock;
    type Catalogue = FluentBundle<FluentResource>;

    fn load(lang: unic_langid::LanguageIdentifier, source: &str) -> Option<Catalogue> {
        let mut bundle = FluentBundle::new_concurrent(vec![lang]);
        bundle
            .add_resource(FluentResource::try_new(source.to_owned()).ok()?)
            .ok()?;
        Some(bundle)
    }

    static EN: LazyLock<Option<Catalogue>> = LazyLock::new(|| {
        load(
            unic_langid::langid!("en"),
            include_str!("../../../templates/pages/en.ftl"),
        )
    });
    static PL: LazyLock<Option<Catalogue>> = LazyLock::new(|| {
        load(
            unic_langid::langid!("pl"),
            include_str!("../../../templates/pages/pl.ftl"),
        )
    });
    (if lang == "en" { &EN } else { &PL })
        .as_ref()
        .and_then(|bundle| {
            let pattern = bundle.get_message(key)?.value()?;
            Some(
                bundle
                    .format_pattern(pattern, None, &mut vec![])
                    .into_owned(),
            )
        })
        .unwrap_or_default()
}
#[derive(Template)]
#[template(path = "pages/editorial.html", config = "src/pages/askama.toml")]
struct Page {
    lang: String,
    title: String,
    body: String,
    version: String,
    draft_notice: String,
    unpublished_notice: String,
    preview_notice: String,
    ticket_notice: String,
    tickets_label: String,
    password_label: String,
    faq_label: String,
}
#[derive(Clone, Copy, Default)]
struct PublicActions {
    login: bool,
    tickets: bool,
    worlds: bool,
    password_reset: bool,
}

impl PublicActions {
    fn configured() -> Self {
        Self {
            login: oteryn_identity::login::enabled(),
            password_reset: oteryn_identity::reset::DeliveryKey::configured_for_browser().is_some(),
            tickets: tickets_enabled(),
            worlds: std::env::var("PORTAL_WORLDS_ENABLED").as_deref() == Ok("true")
                && std::env::var("PORTAL_WORLDS_FRESHNESS_SECONDS").map_or(true, |value| {
                    value.parse::<u64>().is_ok_and(|seconds| seconds > 0)
                }),
        }
    }

    /// Resolve the destination against the viewed page; other origins are not gated.
    fn allows(self, href: &str, signup_available: bool, page_url: Option<&Url>) -> bool {
        let target = match page_url {
            Some(page) => match page.join(href) {
                Ok(target) if target.origin() == page.origin() => Some(target),
                _ => return true,
            },
            None => None,
        };
        let path = target.as_ref().map_or_else(|| href_path(href), Url::path);
        let local = local_path(path);
        if is_ticket_path(path) {
            self.tickets
        } else if local == "worlds" || local.starts_with("worlds/") {
            self.worlds
        } else if local == "forgot-password" {
            self.password_reset
        } else if local == "register" {
            signup_available
        } else if local == "login" {
            self.login
        } else {
            true
        }
    }
}

fn href_path(href: &str) -> &str {
    href.split(['?', '#']).next().unwrap_or_default()
}

fn local_path(path: &str) -> &str {
    path.strip_prefix("/en/")
        .or_else(|| path.strip_prefix("/pl/"))
        .or_else(|| path.strip_prefix('/'))
        .unwrap_or(path)
}

fn tickets_enabled() -> bool {
    std::env::var("OTERYN_SUPPORT_TICKETS").as_deref() == Ok("true")
}

fn is_ticket_path(path: &str) -> bool {
    let path = local_path(path);
    ["support/tickets", "admin/support/tickets"]
        .into_iter()
        .any(|base| {
            path == base
                || path
                    .strip_prefix(base)
                    .is_some_and(|suffix| suffix.starts_with('/'))
        })
}

/// Resolve the destination against the page being viewed so relative, dot-segment
/// and same-origin absolute links are recognised like root-relative ones.
fn is_ticket_destination(href: &str, page_url: Option<&Url>) -> bool {
    match page_url {
        Some(page) => page
            .join(href)
            .is_ok_and(|target| target.origin() == page.origin() && is_ticket_path(target.path())),
        None => is_ticket_path(href_path(href)),
    }
}

#[derive(Clone)]
struct PublicPages {
    pool: PgPool,
    actions: PublicActions,
    origin: Option<Url>,
}

pub fn router(pool: PgPool) -> Router {
    router_with_actions(pool, PublicActions::configured())
}

fn configured_origin() -> Option<Url> {
    let origin = std::env::var("OTERYN_PUBLIC_ORIGIN")
        .unwrap_or_else(|_| "http://localhost:3000".to_owned());
    Url::parse(&origin).ok()
}

fn router_with_actions(pool: PgPool, actions: PublicActions) -> Router {
    let origin = configured_origin();
    let mut app = Router::new();
    for lang in ["pl", "en"] {
        app = app.route(&format!("/{lang}/pages/{{slug}}"), get(custom));
        app = app
            .route(
                &format!("/{lang}/faq"),
                get(
                    move |State(state): State<PublicPages>, Query(query)| async move {
                        faq_index(&state.pool, lang, query).await
                    },
                ),
            )
            .route(
                &format!("/{lang}/faq/{{slug}}"),
                get(
                    move |State(state): State<PublicPages>,
                          Path(slug): Path<String>,
                          chrome: Option<Extension<oteryn_ui::Chrome>>,
                          uri: Uri| async move {
                        let Some(page_slug) = faq_page_slug(&slug) else {
                            return StatusCode::NOT_FOUND.into_response();
                        };
                        show_page(&state, lang, &page_slug, chrome, uri).await
                    },
                ),
            );
        app = app.route(
            &format!("/{lang}/start"),
            get(
                move |State(state): State<PublicPages>,
                      chrome: Option<Extension<oteryn_ui::Chrome>>,
                      uri: Uri| async move {
                    show_page(&state, lang, "getting-started", chrome, uri).await
                },
            ),
        );
        for (route, slug) in [
            ("rules", "rules"),
            ("help", "support"),
            ("support", "support"),
            ("legal/terms", "terms-of-service"),
            ("legal/privacy", "privacy-policy"),
            ("legal/cookies", "cookie-policy"),
            ("server-information", "server-information"),
            ("support/report-a-bug", "report-a-bug"),
        ] {
            app = app.route(
                &format!("/{lang}/{route}"),
                get(
                    move |State(state): State<PublicPages>,
                          chrome: Option<Extension<oteryn_ui::Chrome>>,
                          uri: Uri| async move {
                        show_page(&state, lang, slug, chrome, uri).await
                    },
                ),
            );
        }
    }
    app.with_state(PublicPages {
        pool,
        actions,
        origin,
    })
    .layer(axum::middleware::from_fn(public_headers))
}

#[derive(Deserialize)]
struct FaqQuery {
    #[serde(default)]
    page: u32,
}

#[derive(Template)]
#[template(path = "pages/faq.html", config = "src/pages/askama.toml")]
struct FaqIndex<'a> {
    lang: &'a str,
    title: String,
    empty: String,
    previous_label: String,
    next_label: String,
    previous: Option<u32>,
    next: Option<u32>,
    groups: Vec<FaqGroup>,
}

struct FaqGroup {
    heading: String,
    entries: Vec<(String, String)>,
}

/// Headings in display order. The query in [`faq_index`] numbers the topics.
const FAQ_TOPICS: [&str; 7] = [
    "faq-topic-account",
    "faq-topic-characters",
    "faq-topic-bazaar",
    "faq-topic-payments",
    "faq-topic-game",
    "faq-topic-technical",
    "faq-topic-help",
];

/// Splits questions sorted by topic into one group per topic.
fn faq_groups(lang: &str, entries: &[(i32, String, String)]) -> Vec<FaqGroup> {
    FAQ_TOPICS
        .iter()
        .zip(0_i32..)
        .filter_map(|(heading, topic)| {
            let entries: Vec<_> = entries
                .iter()
                .filter(|entry| entry.0 == topic)
                .map(|(_, slug, question)| (slug.clone(), question.clone()))
                .collect();
            (!entries.is_empty()).then(|| FaqGroup {
                heading: text(lang, heading),
                entries,
            })
        })
        .collect()
}

async fn faq_index(pool: &PgPool, lang: &str, query: FaqQuery) -> Response {
    const PAGE_SIZE: u32 = 100;
    const MAX_PAGE: u32 = 1_000;
    if query.page > MAX_PAGE {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let result = sqlx::query_as::<_, (i32, String, String)>(
        "SELECT CASE split_part(p.slug, '-', 2)
                    WHEN 'account' THEN 0
                    WHEN 'character' THEN 1
                    WHEN 'bazaar' THEN 2
                    WHEN 'coins' THEN 3
                    WHEN 'premium' THEN 3
                    WHEN 'game' THEN 4
                    WHEN 'client' THEN 5
                    ELSE 6
                END AS topic, substring(p.slug FROM 5), e.title
           FROM pages p
           JOIN editorial_pages e ON e.page_id = p.id
           JOIN editorial_pages source ON source.page_id = p.id AND source.locale = 'en'
          WHERE p.slug LIKE 'faq-%' AND e.locale = $1
            AND e.published_at <= now() AND source.published_at <= now()
            AND (e.expires_at IS NULL OR now() < e.expires_at)
            AND (source.expires_at IS NULL OR now() < source.expires_at)
            AND (e.locale = 'en' OR e.source_revision = source.revision)
          ORDER BY topic, p.slug LIMIT $2 OFFSET $3",
    )
    .bind(lang)
    .bind(i64::from(PAGE_SIZE + 1))
    .bind(i64::from(query.page) * i64::from(PAGE_SIZE))
    .fetch_all(pool)
    .await;
    let Ok(mut entries) = result else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    if query.page != 0 && entries.is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let more = entries.len() > PAGE_SIZE as usize && query.page < MAX_PAGE;
    entries.truncate(PAGE_SIZE as usize);
    oteryn_web::render(&FaqIndex {
        lang,
        title: text(lang, "faq-title"),
        empty: text(lang, "faq-empty"),
        previous_label: text(lang, "faq-previous"),
        next_label: text(lang, "faq-next"),
        previous: query.page.checked_sub(1),
        next: more.then_some(query.page + 1),
        groups: faq_groups(lang, &entries),
    })
}

async fn custom(
    State(state): State<PublicPages>,
    Path(slug): Path<String>,
    chrome: Option<Extension<oteryn_ui::Chrome>>,
    uri: Uri,
) -> Response {
    if !valid_slug(&slug) || reserved(&slug) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let lang = if uri.path().starts_with("/en/") {
        "en"
    } else {
        "pl"
    };
    show_page(&state, lang, &slug, chrome, uri).await
}
#[derive(Template)]
#[template(path = "pages/start.html", config = "src/pages/askama.toml")]
struct StartPage {
    chrome: oteryn_ui::Chrome,
    title: String,
    body: String,
    ticket_notice: String,
}

fn fallback_label(lang: &str, key: &str, available: bool) -> String {
    if available {
        text(lang, key)
    } else {
        String::new()
    }
}

async fn show_page(
    state: &PublicPages,
    lang: &str,
    slug: &str,
    chrome: Option<Extension<oteryn_ui::Chrome>>,
    uri: Uri,
) -> Response {
    // Relative destinations resolve against the route being viewed, including page aliases.
    let page_url = state.origin.clone().map(|mut url| {
        url.set_path(uri.path());
        url
    });
    let signed_in = chrome
        .as_ref()
        .is_some_and(|chrome| matches!(chrome.account, oteryn_ui::Account::SignedIn { .. }));
    let tickets_need_session = state.actions.tickets && !state.actions.login && !signed_in;
    let actions = PublicActions {
        tickets: state.actions.tickets && !tickets_need_session,
        ..state.actions
    };
    let result = sqlx::query("SELECT e.title,e.body,COALESCE(e.legal_version,'') AS version,COALESCE(e.legal_effective_date::text,'') AS effective FROM pages p JOIN editorial_pages e ON e.page_id=p.id JOIN editorial_pages source ON source.page_id=p.id AND source.locale='en' WHERE p.slug=$1 AND e.locale=$2 AND e.published_at<=now() AND source.published_at<=now() AND (e.expires_at IS NULL OR now()<e.expires_at) AND (source.expires_at IS NULL OR now()<source.expires_at) AND (e.locale='en' OR e.source_revision=source.revision) AND (p.slug NOT IN ('terms-of-service','privacy-policy','cookie-policy') OR (e.legal_version IS NOT NULL AND e.legal_effective_date IS NOT NULL))").bind(slug).bind(lang).fetch_optional(&state.pool).await;
    let nav_title = match slug {
        "rules" => Some("shell-rules"),
        "server-information" => Some("shell-server"),
        "terms-of-service" => Some("shell-terms"),
        _ => None,
    };
    let unpublished = matches!(&result, Ok(None));
    let help_links = unpublished && matches!(slug, "support" | "report-a-bug");
    let (status, title, body, ticket_removed, version, draft_notice) = match result {
        Ok(Some(row)) => {
            let body: String = row.get("body");
            let title: String = row.get("title");
            let version: String = row.get("version");
            let draft_notice = legal_notice(lang, slug, &version, &title, &body);
            let (rendered, ticket_removed) = match slug {
                "support" | "report-a-bug" | "server-information" | "faq-account-access"
                | "faq-ticket-replies" | "getting-started" => {
                    let fallback = match slug {
                        "getting-started" if !state.actions.login => "start-without-login",
                        "server-information" if !state.actions.worlds => "server-without-worlds",
                        "faq-account-access" if !state.actions.password_reset => "faq-mfa-recovery",
                        "support" | "report-a-bug" | "faq-ticket-replies"
                            if tickets_need_session =>
                        {
                            "help-tickets-sign-in-unavailable"
                        }
                        _ => "",
                    };
                    render_public_markdown(
                        &body,
                        actions,
                        lang,
                        &text(lang, fallback),
                        chrome
                            .as_ref()
                            .is_some_and(|chrome| chrome.registration_mounted),
                        page_url.as_ref(),
                    )
                }
                // Legal and generic pages keep their full text and lose only
                // links to unavailable actions.
                _ => render_markdown_with_actions(
                    &body,
                    actions,
                    chrome
                        .as_ref()
                        .is_some_and(|chrome| chrome.registration_mounted),
                    page_url.as_ref(),
                ),
            };
            (
                StatusCode::OK,
                title,
                rendered,
                ticket_removed,
                edition_line(&version, &row.get::<String, _>("effective")),
                draft_notice,
            )
        }
        Ok(None) => (
            if reserved(slug) {
                StatusCode::OK
            } else {
                StatusCode::NOT_FOUND
            },
            text(
                lang,
                if help_links {
                    slug
                } else if reserved(slug) {
                    "not-published"
                } else {
                    "unavailable"
                },
            ),
            if help_links && tickets_need_session {
                render_markdown(&text(lang, "help-tickets-sign-in-unavailable"))
            } else {
                String::new()
            },
            false,
            String::new(),
            String::new(),
        ),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let ticket_notice = if !state.actions.tickets && ticket_removed {
        text(lang, "faq-tickets-unavailable")
    } else {
        String::new()
    };
    if slug == "getting-started" && status == StatusCode::OK {
        let chrome = chrome.map(|Extension(chrome)| chrome).unwrap_or_else(|| {
            oteryn_ui::Registry::default().chrome(
                lang,
                &format!("/{lang}/start"),
                oteryn_ui::Account::Anonymous,
            )
        });
        let title = if body.is_empty() {
            chrome.text("thais-nav-start")
        } else {
            title
        };
        return oteryn_web::render(&StartPage {
            chrome,
            title,
            body,
            ticket_notice,
        });
    }
    let mut response = oteryn_web::render(&Page {
        lang: lang.to_owned(),
        title: match (unpublished, nav_title) {
            (true, Some(key)) => oteryn_ui::text(lang, key),
            _ => title,
        },
        body,
        version,
        draft_notice,
        unpublished_notice: if unpublished && nav_title.is_some() {
            text(lang, "not-published")
        } else {
            String::new()
        },
        preview_notice: String::new(),
        ticket_notice,
        tickets_label: fallback_label(lang, "help-tickets", help_links && actions.tickets),
        password_label: fallback_label(
            lang,
            "help-password",
            help_links && state.actions.password_reset,
        ),
        faq_label: if slug.starts_with(FAQ_PREFIX) {
            text(lang, "faq-back")
        } else {
            String::new()
        },
    });
    if response.status() == StatusCode::OK {
        *response.status_mut() = status;
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

fn legal_notice(lang: &str, slug: &str, version: &str, title: &str, body: &str) -> String {
    if legal(slug)
        && oteryn_identity::consents::inspect_legal_edition(version, title, body)
            .needs_operator_update()
    {
        text(lang, "operator-draft")
    } else {
        String::new()
    }
}

fn edition_line(version: &str, effective: &str) -> String {
    format!("{version} {effective}").trim().to_owned()
}

fn render_markdown(markdown: &str) -> String {
    let mut html = String::new();
    pulldown_cmark::html::push_html(&mut html, pulldown_cmark::Parser::new(markdown));
    ammonia::clean(&html)
}

fn render_markdown_with_tickets(
    markdown: &str,
    tickets_enabled: bool,
    page_url: Option<&Url>,
) -> (String, bool) {
    let mut html = String::new();
    pulldown_cmark::html::push_html(&mut html, pulldown_cmark::Parser::new(markdown));
    sanitize_editorial_links(&html, page_url, move |href, page_url| {
        tickets_enabled || !is_ticket_destination(href, page_url)
    })
}

/// Render the whole edition and strip only hrefs to unavailable actions, so
/// legal and generic copy never loses a paragraph or list item.
fn render_markdown_with_actions(
    markdown: &str,
    actions: PublicActions,
    signup_available: bool,
    page_url: Option<&Url>,
) -> (String, bool) {
    let mut html = String::new();
    pulldown_cmark::html::push_html(&mut html, pulldown_cmark::Parser::new(markdown));
    sanitize_editorial_links(&html, page_url, move |href, page_url| {
        actions.allows(href, signup_available, page_url)
    })
}

fn sanitize_editorial_links(
    html: &str,
    page_url: Option<&Url>,
    allows: impl Fn(&str, Option<&Url>) -> bool + Send + Sync + 'static,
) -> (String, bool) {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let removed = Arc::new(AtomicBool::new(false));
    let captured = Arc::clone(&removed);
    let page_url = page_url.cloned();
    let html = ammonia::Builder::default()
        .attribute_filter(move |tag, attribute, value| {
            if attribute == "href" && !allows(value, page_url.as_ref()) {
                if tag == "a" && is_ticket_destination(value, page_url.as_ref()) {
                    captured.store(true, Ordering::Relaxed);
                }
                return None;
            }
            Some(value.into())
        })
        .clean(html)
        .to_string();
    (html, removed.load(Ordering::Relaxed))
}

/// Omit instructions containing a disabled action at the paragraph or list
/// item boundary. Keep the stored edition intact so enabling the route restores
/// the same copy. Restore an available recovery link separately when a ticket
/// instruction takes it out of the page. Strip disabled hrefs from inline HTML.
fn render_public_markdown(
    markdown: &str,
    actions: PublicActions,
    lang: &str,
    fallback: &str,
    signup_available: bool,
    page_url: Option<&Url>,
) -> (String, bool) {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};

    let mut events = Vec::new();
    let mut blocks = Vec::new();
    let mut ticket_blocks = Vec::new();
    let mut omitted = false;
    let mut omitted_ticket = false;
    for event in Parser::new(markdown) {
        match &event {
            Event::Start(Tag::Paragraph | Tag::Item) => {
                blocks.push((events.len(), false));
            }
            Event::Start(Tag::Link { dest_url, .. })
                if !actions.allows(dest_url, signup_available, page_url) =>
            {
                if let Some((_, blocked)) = blocks.last_mut() {
                    *blocked = true;
                }
            }
            Event::End(TagEnd::Paragraph | TagEnd::Item) => {
                if let Some((start, true)) = blocks.pop() {
                    let contains_ticket = !actions.tickets
                        && events[start..].iter().any(|event| {
                            matches!(event, Event::Start(Tag::Link { dest_url, .. })
                            if is_ticket_destination(dest_url, page_url))
                        });
                    omitted_ticket |= contains_ticket;
                    if actions.password_reset && contains_ticket {
                        ticket_blocks.extend(events.drain(start..));
                        ticket_blocks.push(event);
                    } else {
                        events.truncate(start);
                    }
                    omitted = true;
                    continue;
                }
            }
            _ => {}
        }
        events.push(event);
    }

    if omitted {
        events.extend(Parser::new(fallback));
    }
    let mut html = String::new();
    pulldown_cmark::html::push_html(&mut html, events.into_iter());
    let (mut rendered, stripped_ticket) =
        sanitize_editorial_links(&html, page_url, move |href, page_url| {
            actions.allows(href, signup_available, page_url)
        });
    if !ticket_blocks.is_empty() {
        let mut discarded = String::new();
        pulldown_cmark::html::push_html(&mut discarded, ticket_blocks.into_iter());
        if has_password_reset_link(&discarded) && !has_password_reset_link(&rendered) {
            rendered.push_str(&render_markdown(&format!(
                "[{}](/{lang}/forgot-password)",
                text(lang, "help-password")
            )));
        }
    }
    (rendered, omitted_ticket || stripped_ticket)
}

fn has_password_reset_link(html: &str) -> bool {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    // Inspect the same sanitized hrefs for Markdown and inline HTML links.
    let found = Arc::new(AtomicBool::new(false));
    let capture = Arc::clone(&found);
    ammonia::Builder::default()
        .attribute_filter(move |tag, attr, value| {
            if tag == "a" && attr == "href" && local_path(href_path(value)) == "forgot-password" {
                capture.store(true, Ordering::Relaxed);
            }
            Some(value.into())
        })
        .clean(html);
    found.load(Ordering::Relaxed)
}

pub(crate) async fn public_headers(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let lang = if request.uri().path().starts_with("/en/") {
        "en"
    } else {
        "pl"
    };
    let mut response = next.run(request).await;
    for (name, value) in [
        (
            "content-security-policy",
            "default-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'",
        ),
        ("x-content-type-options", "nosniff"),
        (
            "strict-transport-security",
            "max-age=63072000; includeSubDomains",
        ),
        ("referrer-policy", "strict-origin-when-cross-origin"),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=()",
        ),
        ("content-language", lang),
        ("cache-control", "no-store"),
    ] {
        response
            .headers_mut()
            .insert(name, axum::http::HeaderValue::from_static(value));
    }
    response
}
