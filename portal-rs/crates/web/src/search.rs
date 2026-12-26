//! Portal full-text search. Results are read at the current publication boundary.
//! Owning content crates depend on web, so the local query is a read-only seam.
use std::{future::Future, pin::Pin, sync::Arc};

use crate::{
    chrome::{AlternateUrl, query_suffix},
    ratelimit::{RateLimit, RateLimiter, WikiSearch},
};
use askama::Template;
use axum::{
    Extension, Router,
    extract::{Query, RawQuery, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};

/// Search providers must enforce current visibility, lifecycle and freshness on
/// every call. Unknown evidence is an error; names never establish identity.
pub type SearchFuture = Pin<Box<dyn Future<Output = Result<Vec<Hit>, StatusCode>> + Send>>;
pub type Provider = Arc<dyn Fn(String, String, i64) -> SearchFuture + Send + Sync>;

pub type LocalizedWorldReader =
    Arc<dyn Fn(String, String, String) -> VisibilityFuture + Send + Sync>;

/// World queries and the form use the same source-bound publication selection.
#[derive(Clone)]
pub struct WorldProvider {
    pub selection: SelectionReader,
    pub reader: LocalizedWorldReader,
}

impl std::fmt::Debug for WorldProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorldProvider").finish_non_exhaustive()
    }
}

impl WorldProvider {
    async fn search(
        &self,
        pool: &PgPool,
        lang: &str,
        query: &str,
        page: i64,
    ) -> Result<Vec<Hit>, StatusCode> {
        let reader = self.reader.clone();
        let locale = lang.to_owned();
        let reader: WorldReader = Arc::new(move |kind, key| reader(locale.clone(), kind, key));
        world_search_selected(pool, lang, query, page, reader, self.selection.clone()).await
    }
}

#[derive(Clone)]
pub struct SearchState {
    pub pool: PgPool,
    /// Public world API adapter, supplied by the composition root to avoid cycles.
    pub world: Option<WorldProvider>,
    /// Public character directory adapter, supplied by the composition root.
    pub characters: Option<Provider>,
}
impl std::fmt::Debug for SearchState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchState")
            .field("world", &self.world.is_some())
            .field("characters", &self.characters.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub struct Hit {
    pub title: String,
    /// Local, locale-prefixed destination. Providers must percent-encode segments.
    pub href: String,
    pub kind: String,
}
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Filters {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    q: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    page: Option<i64>,
}
impl Filters {
    fn validate(&mut self, characters_enabled: bool) -> Result<(), StatusCode> {
        if self.q.len() > 1024 || self.q.chars().any(char::is_control) {
            return Err(StatusCode::BAD_REQUEST);
        }
        let minimum = if self.kind == "characters" { 1 } else { 2 };
        // Spaces inside a name are significant to the public directory.
        self.q = if self.kind == "characters" || (characters_enabled && self.kind.is_empty()) {
            self.q.trim().to_owned()
        } else {
            self.q.split_whitespace().collect::<Vec<_>>().join(" ")
        };
        if (!self.q.is_empty() && !(minimum..=80).contains(&self.q.chars().count()))
            || !(1..=1000).contains(&self.page.unwrap_or(1))
            || ![
                "",
                "editorial",
                "news",
                "pages",
                "events",
                "wiki",
                "world",
                "characters",
            ]
            .contains(&self.kind.as_str())
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok(())
    }
}
/// Standalone routes carry the shared language/security policy and search limiter.
pub fn routes(state: SearchState) -> Router {
    let limiter = RateLimiter::new(state.pool.clone());
    let app = Router::new()
        .route("/search", get(show))
        .route("/pl/search", get(show))
        .route("/en/search", get(show))
        .layer(axum::middleware::from_fn(no_store))
        .layer(axum::middleware::from_fn_with_state(
            limiter,
            crate::ratelimit::supply,
        ))
        .with_state(state);
    crate::surface::finish(app)
}

async fn no_store(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        axum::http::HeaderName::from_static("x-robots-tag"),
        axum::http::HeaderValue::from_static("noindex, follow"),
    );
    response
}

#[derive(Template)]
#[template(path = "search/index.html")]
struct Page {
    lang: &'static str,
    filters: Filters,
    kinds: Vec<&'static str>,
    groups: Vec<Group>,
    partial: bool,
    next: i64,
    more: bool,
    unavailable: bool,
    source_disabled: bool,
}

