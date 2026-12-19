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
    extract::{
        DefaultBodyLimit, FromRequestParts, MatchedPath, OriginalUri, Path, Query, Request, State,
    },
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
        .route("/wiki/{slug}", get(legacy_article))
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
pub(crate) fn locale(uri: &axum::http::Uri, headers: &HeaderMap) -> Result<&'static str, Error> {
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
fn other_language(lang: &str) -> &'static str {
    if lang == "en" { "pl" } else { "en" }
}

pub(crate) struct StaffLocale {
    pub(crate) lang: &'static str,
    pub(crate) alternate: String,
    explicit: bool,
}

impl<S: Sync> FromRequestParts<S> for StaffLocale {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &S,
    ) -> Result<Self, Self::Rejection> {
        let query = url::form_urlencoded::parse(parts.uri.query().unwrap_or_default().as_bytes());
        let selected =
            query
                .clone()
                .find_map(|(key, value)| match (key.as_ref(), value.as_ref()) {
                    ("lang", "pl") => Some("pl"),
                    ("lang", "en") => Some("en"),
                    _ => None,
                });
        let lang = selected.unwrap_or_else(|| language(&parts.headers));
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("lang", other_language(lang))
            .extend_pairs(query.filter(|(key, _)| key == "before"))
            .finish();
        Ok(Self {
            lang,
            alternate: format!("{}?{query}", parts.uri.path()),
            explicit: selected.is_some(),
        })
    }
}

pub(crate) fn language_page(template: impl Template, alternate: String) -> Response {
    let mut response = page(template);
    response
        .extensions_mut()
        .insert(oteryn_web::chrome::AlternateUrl(alternate));
    response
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
fn failure_message(error: Error) -> (StatusCode, &'static str) {
    match error {
        Error::Invalid => (StatusCode::UNPROCESSABLE_ENTITY, "invalid"),
        Error::InvalidBinding => (StatusCode::UNPROCESSABLE_ENTITY, "invalid-entity-key"),
        Error::BindingChoiceRequired => {
            (StatusCode::UNPROCESSABLE_ENTITY, "binding-choice-required")
        }
        Error::Conflict => (StatusCode::CONFLICT, "conflict"),
        Error::BindingConflict => (StatusCode::CONFLICT, "binding-conflict"),
        Error::NotFound => (StatusCode::NOT_FOUND, "missing"),
        Error::Denied | Error::Authorization(oteryn_admin::rbac::Error::Denied) => {
            (StatusCode::FORBIDDEN, "denied")
        }
        _ => (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
    }
}

fn failure(error: Error, lang: &str) -> Response {
    let (status, key) = failure_message(error);
    notice(status, lang, text(lang, key))
}

fn staff_failure(error: Error, lang: &str) -> Response {
    let (status, key) = failure_message(error);
    staff_notice(status, lang, key)
}

fn staff_notice(status: StatusCode, lang: &str, key: &str) -> Response {
    let alternate = format!("{ARTICLES}?lang={}", other_language(lang));
    let response = language_page(
        StaffMessage {
            lang,
            alternate: &alternate,
            message: text(lang, key),
        },
        alternate.clone(),
    );
    (status, response).into_response()
}

#[derive(Template)]
#[template(path = "admin/wiki/message.html", config = "wiki_askama.toml")]
struct StaffMessage<'a> {
    lang: &'a str,
    alternate: &'a str,
    message: String,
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
    canonical: String,
    route: &'static str,
    suffix: String,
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
            let route = if uri.path().ends_with("/search") {
                "wiki/search"
            } else {
                "wiki"
            };
            let mut params = url::form_urlencoded::Serializer::new(String::new());
            if !query.q.is_empty() {
                params.append_pair("q", &query.q);
            }
            if number > 1 {
                params.append_pair("page", &number.to_string());
            }
            let params = params.finish();
            // The language switch keeps the same search and page as the canonical URL.
            let suffix = if params.is_empty() {
                params
            } else {
                format!("?{params}")
            };
            let canonical = format!("/{lang}/{route}{suffix}");
            let alternate = format!("/{}/{route}{suffix}", other_language(lang));
            language_page(
                Index {
                    canonical,
                    route,
                    suffix,
                    has_next,
                    lang,
                    query: query.q,
                    rows,
                    next: number + 1,
                },
                alternate,
            )
        }
        Err(Error::Invalid) => notice(StatusCode::BAD_REQUEST, lang, text(lang, "invalid")),
        Err(e) => failure(e, lang),
    }
}
async fn legacy_article(
    State(repo): State<PublicRepository>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    let preferred = oteryn_web::Language::negotiate(&headers).code();
    match legacy_article_redirect(&repo, &uri, preferred).await {
        Ok(response) => response,
        Err(error) => failure(error, preferred),
    }
}

