//! SSR wiki routes and trusted staff-session integration.
use crate::{
    domain::{self, Action, Error, Translation},
    repository::{
        Guide, HISTORY_PAGE_VERSIONS, PublicRepository, Repository, Revision, STAFF_PAGE_SIZE,
    },
};
use askama::Template;
use axum::{
    Extension, Form, Router,
    body::{Body, to_bytes},
    extract::{DefaultBodyLimit, MatchedPath, OriginalUri, Path, Query, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use oteryn_admin::{
    rbac::{AccountStateReader, CheckContext, Permission},
    web::{PanelConfig, PortalIdentity, StaffSession},
};
use oteryn_web::ratelimit::{RateLimit, RateLimiter, WikiSearch};
use oteryn_web::session::BrowserSession;
use serde::Deserialize;
use sqlx::{PgPool, types::time::OffsetDateTime};
use std::sync::Arc;
use uuid::Uuid;

const ARTICLES: &str = "/admin/wiki/articles";
const EDIT_ARTICLE: &str = "/admin/wiki/articles/{id}";
// A Unicode scalar can take four UTF-8 bytes, each encoded as %XX. Slugs
// contain only unescaped ASCII. Reserve bytes for the entity key, i64 lock
// version, CSRF token, and field names and delimiters.
const MAX_EDITOR_BODY_BYTES: usize =
    2 * (12 * (domain::TITLE_CHARS + domain::SUMMARY_CHARS + domain::MARKDOWN_CHARS)
        + domain::SLUG_BYTES)
        + 12 * domain::NOTE_CHARS
        + 3 * domain::ENTITY_BINDING_BYTES
        + 20
        + 64
        + "_csrf=&note=&lock_version=&entity_key=&pl_title=&pl_slug=&pl_summary=&pl_markdown=&en_title=&en_slug=&en_summary=&en_markdown=".len();

#[derive(Debug)]
struct Staff<A> {
    repository: Repository<A>,
}
pub fn configured_router(pool: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    let routes = staff_routes(pool.clone(), PortalIdentity::configured(pool.clone()));
    let staff = oteryn_admin::web::configured_guard(routes, pool.clone(), Permission::WikiAccess)?;
    let staff = editor_body_limits(staff, &|key| std::env::var(key).ok())?;
    Ok(public_router(pool).merge(staff))
}
pub fn public_router(pool: PgPool) -> Router {
    Router::new()
        .route("/wiki", get(index))
        .route("/wiki/search", get(index))
        .route("/wiki/articles/{slug}", get(article))
        .route("/{locale}/wiki", get(index))
        .route("/{locale}/wiki/search", get(index))
        .route("/{locale}/wiki/articles/{slug}", get(article))
        .layer(Extension(RateLimiter::new(pool.clone())))
        .layer(middleware::from_fn(response_policy))
        .with_state(PublicRepository::new(pool))
}
/// Uses the shared staff guard with trusted identity adapters in integration tests.
pub fn staff_router<I: StaffSession, A: AccountStateReader + Clone + 'static>(
    pool: PgPool,
    config: PanelConfig,
    identity: I,
    accounts: A,
) -> Router {
    let routes = staff_routes(pool.clone(), accounts.clone());
    let staff = oteryn_admin::web::guarded(
        routes,
        pool,
        config.clone(),
        identity,
        accounts,
        Permission::WikiAccess,
    );
    editor_body_limits(staff.clone(), &|key| match key {
        "OTERYN_ADMIN_PANEL" => Some(config.admin_panel.to_string()),
        "OTERYN_ADMIN_HOST" => Some(config.host.clone()),
        _ => None,
    })
    .unwrap_or(staff)
}
fn staff_routes<A: AccountStateReader + 'static>(pool: PgPool, accounts: A) -> Router {
    let state = Arc::new(Staff {
        repository: Repository::new(pool, accounts),
    });
    Router::new()
        .route("/admin/wiki", get(list::<A>))
        .route("/admin/wiki/articles/create", get(create_form::<A>))
        .route(
            ARTICLES,
            get(list::<A>)
                .merge(post(create::<A>).route_layer(DefaultBodyLimit::max(MAX_EDITOR_BODY_BYTES))),
        )
        .route("/admin/wiki/articles/{id}/edit", get(edit_form::<A>))
        .route(
            EDIT_ARTICLE,
            post(edit::<A>).route_layer(DefaultBodyLimit::max(MAX_EDITOR_BODY_BYTES)),
        )
        .route("/admin/wiki/articles/{id}/revisions", get(history::<A>))
        .route(
            "/admin/wiki/articles/{id}/preview/{locale}",
            get(preview::<A>),
        )
        .route(
            "/admin/wiki/articles/{id}/revisions/{source}/restore",
            axum::routing::post(restore::<A>),
        )
        .route(
            "/admin/wiki/articles/{id}/{action}",
            axum::routing::post(transition::<A>),
        )
        .route("/admin/wiki/game-evidence", get(crate::places::operator))
        .layer(DefaultBodyLimit::max(900_000))
        .layer(middleware::from_fn(response_policy))
        .with_state(state)
}