struct Group {
    name: &'static str,
    hits: Vec<Hit>,
}

#[derive(Default)]
struct Results {
    groups: Vec<Group>,
    more: bool,
    failed: bool,
    answered: bool,
}

impl Results {
    fn add(&mut self, name: &'static str, result: Result<Vec<Hit>, StatusCode>) {
        let Ok(mut hits) = result else {
            self.failed = true;
            return;
        };
        self.answered = true;
        self.more |= hits.len() > 20;
        hits.truncate(20);
        if !hits.is_empty() {
            self.groups.push(Group { name, hits });
        }
    }
}

impl Page {
    fn t(&self, id: &str) -> String {
        text(self.lang, id)
    }
}
fn text(lang: &str, key: &str) -> String {
    let source = if lang == "pl" {
        include_str!("search/pl.ftl")
    } else {
        include_str!("search/en.ftl")
    };
    let locale = if lang == "pl" {
        unic_langid::langid!("pl")
    } else {
        unic_langid::langid!("en")
    };
    let mut bundle = fluent_bundle::FluentBundle::new(vec![locale]);
    if let Ok(resource) = fluent_bundle::FluentResource::try_new(source.into())
        && bundle.add_resource(resource).is_ok()
        && let Some(value) = bundle.get_message(key).and_then(|m| m.value())
    {
        return bundle.format_pattern(value, None, &mut vec![]).into_owned();
    }
    String::new()
}
async fn editorial(pool: &PgPool, lang: &str, f: &Filters) -> Result<Vec<Hit>, sqlx::Error> {
    let rows = sqlx::query(include_str!("search.sql"))
        .bind(lang)
        .bind(&f.q)
        .bind(if f.kind == "editorial" { "" } else { &f.kind })
        .bind((f.page.unwrap_or(1) - 1) * 20)
        .fetch_all(pool)
        .await?;
    rows.into_iter()
        .map(|r| {
            let kind: String = r.try_get("kind")?;
            let slug: String = r.try_get("slug")?;
            Ok(Hit {
                title: r.try_get("title")?,
                href: destination(lang, &kind, &slug),
                kind,
            })
        })
        .collect()
}
fn destination(lang: &str, kind: &str, slug: &str) -> String {
    let reserved = if kind == "pages" {
        if let Some(question) = slug.strip_prefix("faq-").filter(|s| !s.is_empty()) {
            return format!("/{lang}/faq/{}", segment(question));
        }
        match slug {
            "rules" => Some("rules"),
            "support" => Some("support"),
            "terms-of-service" => Some("legal/terms"),
            "privacy-policy" => Some("legal/privacy"),
            "cookie-policy" => Some("legal/cookies"),
            "server-information" => Some("server-information"),
            "report-a-bug" => Some("support/report-a-bug"),
            _ => None,
        }
    } else {
        None
    };
    if let Some(path) = reserved {
        return format!("/{lang}/{path}");
    }
    let path = if kind == "wiki" {
        "wiki/articles"
    } else {
        kind
    };
    format!("/{lang}/{path}/{}", segment(slug))
}

/// Encode a single path segment without allowing a source key to alter the route.
pub fn segment(value: &str) -> String {
    value
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}
#[derive(Clone, Copy)]
pub(crate) struct SourceUnavailable;

fn invalid(lang: &str) -> Response {
    let mut response = StatusCode::BAD_REQUEST.into_response();
    response
        .extensions_mut()
        .insert(oteryn_ui::RefusalMessage(text(lang, "invalid")));
    response
}