pub(crate) async fn legacy_article_redirect(
    repo: &PublicRepository,
    uri: &axum::http::Uri,
    preferred: &str,
) -> Result<Response, Error> {
    let slug = uri.path().rsplit('/').next().unwrap_or_default();
    let edition = repo.published_locale(slug, preferred).await?;
    let mut location = format!("/{edition}/wiki/articles/{slug}");
    oteryn_web::redirects::append_public_query(uri, &mut location);
    Ok((
        StatusCode::MOVED_PERMANENTLY,
        [
            (header::LOCATION, location),
            (header::CACHE_CONTROL, "no-store".into()),
        ],
    )
        .into_response())
}

#[derive(Template)]
#[template(path = "wiki/article.html", config = "wiki_askama.toml")]
struct Article<'a> {
    lang: &'a str,
    canonical: Option<String>,
    other: &'a str,
    alternate: &'a str,
    home: &'a str,
    value: Translation,
    rendered: String,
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
    let alias = uri.path().starts_with("/wiki/articles/");
    match repo.article_with_alternate(lang, slug, alias).await {
        Ok((value, alternate_slug)) => {
            let rendered = domain::render(&value.markdown);
            let lang = if value.locale == "pl" { "pl" } else { "en" };
            let other = other_language(lang);
            let alternate = match alternate_slug.filter(|slug| domain::slug(slug)) {
                Some(slug) => format!("/{other}/wiki/articles/{slug}"),
                None => format!("/{other}/wiki"),
            };
            language_page(
                Article {
                    lang,
                    canonical: Some(format!("/{lang}/wiki/articles/{}", value.slug)),
                    value,
                    rendered,
                    other,
                    alternate: &alternate,
                    home: &format!("/{lang}/wiki"),
                },
                alternate.clone(),
            )
        }
        Err(e) => failure(e, lang),
    }
}
#[derive(Template)]
#[template(path = "admin/wiki/list.html", config = "wiki_askama.toml")]
struct List<'a> {
    lang: &'a str,
    alternate: &'a str,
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
    query: Result<Query<StaffListQuery>, axum::extract::rejection::QueryRejection>,
    StaffLocale {
        lang, alternate, ..
    }: StaffLocale,
) -> Response {
    let Ok(Query(query)) = query else {
        return staff_notice(StatusCode::BAD_REQUEST, lang, "invalid");
    };
    let before = match query.before.as_deref().map(staff_cursor).transpose() {
        Ok(before) => before,
        Err(status) => return staff_notice(status, lang, "invalid"),
    };
    match s.repository.list_page(context, before).await {
        Ok(mut rows) => {
            let has_more = rows.len() > STAFF_PAGE_SIZE;
            rows.truncate(STAFF_PAGE_SIZE);
            let next = rows
                .last()
                .filter(|_| has_more)
                .map(|row| format!("{}~{}", row.updated_at.unix_timestamp_nanos(), row.guide.id));
            language_page(
                List {
                    alternate: &alternate,
                    lang,
                    rows: rows.into_iter().map(|row| row.guide).collect(),
                    next,
                },
                alternate.clone(),
            )
        }
        Err(e) => staff_failure(e, lang),
    }
}
#[derive(Template)]
#[template(path = "admin/wiki/edit.html", config = "wiki_askama.toml")]
struct Edit<'a> {
    lang: &'a str,
    alternate: &'a str,
    id: String,
    version: i64,
    status: String,
    values: Vec<Translation>,
    csrf: String,
    existing: bool,
    preview_pl: bool,
    preview_en: bool,
    entity_key: String,
    can_publish: bool,
    binding_error: bool,
    note: String,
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
    StaffLocale {
        lang, alternate, ..
    }: StaffLocale,
) -> Response {
    if let Err(e) = s
        .repository
        .authorize(context, Permission::ManageWikiArticles)
        .await
    {
        return staff_failure(e, lang);
    }
    match session.csrf_token().await {
        Ok(csrf) => language_page(
            Edit {
                alternate: &alternate,
                lang,
                id: String::new(),
                version: 0,
                status: "draft".into(),
                values: vec![blank("pl"), blank("en")],
                csrf,
                existing: false,
                preview_pl: false,
                preview_en: false,
                entity_key: String::new(),
                can_publish: false,
                binding_error: false,
                note: String::new(),
            },
            alternate.clone(),
        ),
        Err(e) => staff_failure(e.into(), lang),
    }
}
async fn edit_form<A: AccountStateReader>(
    State(s): State<Arc<Staff<A>>>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    Path(id): Path<Uuid>,
    locale: StaffLocale,
) -> Response {
    existing_editor(&s.repository, context, &session, id, locale, None).await
}

