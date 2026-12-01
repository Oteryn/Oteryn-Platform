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
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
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
    help_links: bool,
    ticket_action: bool,
    ticket_notice: String,
    tickets_label: String,
    password_label: String,
    faq_label: String,
}

#[derive(Clone)]
enum TicketLinks {
    Enabled,
    Disabled(Option<Url>),
}

impl TicketLinks {
    fn configured() -> Self {
        if std::env::var("OTERYN_SUPPORT_TICKETS").as_deref() == Ok("true") {
            return Self::Enabled;
        }
        let origin = std::env::var("OTERYN_PUBLIC_ORIGIN")
            .ok()
            .and_then(|origin| Url::parse(&origin).ok())
            .filter(|origin| matches!(origin.scheme(), "http" | "https"))
            .or_else(|| Url::parse("http://localhost:3000").ok());
        Self::Disabled(origin)
    }

    fn render(&self, markdown: &str, lang: &str, uri: &Uri) -> (String, String) {
        let base = match self {
            Self::Enabled => None,
            Self::Disabled(origin) => origin.clone().map(|mut base| {
                base.set_path(uri.path());
                base
            }),
        };
        let (html, ticket_link_removed) = render_markdown(markdown, base);
        let notice = if ticket_link_removed {
            text(lang, "tickets-unavailable")
        } else {
            String::new()
        };
        (html, notice)
    }
}

pub fn router(pool: PgPool) -> Router {
    public_routes(pool, TicketLinks::configured())
}

fn public_routes(pool: PgPool, ticket_links: TicketLinks) -> Router {
    let mut app = Router::new();
    for lang in ["pl", "en"] {
        app = app.route(&format!("/{lang}/pages/{{slug}}"), get(custom));
        app = app
            .route(
                &format!("/{lang}/faq"),
                get(move |State(pool): State<PgPool>, Query(query)| async move {
                    faq_index(&pool, lang, query).await
                }),
            )
            .route(
                &format!("/{lang}/faq/{{slug}}"),
                get(
                    move |State(pool): State<PgPool>,
                          Extension(tickets): Extension<TicketLinks>,
                          Path(slug): Path<String>,
                          uri: Uri| async move {
                        if !valid_slug(&slug) || slug.len() > MAX_SLUG_LENGTH - FAQ_PREFIX.len() {
                            return StatusCode::NOT_FOUND.into_response();
                        }
                        show(&pool, lang, &format!("{FAQ_PREFIX}{slug}"), &tickets, &uri).await
                    },
                ),
            );
        app = app.route(
            &format!("/{lang}/start"),
            get(
                move |State(pool): State<PgPool>,
                      Extension(tickets): Extension<TicketLinks>,
                      uri: Uri,
                      chrome: Option<Extension<oteryn_ui::Chrome>>| async move {
                    show_page(
                        &pool,
                        lang,
                        "getting-started",
                        &tickets,
                        &uri,
                        chrome.map(|Extension(chrome)| chrome),
                    )
                    .await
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
                    move |State(pool): State<PgPool>,
                          Extension(tickets): Extension<TicketLinks>,
                          uri: Uri| async move {
                        show(&pool, lang, slug, &tickets, &uri).await
                    },
                ),
            );
        }
    }
    app.with_state(pool)
        .layer(Extension(ticket_links))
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
    entries: Vec<(String, String)>,
}

async fn faq_index(pool: &PgPool, lang: &str, query: FaqQuery) -> Response {
    const PAGE_SIZE: u32 = 25;
    const MAX_PAGE: u32 = 1_000;
    if query.page > MAX_PAGE {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let result = sqlx::query_as::<_, (String, String)>(
        "SELECT substring(p.slug FROM 5), e.title
           FROM pages p
           JOIN editorial_pages e ON e.page_id = p.id
           JOIN editorial_pages source ON source.page_id = p.id AND source.locale = 'en'
          WHERE p.slug LIKE 'faq-%' AND e.locale = $1
            AND e.published_at <= now() AND source.published_at <= now()
            AND (e.expires_at IS NULL OR now() < e.expires_at)
            AND (source.expires_at IS NULL OR now() < source.expires_at)
            AND (e.locale = 'en' OR e.source_revision = source.revision)
          ORDER BY p.slug LIMIT $2 OFFSET $3",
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
        entries,
    })
}