async fn show(
    State(state): State<SearchState>,
    Extension(language): Extension<crate::Language>,
    _: RateLimit<WikiSearch>,
    RawQuery(raw): RawQuery,
    query: Result<Query<Filters>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let lang = language.code();
    let Ok(Query(mut filters)) = query else {
        return invalid(lang);
    };
    let character_search = filters.kind == "characters";
    let malformed = (character_search || filters.kind.is_empty())
        && raw.as_deref().is_some_and(|query| {
            let bytes = query.as_bytes();
            percent_encoding::percent_decode(bytes)
                .decode_utf8()
                .is_err()
                || bytes.iter().enumerate().any(|(index, byte)| {
                    *byte == b'%'
                        && !bytes
                            .get(index + 1..index + 3)
                            .is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit))
                })
        });
    if malformed || filters.validate(state.characters.is_some()).is_err() {
        return if character_search {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                text(lang, "invalid-character"),
            )
                .into_response()
        } else {
            invalid(lang)
        };
    }
    let source_disabled = match filters.kind.as_str() {
        "world" => state.world.is_none(),
        "characters" => state.characters.is_none(),
        _ => false,
    };
    let all = filters.kind.is_empty();
    let mut results = Results::default();
    let page = filters.page.unwrap_or(1);
    let searching = !filters.q.is_empty() && !source_disabled;
    if searching && !matches!(filters.kind.as_str(), "world" | "characters") {
        results.add(
            "editorial",
            editorial(&state.pool, lang, &filters)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE),
        );
    }
    let mut world_available = false;
    if let Some(world) = &state.world {
        let mut found = None;
        if searching && (all || filters.kind == "world") {
            let result = world.search(&state.pool, lang, &filters.q, page).await;
            world_available = result.is_ok();
            found = Some(result);
        }
        if !world_available {
            world_available = match (world.selection)().await {
                Ok(selected) => {
                    // Without a published world there is nothing to miss in a wide search.
                    if all && selected.is_none() {
                        found = None;
                    }
                    selected.is_some()
                }
                Err(_) => filters.kind == "world",
            };
        }
        if let Some(result) = found {
            results.add("world", result);
        }
    }
    if searching
        && (all || character_search)
        && let Some(provider) = &state.characters
    {
        match provider(lang.into(), filters.q.clone(), page).await {
            Err(StatusCode::UNPROCESSABLE_ENTITY) if character_search => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    text(lang, "invalid-character"),
                )
                    .into_response();
            }
            // A valid full-text query need not be a character name.
            Err(StatusCode::UNPROCESSABLE_ENTITY) => {}
            result => results.add("characters", result),
        }
    }
    let unavailable = source_disabled || (results.failed && !results.answered);
    let next = page + 1;
    let mut kinds = vec!["editorial", "news", "pages", "events", "wiki"];
    if world_available {
        kinds.push("world");
    }
    kinds.extend(state.characters.as_ref().map(|_| "characters"));
    // Replay the normalized filters on the other language edition.
    let alternate = AlternateUrl::localized(lang, "/search", &query_suffix(&filters));
    let mut response = crate::render(&Page {
        lang,
        filters,
        kinds,
        groups: results.groups,
        partial: results.failed && results.answered,
        next,
        more: results.more && next <= 1000,
        unavailable,
        source_disabled,
    });
    if unavailable && response.status() == StatusCode::OK {
        *response.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
        response.extensions_mut().insert(SourceUnavailable);
    }
    response.extensions_mut().insert(alternate);
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        axum::http::HeaderName::from_static("x-robots-tag"),
        axum::http::HeaderValue::from_static("noindex, follow"),
    );
    response
}

#[cfg(test)]
mod tests;

pub type VisibilityFuture =
    Pin<Box<dyn Future<Output = Result<Option<String>, StatusCode>> + Send>>;
pub type WorldReader = Arc<dyn Fn(String, String) -> VisibilityFuture + Send + Sync>;

/// Candidate keys are never visibility authority. Re-read every candidate with
/// the owning public world API before returning a title or destination.
pub async fn world_search(
    pool: &PgPool,
    lang: &str,
    query: &str,
    page: i64,
    reader: WorldReader,
) -> Result<Vec<Hit>, StatusCode> {
    let pool_for_selection = pool.clone();
    world_search_selected(pool, lang, query, page, reader, Arc::new(move || {
        let pool = pool_for_selection.clone();
        Box::pin(async move {
            sqlx::query_scalar("SELECT version_id::text FROM world_active_version WHERE version_id IS NOT NULL")
                .fetch_optional(&pool).await.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
        })
    })).await
}

pub type SelectionReader = Arc<dyn Fn() -> VisibilityFuture + Send + Sync>;