fn editor_body_limits(
    staff: Router,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Router, Box<dyn std::error::Error>> {
    oteryn_admin::web::configured_host_boundary_from(
        staff.route_layer(middleware::from_fn(read_editor_body)),
        lookup,
    )
}

async fn read_editor_body(mut request: Request, next: Next) -> Result<Response, StatusCode> {
    if request.method() != Method::POST
        || !request
            .extensions()
            .get::<MatchedPath>()
            .is_some_and(|path| matches!(path.as_str(), ARTICLES | EDIT_ARTICLE))
    {
        return Ok(next.run(request).await);
    }
    let body = std::mem::replace(request.body_mut(), Body::empty());
    let bytes = to_bytes(body, MAX_EDITOR_BODY_BYTES)
        .await
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;

    // Present the native form token to the shared verifier via its header path.
    // The verifier still checks the session, origin and token.
    let form = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.split(';').next() == Some("application/x-www-form-urlencoded"));
    if form && !request.headers().contains_key("x-csrf-token") {
        let mut tokens = url::form_urlencoded::parse(&bytes).filter(|(name, _)| name == "_csrf");
        let (_, token) = tokens.next().ok_or(StatusCode::FORBIDDEN)?;
        if tokens.next().is_some() {
            return Err(StatusCode::FORBIDDEN);
        }
        request.headers_mut().insert(
            "x-csrf-token",
            token.parse().map_err(|_| StatusCode::FORBIDDEN)?,
        );
    }
    *request.body_mut() = Body::from(bytes);
    Ok(next.run(request).await)
}
pub(crate) fn language(headers: &HeaderMap) -> &'static str {
    if headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("pl"))
    {
        "pl"
    } else {
        "en"
    }
}
fn locale(uri: &axum::http::Uri, headers: &HeaderMap) -> Result<&'static str, Error> {
    match uri.path().split('/').nth(1) {
        Some("wiki") => Ok(oteryn_ui::preferred_language(headers)),
        Some("pl") => Ok("pl"),
        Some("en") => Ok("en"),
        _ => Err(Error::NotFound),
    }
}
pub(crate) fn language_vary(path: &str) -> &'static str {
    if path.split('/').nth(1) == Some("wiki") {
        "Accept-Language, Cookie"
    } else {
        "Accept-Language"
    }
}
fn text(lang: &str, key: &str) -> String {
    let Ok(id) = lang.parse::<unic_langid::LanguageIdentifier>() else {
        return String::new();
    };
    let mut bundle = fluent_bundle::FluentBundle::new(vec![id]);
    let source = if lang == "pl" {
        include_str!("i18n/pl.ftl")
    } else {
        include_str!("i18n/en.ftl")
    };
    let Ok(resource) = fluent_bundle::FluentResource::try_new(source.to_owned()) else {
        return String::new();
    };
    if bundle.add_resource(resource).is_err() {
        return String::new();
    }
    bundle
        .get_message(key)
        .and_then(|m| m.value())
        .map(|p| bundle.format_pattern(p, None, &mut vec![]).into_owned())
        .unwrap_or_default()
}
fn page<T: Template>(template: T) -> Response {
    match template.render() {
        Ok(body) => Html(body).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
fn failure(error: Error, lang: &str) -> Response {
    let (status, key) = match error {
        Error::Invalid => (StatusCode::UNPROCESSABLE_ENTITY, "invalid"),
        Error::BindingChoiceRequired => {
            (StatusCode::UNPROCESSABLE_ENTITY, "binding-choice-required")
        }
        Error::Conflict => (StatusCode::CONFLICT, "conflict"),
        Error::NotFound => (StatusCode::NOT_FOUND, "missing"),
        Error::Denied | Error::Authorization(oteryn_admin::rbac::Error::Denied) => {
            (StatusCode::FORBIDDEN, "denied")
        }
        _ => (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
    };
    notice(status, lang, text(lang, key))
}
/// Reuse the localized document for domain refusals without changing their status.
pub(crate) fn notice(status: StatusCode, lang: &str, message: String) -> Response {
    (status, page(Message { lang, message })).into_response()
}
#[derive(Template)]
#[template(path = "wiki/message.html", config = "wiki_askama.toml")]
struct Message<'a> {
    lang: &'a str,
    message: String,
}
#[derive(Template)]
#[template(path = "wiki/index.html", config = "wiki_askama.toml")]
struct Index<'a> {
    lang: &'a str,
    query: String,
    rows: Vec<Translation>,
    next: i64,
    has_next: bool,
}
impl Index<'_> {
    fn t(&self, key: &str) -> String {
        text(self.lang, key)
    }
}
#[derive(Debug, Deserialize, Default)]
struct Search {
    #[serde(default)]
    q: String,
    page: Option<i64>,
}
async fn index(
    _: RateLimit<WikiSearch>,
    State(repo): State<PublicRepository>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    query: Result<Query<Search>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let lang = match locale(&uri, &headers) {
        Ok(v) => v,
        Err(e) => return failure(e, "en"),
    };
    let Query(query) = match query {
        Ok(value) => value,
        Err(_) => return notice(StatusCode::BAD_REQUEST, lang, text(lang, "invalid")),
    };
    let number = query.page.unwrap_or(1);
    match repo
        .search(lang, &query.q, number, !uri.path().ends_with("/search"))
        .await
    {
        Ok(rows) => {
            let has_next = rows.len() == 12
                && crate::domain::search(&query.q, number + 1).is_ok()
                && match repo
                    .search(lang, &query.q, number + 1, !uri.path().ends_with("/search"))
                    .await
                {
                    Ok(next) => !next.is_empty(),
                    Err(e) => return failure(e, lang),
                };
            page(Index {
                has_next,
                lang,
                query: query.q,
                rows,
                next: number + 1,
            })
        }
        Err(Error::Invalid) => notice(StatusCode::BAD_REQUEST, lang, text(lang, "invalid")),
        Err(e) => failure(e, lang),
    }
}
#[derive(Template)]
#[template(path = "wiki/article.html", config = "wiki_askama.toml")]
struct Article<'a> {
    lang: &'a str,
    value: Translation,
    rendered: String,
    polish_url: String,
    english_url: String,
}
async fn article(
    State(repo): State<PublicRepository>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    let lang = match locale(&uri, &headers) {
        Ok(v) => v,
        Err(e) => return failure(e, "en"),
    };
    let slug = uri.path().rsplit('/').next().unwrap_or_default();
    let other = if lang == "pl" { "en" } else { "pl" };
    let alternate_index = format!("/{other}/wiki");
    let (response, alternate_url) = match repo.article_with_alternate(lang, slug).await {
        Ok(article) => {
            let current_url = format!("/{lang}/wiki/articles/{}", article.translation.slug);
            let alternate_url = match article.alternate_slug {
                Some(slug) => format!("/{other}/wiki/articles/{slug}"),
                None => alternate_index,
            };
            let (polish_url, english_url) = if lang == "pl" {
                (current_url, alternate_url.clone())
            } else {
                (alternate_url.clone(), current_url)
            };
            let rendered = domain::render(&article.translation.markdown);
            let response = page(Article {
                lang,
                value: article.translation,
                rendered,
                polish_url,
                english_url,
            });
            (response, alternate_url)
        }
        Err(e) => (failure(e, lang), alternate_index),
    };
    (
        Extension(oteryn_web::chrome::PageNavigation {
            alternate_url,
            player_links: Vec::new(),
        }),
        response,
    )
        .into_response()
}
#[derive(Template)]
#[template(path = "admin/wiki/list.html", config = "wiki_askama.toml")]
struct List<'a> {
    lang: &'a str,
    rows: Vec<Guide>,
    next: Option<String>,
}
impl List<'_> {
    fn t(&self, key: &str) -> String {
        text(self.lang, key)
    }
}
#[derive(Deserialize)]
struct StaffListQuery {
    before: Option<String>,
}