async fn custom(
    State(pool): State<PgPool>,
    Extension(tickets): Extension<TicketLinks>,
    Path(slug): Path<String>,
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
    show(&pool, lang, &slug, &tickets, &uri).await
}
#[derive(Template)]
#[template(path = "pages/start.html", config = "src/pages/askama.toml")]
struct StartPage {
    chrome: oteryn_ui::Chrome,
    title: String,
    body: String,
    ticket_notice: String,
}

async fn show(pool: &PgPool, lang: &str, slug: &str, tickets: &TicketLinks, uri: &Uri) -> Response {
    show_page(pool, lang, slug, tickets, uri, None).await
}

async fn show_page(
    pool: &PgPool,
    lang: &str,
    slug: &str,
    tickets: &TicketLinks,
    uri: &Uri,
    chrome: Option<oteryn_ui::Chrome>,
) -> Response {
    let result = sqlx::query("SELECT e.title,e.body,COALESCE(e.legal_version,'') AS version,COALESCE(e.legal_effective_date::text,'') AS effective FROM pages p JOIN editorial_pages e ON e.page_id=p.id JOIN editorial_pages source ON source.page_id=p.id AND source.locale='en' WHERE p.slug=$1 AND e.locale=$2 AND e.published_at<=now() AND source.published_at<=now() AND (e.expires_at IS NULL OR now()<e.expires_at) AND (source.expires_at IS NULL OR now()<source.expires_at) AND (e.locale='en' OR e.source_revision=source.revision) AND (p.slug NOT IN ('terms-of-service','privacy-policy','cookie-policy') OR (e.legal_version IS NOT NULL AND e.legal_effective_date IS NOT NULL))").bind(slug).bind(lang).fetch_optional(pool).await;
    let nav_title = match slug {
        "rules" => Some("shell-rules"),
        "server-information" => Some("shell-server"),
        "terms-of-service" => Some("shell-terms"),
        _ => None,
    };
    let unpublished = matches!(&result, Ok(None));
    let help_links = unpublished && matches!(slug, "support" | "report-a-bug");
    let (status, title, body, ticket_notice, version, draft_notice) = match result {
        Ok(Some(row)) => {
            let body: String = row.get("body");
            let title: String = row.get("title");
            let version: String = row.get("version");
            let draft_notice = legal_notice(lang, slug, &version, &title, &body);
            let (body, ticket_notice) = tickets.render(&body, lang, uri);
            (
                StatusCode::OK,
                title,
                body,
                ticket_notice,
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
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if slug == "getting-started" && status == StatusCode::OK {
        let chrome = chrome.unwrap_or_else(|| {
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
        help_links,
        ticket_action: matches!(tickets, TicketLinks::Enabled),
        ticket_notice,
        tickets_label: text(lang, "help-tickets"),
        password_label: text(lang, "help-password"),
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

fn render_markdown(markdown: &str, ticket_base: Option<Url>) -> (String, bool) {
    let mut html = String::new();
    pulldown_cmark::html::push_html(&mut html, pulldown_cmark::Parser::new(markdown));
    let Some(base) = ticket_base else {
        return (ammonia::clean(&html), false);
    };
    let removed = Arc::new(AtomicBool::new(false));
    let link_removed = Arc::clone(&removed);
    // Apply the rule to parsed attributes so Markdown reference links and
    // inline HTML go through the same filter and sanitizer.
    let html = ammonia::Builder::default()
        .attribute_filter(move |element, attribute, value| {
            if element == "a" && attribute == "href" && is_ticket_link(&base, value) {
                link_removed.store(true, Ordering::Relaxed);
                return None;
            }
            Some(value.into())
        })
        .clean(&html)
        .to_string();
    (html, removed.load(Ordering::Relaxed))
}

fn is_ticket_link(base: &Url, destination: &str) -> bool {
    let Ok(target) = base.join(destination) else {
        return false;
    };
    if target.origin() != base.origin() {
        return false;
    }
    let path = target.path();
    ["/pl/support/tickets", "/en/support/tickets"]
        .iter()
        .any(|prefix| {
            path.strip_prefix(prefix)
                .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('/'))
        })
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