async fn existing_editor<A: AccountStateReader>(
    repo: &Repository<A>,
    context: CheckContext,
    session: &BrowserSession,
    id: Uuid,
    StaffLocale {
        lang, alternate, ..
    }: StaffLocale,
    rejected: Option<Write>,
) -> Response {
    if let Err(e) = repo
        .authorize(context, Permission::ManageWikiArticles)
        .await
    {
        return staff_failure(e, lang);
    }
    let (guide, stored) = match repo.get(context, id).await {
        Ok(result) => result,
        Err(e) => return staff_failure(e, lang),
    };
    let preview_pl = stored.iter().any(|value| value.locale == "pl");
    let preview_en = stored.iter().any(|value| value.locale == "en");
    let binding_error = rejected.is_some();
    let (mut values, entity_key, version, note) = match rejected {
        Some(input) if !guide.is_editable() || input.lock_version != guide.version => {
            return staff_failure(Error::Conflict, lang);
        }
        Some(input) => (
            input.values(),
            input
                .entity_key
                .unwrap_or_else(|| guide.entity_key.clone().unwrap_or_default()),
            input.lock_version,
            input.note,
        ),
        None => (
            stored,
            guide.entity_key.unwrap_or_default(),
            guide.version,
            String::new(),
        ),
    };
    for locale in ["pl", "en"] {
        if !values.iter().any(|value| value.locale == locale) {
            values.push(blank(locale));
        }
    }
    let csrf = match session.csrf_token().await {
        Ok(csrf) => csrf,
        Err(e) => return staff_failure(e.into(), lang),
    };
    let can_publish = repo.can_publish(context).await;
    let mut response = language_page(
        Edit {
            alternate: &alternate,
            lang,
            id: id.to_string(),
            version,
            status: guide.status,
            values,
            csrf,
            existing: true,
            preview_pl,
            preview_en,
            entity_key,
            can_publish,
            binding_error,
            note,
        },
        alternate.clone(),
    );
    if binding_error && response.status().is_success() {
        *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
    }
    response
}
#[derive(Debug, Deserialize)]
struct Write {
    #[serde(default)]
    pl_title: String,
    #[serde(default)]
    pl_slug: String,
    #[serde(default)]
    pl_summary: String,
    #[serde(default)]
    pl_markdown: String,
    #[serde(default)]
    en_title: String,
    #[serde(default)]
    en_slug: String,
    #[serde(default)]
    en_summary: String,
    #[serde(default)]
    en_markdown: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    lock_version: i64,
    entity_key: Option<String>,
}
impl Write {
    fn values(&self) -> Vec<Translation> {
        [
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
        .into_iter()
        .filter(|value| {
            [&value.title, &value.slug, &value.summary, &value.markdown]
                .into_iter()
                .any(|field| !field.is_empty())
        })
        .collect()
    }
}
async fn create<A: AccountStateReader>(
    State(s): State<Arc<Staff<A>>>,
    Extension(context): Extension<CheckContext>,
    StaffLocale { lang, .. }: StaffLocale,
    input: Result<Form<Write>, axum::extract::rejection::FormRejection>,
) -> Response {
    let Form(input) = match input {
        Ok(value) => value,
        Err(_) => return staff_failure(Error::Invalid, lang),
    };
    match s
        .repository
        .create(context, &input.values(), None, &input.note)
        .await
    {
        Ok(id) => edit_redirect(id, lang),
        Err(e) => staff_failure(e, lang),
    }
}
async fn edit<A: AccountStateReader>(
    State(s): State<Arc<Staff<A>>>,
    Extension(context): Extension<CheckContext>,
    Extension(session): Extension<BrowserSession>,
    Path(id): Path<Uuid>,
    mut locale: StaffLocale,
    input: Result<Form<Write>, axum::extract::rejection::FormRejection>,
) -> Response {
    let lang = locale.lang;
    let Form(input) = match input {
        Ok(value) => value,
        Err(_) => return staff_failure(Error::Invalid, lang),
    };
    let result = s
        .repository
        .edit_with_entity(
            context,
            id,
            input.lock_version,
            &input.values(),
            &input.note,
            input.entity_key.as_deref(),
        )
        .await;
    if matches!(result, Err(Error::InvalidBinding)) {
        let other = other_language(lang);
        locale.alternate = format!("{ARTICLES}/{id}/edit?lang={other}");
        return existing_editor(&s.repository, context, &session, id, locale, Some(input)).await;
    }
    changed(result, id, lang)
}
fn edit_redirect(id: Uuid, lang: &str) -> Response {
    Redirect::to(&format!("{ARTICLES}/{id}/edit?lang={lang}")).into_response()
}

fn changed(result: Result<(), Error>, id: Uuid, lang: &str) -> Response {
    match result {
        Ok(()) => edit_redirect(id, lang),
        Err(e) => staff_failure(e, lang),
    }
}
#[derive(Debug, Deserialize)]
struct Version {
    #[serde(default)]
    reason: String,
    lock_version: i64,
}
async fn transition<A: AccountStateReader>(
    State(s): State<Arc<Staff<A>>>,
    Extension(context): Extension<CheckContext>,
    Path((id, action)): Path<(Uuid, String)>,
    StaffLocale { lang, .. }: StaffLocale,
    input: Result<Form<Version>, axum::extract::rejection::FormRejection>,
) -> Response {
    let Form(input) = match input {
        Ok(value) => value,
        Err(_) => return staff_failure(Error::Invalid, lang),
    };
    let action = match action.as_str() {
        "submit-review" => Action::Submit,
        "return-draft" => Action::ReturnDraft,
        "publish" => Action::Publish,
        "unpublish" => Action::Unpublish,
        "archive" => Action::Archive,
        _ => return staff_failure(Error::NotFound, lang),
    };
    changed(
        s.repository
            .transition_with_reason(context, id, input.lock_version, action, &input.reason)
            .await,
        id,
        lang,
    )
}
#[derive(Template)]
#[template(path = "admin/wiki/history.html", config = "wiki_askama.toml")]
struct History<'a> {
    lang: &'a str,
    alternate: &'a str,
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
    query: Result<Query<HistoryQuery>, axum::extract::rejection::QueryRejection>,
    StaffLocale {
        lang, alternate, ..
    }: StaffLocale,
) -> Response {
    let Ok(Query(query)) = query else {
        return staff_notice(StatusCode::BAD_REQUEST, lang, "invalid");
    };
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
        let has_restore_permission = s.repository.can_publish(context).await;
        Ok::<_, Error>((guide, rows, csrf, older, has_restore_permission))
    }
    .await;
    match result {
        Ok((guide, rows, csrf, older, has_restore_permission)) => language_page(
            History {
                alternate: &alternate,
                lang,
                id,
                version: guide.version,
                older,
                rows,
                csrf,
                editable: guide.can_restore(),
                has_restore_permission,
            },
            alternate.clone(),
        ),
        Err(e) => staff_failure(e, lang),
    }
}
#[derive(Deserialize)]
struct Restore {
    #[serde(default)]
    reason: String,
    lock_version: i64,
    #[serde(default)]
    confirm_binding: bool,
    historical_entity_key: Option<String>,
}