fn staff_cursor(value: &str) -> Result<(OffsetDateTime, Uuid), StatusCode> {
    let bad = StatusCode::BAD_REQUEST;
    let (timestamp, id) = value.split_once('~').ok_or(bad)?;
    let timestamp = timestamp.parse().map_err(|_| bad)?;
    let timestamp = OffsetDateTime::from_unix_timestamp_nanos(timestamp).map_err(|_| bad)?;
    Ok((timestamp, id.parse().map_err(|_| bad)?))
}

async fn list<A: AccountStateReader>(
    State(s): State<Arc<Staff<A>>>,
    Extension(context): Extension<CheckContext>,
    Query(query): Query<StaffListQuery>,
    headers: HeaderMap,
) -> Response {
    let lang = language(&headers);
    let before = match query.before.as_deref().map(staff_cursor).transpose() {
        Ok(before) => before,
        Err(status) => return status.into_response(),
    };
    match s.repository.list_page(context, before).await {
        Ok(mut rows) => {
            let has_more = rows.len() > STAFF_PAGE_SIZE;
            rows.truncate(STAFF_PAGE_SIZE);
            let next = rows
                .last()
                .filter(|_| has_more)
                .map(|row| format!("{}~{}", row.updated_at.unix_timestamp_nanos(), row.guide.id));
            page(List {
                lang,
                rows: rows.into_iter().map(|row| row.guide).collect(),
                next,
            })
        }
        Err(e) => failure(e, lang),
    }
}
#[derive(Template)]
#[template(path = "admin/wiki/edit.html", config = "wiki_askama.toml")]
struct Edit<'a> {
    lang: &'a str,
    id: String,
    version: i64,
    status: String,
    values: Vec<Translation>,
    csrf: String,
    existing: bool,
    entity_key: String,
}
impl Edit<'_> {
    fn entity_binding_bytes(&self) -> usize {
        domain::ENTITY_BINDING_BYTES
    }

    fn t(&self, key: &str) -> String {
        text(self.lang, key)
    }
}
fn blank(locale: &str) -> Translation {
    Translation {
        locale: locale.into(),
        title: String::new(),
        slug: String::new(),
        summary: String::new(),
        markdown: String::new(),
    }
}
async fn create_form<A: AccountStateReader>(
    State(s): State<Arc<Staff<A>>>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    headers: HeaderMap,
) -> Response {
    let lang = language(&headers);
    if let Err(e) = s
        .repository
        .authorize(context, Permission::ManageWikiArticles)
        .await
    {
        return failure(e, lang);
    }
    match session.csrf_token().await {
        Ok(csrf) => page(Edit {
            lang,
            id: String::new(),
            version: 0,
            status: "draft".into(),
            values: vec![blank("pl"), blank("en")],
            csrf,
            existing: false,
            entity_key: String::new(),
        }),
        Err(e) => failure(e.into(), lang),
    }
}
async fn edit_form<A: AccountStateReader>(
    State(s): State<Arc<Staff<A>>>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let lang = language(&headers);
    if let Err(e) = s
        .repository
        .authorize(context, Permission::ManageWikiArticles)
        .await
    {
        return failure(e, lang);
    }
    match s.repository.get(context, id).await {
        Ok((guide, mut values)) => {
            for locale in ["pl", "en"] {
                if !values.iter().any(|v| v.locale == locale) {
                    values.push(blank(locale));
                }
            }
            match session.csrf_token().await {
                Ok(csrf) => page(Edit {
                    lang,
                    id: id.to_string(),
                    version: guide.version,
                    status: guide.status,
                    values,
                    csrf,
                    existing: true,
                    entity_key: guide.entity_key.unwrap_or_default(),
                }),
                Err(e) => failure(e.into(), lang),
            }
        }
        Err(e) => failure(e, lang),
    }
}
#[derive(Debug, Deserialize)]
struct Write {
    pl_title: String,
    pl_slug: String,
    pl_summary: String,
    pl_markdown: String,
    en_title: String,
    en_slug: String,
    en_summary: String,
    en_markdown: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    lock_version: i64,
    entity_key: Option<String>,
}
impl Write {
    fn values(&self) -> Vec<Translation> {
        vec![
            Translation {
                locale: "pl".into(),
                title: self.pl_title.clone(),
                slug: self.pl_slug.clone(),
                summary: self.pl_summary.clone(),
                markdown: self.pl_markdown.clone(),
            },
            Translation {
                locale: "en".into(),
                title: self.en_title.clone(),
                slug: self.en_slug.clone(),
                summary: self.en_summary.clone(),
                markdown: self.en_markdown.clone(),
            },
        ]
    }
}
async fn create<A: AccountStateReader>(
    State(s): State<Arc<Staff<A>>>,
    Extension(context): Extension<CheckContext>,
    headers: HeaderMap,
    input: Result<Form<Write>, axum::extract::rejection::FormRejection>,
) -> Response {
    let Form(input) = match input {
        Ok(value) => value,
        Err(_) => return failure(Error::Invalid, language(&headers)),
    };
    match s
        .repository
        .create(context, &input.values(), None, &input.note)
        .await
    {
        Ok(id) => Redirect::to(&format!("/admin/wiki/articles/{id}/edit")).into_response(),
        Err(e) => failure(e, language(&headers)),
    }
}
async fn edit<A: AccountStateReader>(
    State(s): State<Arc<Staff<A>>>,
    Extension(context): Extension<CheckContext>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    input: Result<Form<Write>, axum::extract::rejection::FormRejection>,
) -> Response {
    let Form(input) = match input {
        Ok(value) => value,
        Err(_) => return failure(Error::Invalid, language(&headers)),
    };
    changed(
        s.repository
            .edit_with_entity(
                context,
                id,
                input.lock_version,
                &input.values(),
                &input.note,
                input.entity_key.as_deref(),
            )
            .await,
        id,
        language(&headers),
    )
}
fn changed(result: Result<(), Error>, id: Uuid, lang: &str) -> Response {
    match result {
        Ok(()) => Redirect::to(&format!("/admin/wiki/articles/{id}/edit")).into_response(),
        Err(e) => failure(e, lang),
    }
}
#[derive(Debug, Deserialize)]
struct Version {
    lock_version: i64,
}
async fn transition<A: AccountStateReader>(
    State(s): State<Arc<Staff<A>>>,
    Extension(context): Extension<CheckContext>,
    Path((id, action)): Path<(Uuid, String)>,
    headers: HeaderMap,
    input: Result<Form<Version>, axum::extract::rejection::FormRejection>,
) -> Response {
    let Form(input) = match input {
        Ok(value) => value,
        Err(_) => return failure(Error::Invalid, language(&headers)),
    };
    let lang = language(&headers);
    let action = match action.as_str() {
        "submit-review" => Action::Submit,
        "return-draft" => Action::ReturnDraft,
        "publish" => Action::Publish,
        "unpublish" => Action::Unpublish,
        "archive" => Action::Archive,
        _ => return failure(Error::NotFound, lang),
    };
    changed(
        s.repository
            .transition(context, id, input.lock_version, action)
            .await,
        id,
        lang,
    )
}
#[derive(Template)]
#[template(path = "admin/wiki/history.html", config = "wiki_askama.toml")]
struct History<'a> {
    lang: &'a str,
    id: Uuid,
    version: i64,
    rows: Vec<Revision>,
    older: i64,
    csrf: String,
    editable: bool,
    has_restore_permission: bool,
}
impl History<'_> {
    fn t(&self, key: &str) -> String {
        text(self.lang, key)
    }
}
#[derive(Default, Deserialize)]
struct HistoryQuery {
    before: Option<i64>,
}
async fn history<A: AccountStateReader>(
    State(s): State<Arc<Staff<A>>>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    Path(id): Path<Uuid>,
    Query(query): Query<HistoryQuery>,
    headers: HeaderMap,
) -> Response {
    let lang = language(&headers);
    let result = async {
        let (guide, _) = s.repository.get(context, id).await?;
        let rows = s.repository.history(context, id, query.before).await?;
        let older = if rows
            .iter()
            .map(|r| r.version)
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            == HISTORY_PAGE_VERSIONS as usize
        {
            let before = rows.last().map(|r| r.version);
            if s.repository.history(context, id, before).await?.is_empty() {
                0
            } else {
                before.unwrap_or(0)
            }
        } else {
            0
        };
        let csrf = session.csrf_token().await?;
        let has_restore_permission = s.repository.has_restore_permission(context).await;
        Ok::<_, Error>((guide, rows, csrf, older, has_restore_permission))
    }
    .await;
    match result {
        Ok((guide, rows, csrf, older, has_restore_permission)) => page(History {
            lang,
            id,
            version: guide.version,
            older,
            rows,
            csrf,
            editable: guide.is_editable(),
            has_restore_permission,
        }),
        Err(e) => failure(e, lang),
    }
}
#[derive(Deserialize)]
struct Restore {
    lock_version: i64,
    #[serde(default)]
    confirm_binding: bool,
    historical_entity_key: Option<String>,
}