/// Select and recheck the owning catalogue fence, including for empty searches.
pub async fn world_search_selected(
    pool: &PgPool,
    lang: &str,
    query: &str,
    page: i64,
    reader: WorldReader,
    selection: SelectionReader,
) -> Result<Vec<Hit>, StatusCode> {
    if !["pl", "en"].contains(&lang)
        || !(1..=1000).contains(&page)
        || !(2..=80).contains(&query.chars().count())
    {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let version = selection().await?.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let mut offset = 0i64;
    let mut visible = 0i64;
    let mut hits = vec![];
    loop {
        let rows = sqlx::query(include_str!("search_world.sql"))
            .bind(query)
            .bind(offset)
            .bind(lang)
            .bind(&version)
            .fetch_all(pool)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let exhausted = rows.len() < 21;
        offset += rows.len() as i64;
        for row in rows {
            let kind: String = row
                .try_get("kind")
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            let key: String = row
                .try_get("key")
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            if let Some(title) = reader(kind.clone(), key.clone()).await? {
                let matches: bool = sqlx::query_scalar(
                    "SELECT to_tsvector('simple',$1) @@ plainto_tsquery('simple',$2)",
                )
                .bind(format!("{key} {title}"))
                .bind(query)
                .fetch_one(pool)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
                if !matches {
                    continue;
                }
                let route = match kind.as_str() {
                    "Item" => "items",
                    "Creature" => "creatures",
                    "NPC" => "npcs",
                    "Spell" => "spells",
                    "Quest" => "quests",
                    "Loot" => "loot",
                    "Achievement" => "achievements",
                    "Area" => "areas",
                    _ => continue,
                };
                visible += 1;
                if visible <= (page - 1) * 20 {
                    continue;
                }
                hits.push(Hit {
                    title,
                    href: format!("/{lang}/wiki/{route}/{}", segment(&key)),
                    kind: "world".into(),
                });
                if hits.len() == 21 {
                    if selection().await?.as_deref() != Some(version.as_str()) {
                        return Err(StatusCode::SERVICE_UNAVAILABLE);
                    }
                    return Ok(hits);
                }
            }
        }
        if exhausted {
            if selection().await?.as_deref() != Some(version.as_str()) {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            return Ok(hits);
        }
        if offset >= 21000 {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
    }
}

/// Select only the public presentation name from an approved world entity.
/// Unknown or malformed presentation falls back to the stable public key.
pub fn world_title(data: &serde_json::Value, key: &str, lang: &str) -> String {
    fn label(value: Option<&serde_json::Value>) -> Option<&str> {
        value
            .and_then(serde_json::Value::as_str)
            .filter(|v| !v.is_empty() && v.len() <= 256 && !v.chars().any(char::is_control))
    }

    let body = data
        .get("definition")
        .or_else(|| data.get("declaration"))
        .or_else(|| data.pointer("/bundle/spell"))
        .unwrap_or(data);
    let localized = body.get("names").and_then(|v| v.get(lang));
    let presentation = body.pointer("/semantics/presentation");
    let known_name = presentation
        .filter(|p| p.get("state").and_then(|v| v.as_str()) == Some("KNOWN"))
        .and_then(|p| p.pointer("/value/name"))
        .filter(|n| n.get("state").and_then(|v| v.as_str()) == Some("KNOWN"))
        .and_then(|n| n.get("value"));

    // Match Wiki presentation precedence. An explicitly supplied localized
    // string can fall back to known presentation or the key if it is invalid.
    label(data.pointer("/authoring/profile/details/display_name"))
        .or_else(|| match localized.and_then(serde_json::Value::as_str) {
            Some(_) => label(localized),
            None => label(body.get("display_name")).or_else(|| label(body.get("name"))),
        })
        .or_else(|| label(known_name))
        .unwrap_or(key)
        .to_owned()
}

#[cfg(test)]
#[test]
fn faq_destinations_use_the_answer_route() {
    for lang in ["pl", "en"] {
        assert_eq!(
            destination(lang, "pages", "faq-account-access"),
            format!("/{lang}/faq/account-access")
        );
        assert_eq!(
            destination(lang, "news", "faq-update"),
            format!("/{lang}/news/faq-update")
        );
        assert_eq!(
            destination(lang, "pages", "faq-a/b"),
            format!("/{lang}/faq/a%2Fb")
        );
    }
}