async fn restore<A: AccountStateReader>(
    State(s): State<Arc<Staff<A>>>,
    Extension(context): Extension<CheckContext>,
    Path((id, source)): Path<(Uuid, i64)>,
    StaffLocale { lang, .. }: StaffLocale,
    input: Result<Form<Restore>, axum::extract::rejection::FormRejection>,
) -> Response {
    let Form(input) = match input {
        Ok(value) => value,
        Err(_) => return staff_failure(Error::Invalid, lang),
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
                &input.reason,
            )
            .await,
        id,
        lang,
    )
}
async fn preview<A: AccountStateReader>(
    State(s): State<Arc<Staff<A>>>,
    Extension(context): Extension<CheckContext>,
    Path((id, edition)): Path<(Uuid, String)>,
    staff_locale: StaffLocale,
) -> Response {
    let lang = staff_locale.lang;
    if let Err(e) = s
        .repository
        .authorize(context, Permission::ManageWikiArticles)
        .await
    {
        return staff_failure(e, lang);
    }
    match s.repository.get(context, id).await {
        Ok((_, values)) => {
            let other_edition = other_language(&edition);
            let has_alternate = values.iter().any(|value| value.locale == other_edition);
            let Some(value) = values.into_iter().find(|value| value.locale == edition) else {
                return staff_failure(Error::NotFound, lang);
            };
            // An editor can preview either edition without switching the staff UI.
            // Unqualified preview URLs still open in the edition's language.
            let (lang, other, alternate) = if staff_locale.explicit {
                (lang, other_language(lang), staff_locale.alternate)
            } else if has_alternate {
                (
                    edition.as_str(),
                    other_edition,
                    format!("{ARTICLES}/{id}/preview/{other_edition}"),
                )
            } else {
                (
                    edition.as_str(),
                    other_edition,
                    format!("{ARTICLES}/{id}/edit?lang={other_edition}"),
                )
            };
            language_page(
                Article {
                    lang,
                    canonical: None,
                    other,
                    alternate: &alternate,
                    home: &format!("{ARTICLES}?lang={lang}"),
                    rendered: domain::render(&value.markdown),
                    value,
                },
                alternate.clone(),
            )
        }
        Err(e) => staff_failure(e, lang),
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