async fn restore<A: AccountStateReader>(
    State(s): State<Arc<Staff<A>>>,
    Extension(context): Extension<CheckContext>,
    Path((id, source)): Path<(Uuid, i64)>,
    headers: HeaderMap,
    input: Result<Form<Restore>, axum::extract::rejection::FormRejection>,
) -> Response {
    let Form(input) = match input {
        Ok(value) => value,
        Err(_) => return failure(Error::Invalid, language(&headers)),
    };
    changed(
        s.repository
            .restore_with_binding(
                context,
                id,
                input.lock_version,
                source,
                input
                    .historical_entity_key
                    .as_deref()
                    .filter(|_| input.confirm_binding),
            )
            .await,
        id,
        language(&headers),
    )
}
async fn preview<A: AccountStateReader>(
    State(s): State<Arc<Staff<A>>>,
    Extension(context): Extension<CheckContext>,
    Path((id, locale)): Path<(Uuid, String)>,
    headers: HeaderMap,
) -> Response {
    let lang = language(&headers);
    if let Err(e) = s
        .repository
        .authorize(context, Permission::ManageWikiArticles)
        .await
    {
        return failure(e, lang);
    }
    match s.repository.get(context, id).await {
        Ok((_, values)) => match values.into_iter().find(|v| v.locale == locale) {
            Some(value) => {
                let rendered = domain::render(&value.markdown);
                page(Article {
                    lang: &locale,
                    value,
                    rendered,
                    polish_url: "/pl/wiki".into(),
                    english_url: "/en/wiki".into(),
                })
            }
            None => failure(Error::NotFound, lang),
        },
        Err(e) => failure(e, lang),
    }
}

async fn response_policy(mut request: Request, next: Next) -> Response {
    let vary = language_vary(request.uri().path());
    let lang = locale(request.uri(), request.headers()).unwrap_or(language(request.headers()));
    request.extensions_mut().insert(if lang == "pl" {
        oteryn_web::Language::Pl
    } else {
        oteryn_web::Language::En
    });
    let mut response = next.run(request).await;
    for (name, value) in [
        (
            "content-security-policy",
            "default-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'",
        ),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "strict-origin-when-cross-origin"),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=()",
        ),
        (
            "strict-transport-security",
            "max-age=63072000; includeSubDomains",
        ),
        ("vary", vary),
    ] {
        response
            .headers_mut()
            .insert(name, axum::http::HeaderValue::from_static(value));
    }
    response
}
#[cfg(test)]
mod tests;
