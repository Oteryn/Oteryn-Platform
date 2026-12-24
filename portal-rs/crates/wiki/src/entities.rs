//! Public world wiki. Editorial bindings use `kind:key` in T13's entity_key.
//! Only the world's public API may supply entity facts; source JSON is never rendered.
use askama::Template;
use axum::{
    Router,
    extract::{MatchedPath, OriginalUri, Path, Query, Request, State, rejection::PathRejection},
    http::{HeaderMap, StatusCode, header},
    middleware::{Next, from_fn_with_state},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use oteryn_world::{Entity, WorldOptions, WorldStore, sprites::public as sprites};
use serde::Deserialize;
use sqlx::PgPool;
use std::{collections::HashMap, path::PathBuf};

use crate::{
    domain::{self, ENTITY_KINDS as KINDS},
    repository::{GuideEntityFilters, PublicRepository},
};

const PAGE_SIZE: usize = 24;
fn world_kind(route: &str) -> &'static str {
    KINDS
        .into_iter()
        .find(|kind| *kind == route)
        .map(oteryn_world::canonical_kind)
        .unwrap_or_default()
}
fn route_kind(family: &str) -> &'static str {
    KINDS
        .into_iter()
        .find(|route| world_kind(route) == family)
        .unwrap_or_default()
}

#[derive(sqlx::FromRow)]
struct SitemapDocument {
    pl: Option<String>,
    en: Option<String>,
    lastmod: String,
    route: Option<String>,
    key: Option<String>,
    total: i64,
}

#[derive(Debug, Clone)]
pub struct EntityState {
    pool: PgPool,
    world: WorldStore,
    enabled: bool,
    catalog: Option<oteryn_world::catalog::CatalogStore>,
    delivery: bool,
    static_dir: PathBuf,
}
impl EntityState {
    pub fn new(pool: PgPool, enabled: bool) -> Self {
        Self {
            world: WorldStore::new(pool.clone(), WorldOptions { enabled }),
            pool,
            enabled,
            catalog: None,
            delivery: false,
            static_dir: sprites::configured_static_dir(),
        }
    }
    pub fn configured(pool: PgPool, ready: std::sync::Arc<std::sync::atomic::AtomicBool>) -> Self {
        let catalog = oteryn_world::catalog::publication_enabled()
            .then(|| oteryn_world::catalog::CatalogStore::configured(pool.clone(), ready));
        let mut state = Self::new(
            pool,
            std::env::var("PORTAL_WIKI_ENTITIES_ENABLED").as_deref() == Ok("true"),
        );
        state.catalog = catalog;
        state.delivery = oteryn_atlas::delivery::wiki_map_links_enabled();
        state
    }
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// The selected native reader, including its configured readiness and source fence.
    pub fn catalog(&self) -> Option<&oteryn_world::catalog::CatalogStore> {
        self.catalog.as_ref()
    }

    /// Read article editions and visible entities from the same publication cut as the wiki.
    pub async fn sitemap(
        &self,
        page: Option<u32>,
    ) -> Result<oteryn_web::seo::EditorialSitemap, StatusCode> {
        use oteryn_web::seo::{EditorialSitemap, MAX_SITEMAP_PAGES, SitemapPage, WIKI_PAGE_SIZE};

        const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
        let selection = if self.enabled {
            self.selected_publication().await?
        } else {
            None
        };
        let version = selection.as_ref().map(|(version, _)| *version);
        let routes = selection.map_or_else(Vec::new, |(_, routes)| routes);
        let kinds: Vec<_> = routes.iter().map(|route| world_kind(route)).collect();
        let offset = i64::from(page.unwrap_or(1).saturating_sub(1)) * WIKI_PAGE_SIZE;
        let mut tx = self.pool.begin().await.map_err(|_| UNAVAILABLE)?;
        sqlx::query("SET LOCAL statement_timeout = '2s'")
            .execute(&mut *tx)
            .await
            .map_err(|_| UNAVAILABLE)?;
        // Include landing pages in the same count and locale snapshot as guide editions.
        let records: Vec<SitemapDocument> =
            sqlx::query_as(
                "WITH guides AS (
                    SELECT 1 AS source, g.id::text AS sort_key, '' AS sort_kind,
                           '/pl/wiki/articles/' || max(r.slug) FILTER (WHERE r.locale='pl') AS pl,
                           '/en/wiki/articles/' || max(r.slug) FILTER (WHERE r.locale='en') AS en,
                           greatest(g.updated_at,g.published_at) AS modified,
                           NULL::text AS route, NULL::text AS key
                    FROM wiki_guides g
                    JOIN wiki_revisions r ON r.guide_id=g.id AND r.version=g.revision_version
                    WHERE g.status='published' AND g.published_at<=statement_timestamp()
                    GROUP BY g.id
                ), documents AS (
                    SELECT 0 AS source, '' AS sort_key, '' AS sort_kind,
                           CASE WHEN NOT $9 OR $1::uuid IS NOT NULL OR EXISTS (
                               SELECT FROM guides WHERE pl IS NOT NULL
                           ) THEN '/pl/wiki' END AS pl,
                           CASE WHEN NOT $9 OR $1::uuid IS NOT NULL OR EXISTS (
                               SELECT FROM guides WHERE en IS NOT NULL
                           ) THEN '/en/wiki' END AS en,
                           NULL::timestamptz AS modified, NULL::text AS route, NULL::text AS key
                    UNION ALL
                    SELECT 0, 'creatures', '', '/pl/wiki/creatures', '/en/wiki/creatures',
                           w.updated_at, NULL, NULL
                    FROM world_versions w
                    WHERE w.id=$1 AND 'creatures'=ANY($3::text[])
                    UNION ALL
                    SELECT * FROM guides
                    UNION ALL
                    SELECT 2, e.key, e.kind, NULL, NULL,
                           greatest(w.updated_at,v.updated_at), kinds.route, e.key
                    FROM world_entities e
                    JOIN world_versions w ON w.id=e.version_id
                    JOIN world_visibility v ON v.kind=e.kind AND v.key=e.key AND v.allowed
                    JOIN unnest($2::text[], $3::text[]) AS kinds(kind, route) ON kinds.kind=e.kind
                    WHERE e.version_id=$1 AND e.publishable
                      AND e.key NOT IN ('.','..') AND e.key !~ '[[:cntrl:]]'
                      AND octet_length(e.key)<=$7
                      AND (CASE WHEN $4 THEN EXISTS (
                          SELECT FROM world_catalog_publication p JOIN world_catalog_versions cv USING(snapshot_id)
                          WHERE p.singleton AND cv.version_id=e.version_id
                      ) ELSE EXISTS (
                          SELECT FROM world_active_version a WHERE a.singleton AND a.version_id=e.version_id
                      ) END)
                )
                SELECT pl,en,coalesce(to_char(modified AT TIME ZONE 'UTC','YYYY-MM-DD'), '') AS lastmod,route,key,
                       CASE WHEN $5=0 AND $8 THEN count(*) OVER () ELSE 0 END AS total
                FROM documents WHERE pl IS NOT NULL OR en IS NOT NULL OR route IS NOT NULL
                ORDER BY source,sort_kind,sort_key COLLATE \"C\"
                LIMIT $6 OFFSET $5",
            )
            .bind(version)
            .bind(&kinds)
            .bind(&routes)
            .bind(self.catalog.is_some())
            .bind(offset)
            .bind(WIKI_PAGE_SIZE)
            .bind(domain::WORLD_KEY_BYTES as i32)
            .bind(page.is_none())
            .bind(self.enabled)
            .fetch_all(&mut *tx)
            .await
            .map_err(|_| UNAVAILABLE)?;
        tx.commit().await.map_err(|_| UNAVAILABLE)?;
        if self.enabled && self.active_version_id().await? != version {
            return Err(UNAVAILABLE);
        }
        if let Some(first) = records.first()
            && first.total > WIKI_PAGE_SIZE
        {
            let pages = (first.total + WIKI_PAGE_SIZE - 1) / WIKI_PAGE_SIZE;
            if pages > MAX_SITEMAP_PAGES as i64 {
                return Err(UNAVAILABLE);
            }
            return Ok(EditorialSitemap::Index(pages as usize));
        }
        let rows = records
            .into_iter()
            .map(
                |SitemapDocument {
                     pl,
                     en,
                     lastmod,
                     route,
                     key,
                     ..
                 }| {
                    let (pl, en) = if let (Some(route), Some(key)) = (&route, key) {
                        let key = segment(&key);
                        (
                            Some(format!("/pl/wiki/{route}/{key}")),
                            Some(format!("/en/wiki/{route}/{key}")),
                        )
                    } else {
                        (pl, en)
                    };
                    SitemapPage { pl, en, lastmod }
                },
            )
            .collect();
        Ok(EditorialSitemap::Pages {
            rows,
            include_static: false,
        })
    }

    async fn active_version_id(&self) -> Result<Option<uuid::Uuid>, StatusCode> {
        match &self.catalog {
            Some(c) if c.unconfigured() => Ok(None),
            Some(c) => c
                .active_version_id()
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE),
            None => self
                .world
                .active_version_id()
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE),
        }
    }
    async fn selection(&self) -> Result<(uuid::Uuid, Vec<&'static str>), StatusCode> {
        self.selected_publication()
            .await?
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)
    }

    async fn selected_publication(
        &self,
    ) -> Result<Option<(uuid::Uuid, Vec<&'static str>)>, StatusCode> {
        if let Some(catalog) = &self.catalog {
            if catalog.unconfigured() {
                return Ok(None);
            }
            return Ok(catalog
                .active_kinds()
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
                .map(|(version, kinds)| {
                    let supported = KINDS
                        .into_iter()
                        .filter(|kind| kinds.contains(&world_kind(kind)));
                    (version, supported.collect())
                }));
        }
        Ok(self
            .active_version_id()
            .await?
            .map(|version| (version, KINDS.to_vec())))
    }

    async fn list_by_kind(
        &self,
        kind: &str,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<Entity>, StatusCode> {
        match &self.catalog {
            Some(c) => c
                .list_by_kind(kind, after, limit)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE),
            None => self
                .world
                .list_by_kind(kind, after, limit)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE),
        }
    }
    async fn get_entity(&self, kind: &str, key: &str) -> Result<Option<Entity>, StatusCode> {
        match &self.catalog {
            Some(c) => c
                .get_entity(kind, key)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE),
            None => self
                .world
                .get_entity(kind, key)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE),
        }
    }

    async fn thumbnails(&self, version: uuid::Uuid, rows: &mut [Row]) {
        // Reviewed sprite mappings are part of the WorldStore publication.
        if self.catalog.is_some() {
            return;
        }
        let Ok(Some(report)) = self.world.import_report(version).await else {
            return;
        };
        if report.status != oteryn_world::VersionStatus::Ready {
            return;
        }
        for kind in ["Item", "Creature", "NPC"] {
            let Some((family, _)) = sprites::mapping_family(kind) else {
                continue;
            };
            let keys: Vec<_> = rows
                .iter()
                .filter(|r| r.kind == kind)
                .map(|r| r.key.as_str())
                .collect();
            if keys.is_empty() {
                continue;
            }
            let mappings = self
                .world
                .get_entities(family, &keys)
                .await
                .unwrap_or_default();
            let urls = sprites::entity_urls(
                &self.static_dir,
                &report.source_commit,
                version,
                kind,
                &mappings,
            )
            .await;
            apply_thumbnails(rows, kind, &urls);
        }
    }

    async fn delivery_link(&self, lang: &str, kind: &str, entity: &Entity) -> Option<String> {
        if !self.delivery {
            return None;
        }
        let link = oteryn_atlas::delivery::wiki_map_link(lang, kind, &entity.key).ok()?;
        if !self
            .world
            .public_snapshot_contains(&entity.kind, &entity.key)
            .await
            .ok()?
        {
            return None;
        }
        // Delivery reads the legacy world publication and its own visibility cut.
        let target = self
            .world
            .get_entity(&entity.kind, &entity.key)
            .await
            .ok()??;
        (target.version_id == entity.version_id)
            .then(|| format!("{link}&version={}", target.version_id))
    }
}
impl oteryn_atlas::web::WikiLinks for EntityState {
    fn visible_keys<'a>(
        &'a self,
        lang: &'a str,
        version: uuid::Uuid,
        kind: &'a str,
        keys: &'a [&'a str],
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = std::collections::HashSet<String>> + Send + 'a>,
    > {
        Box::pin(async move {
            if !self.enabled
                || !matches!(lang, "en" | "pl")
                || !matches!(kind, "npcs" | "creatures")
            {
                return Default::default();
            }
            let keys: Vec<_> = keys
                .iter()
                .copied()
                .filter(|key| domain::world_key(key) && !matches!(*key, "." | ".."))
                .collect();
            if keys.is_empty() {
                return Default::default();
            }
            let entities = match &self.catalog {
                Some(c) => c
                    .get_entities(world_kind(kind), &keys)
                    .await
                    .unwrap_or_default(),
                None => self
                    .world
                    .get_entities(world_kind(kind), &keys)
                    .await
                    .unwrap_or_default(),
            };
            let bindings: Vec<_> = entities
                .iter()
                .filter(|entity| entity.version_id == version)
                .map(|entity| format!("{kind}:{}", entity.key))
                .collect();
            if bindings.is_empty() {
                return Default::default();
            }
            let Ok(editorials) = entity_editorials(&self.pool, &bindings, lang, false).await else {
                return Default::default();
            };
            if self.active_version_id().await != Ok(Some(version)) {
                return Default::default();
            }
            let ambiguous: std::collections::HashSet<_> = editorials
                .iter()
                .filter(|(_, count, _)| *count > 1)
                .map(|(binding, _, _)| binding.as_str())
                .collect();
            bindings
                .iter()
                .filter(|binding| !ambiguous.contains(binding.as_str()))
                .filter_map(|binding| binding.split_once(':').map(|(_, key)| key.to_owned()))
                .collect()
        })
    }
}

/// Mounts entity routes and extends the existing home/search without replacing T13 routes.
pub fn mount(app: Router, state: EntityState) -> Router {
    let mut entities = Router::new()
        .route("/wiki/{kind}/{key}", get(detail))
        .route("/{locale}/wiki/{kind}", get(list))
        .route("/{locale}/wiki/{kind}/{key}", get(detail));
    for kind in KINDS {
        entities = entities.route(&format!("/wiki/{kind}"), get(list));
    }
    app.merge(entities.with_state(state.clone()))
        .layer(from_fn_with_state(state, dispatch))
        .layer(axum::middleware::from_fn(policy))
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Filters {
    #[serde(default)]
    q: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    classification: String,
    #[serde(default)]
    kind: String,
    page: Option<i64>,
}
impl Filters {
    fn has_entity_filters(&self) -> bool {
        !self.kind.is_empty() || !self.category.is_empty() || !self.classification.is_empty()
    }

    fn suffix(&self) -> String {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query.extend_pairs(
            [
                ("q", &self.q),
                ("kind", &self.kind),
                ("category", &self.category),
                ("classification", &self.classification),
            ]
            .into_iter()
            .filter(|(_, value)| !value.is_empty()),
        );
        if let Some(number) = self.page {
            query.append_pair("page", &number.to_string());
        }
        let query = query.finish();
        if query.is_empty() {
            query
        } else {
            format!("?{query}")
        }
    }

    fn validate(&mut self) -> Result<(), StatusCode> {
        if self.q.len() > 1024 || self.q.chars().any(char::is_control) {
            return Err(StatusCode::BAD_REQUEST);
        }
        self.q =
            domain::search(&self.q, self.page.unwrap_or(1)).map_err(|_| StatusCode::BAD_REQUEST)?;
        if [&self.category, &self.classification]
            .iter()
            .any(|v| v.len() > 80 || v.chars().any(char::is_control))
            || (!self.kind.is_empty() && !KINDS.contains(&self.kind.as_str()))
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok(())
    }
}
fn language(uri: &axum::http::Uri, headers: &HeaderMap) -> Result<&'static str, StatusCode> {
    crate::web::locale(uri, headers).map_err(|_| StatusCode::NOT_FOUND)
}

fn t(lang: &str, key: &str) -> String {
    let source = if lang == "pl" {
        include_str!("entities/pl.ftl")
    } else {
        include_str!("entities/en.ftl")
    };
    let Ok(id) = lang.parse::<unic_langid::LanguageIdentifier>() else {
        return String::new();
    };
    let mut bundle = fluent_bundle::FluentBundle::new(vec![id]);
    let Ok(resource) = fluent_bundle::FluentResource::try_new(source.into()) else {
        return String::new();
    };
    if bundle.add_resource(resource).is_err() {
        return String::new();
    }
    bundle
        .get_message(key)
        .and_then(|m| m.value())
        .map(|v| bundle.format_pattern(v, None, &mut vec![]).into_owned())
        .unwrap_or_default()
}
fn error(status: StatusCode, lang: &str) -> Response {
    let key = match status {
        StatusCode::NOT_FOUND => "missing",
        StatusCode::BAD_REQUEST => "invalid",
        _ => "unavailable",
    };
    crate::web::notice(status, lang, t(lang, key))
}
fn render<T: Template>(page: T) -> Response {
    match page.render() {
        Ok(html) => Html(html).into_response(),
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "en"),
    }
}
fn segment(value: &str) -> String {
    value
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}
fn body(entity: &Entity) -> &serde_json::Value {
    entity
        .data
        .get("definition")
        .or_else(|| entity.data.get("declaration"))
        .or_else(|| entity.data.pointer("/bundle/spell"))
        .unwrap_or(&entity.data)
}
fn scalar<'a>(data: &'a serde_json::Value, field: &str) -> &'a str {
    data.get(field)
        .and_then(|v| v.as_str())
        .filter(|v| v.len() <= 256 && !v.chars().any(char::is_control))
        .unwrap_or_default()
}
fn name(entity: &Entity, lang: &str) -> String {
    let data = body(entity);
    if let Some(details) = entity.data.pointer("/authoring/profile/details") {
        let value = scalar(details, "display_name");
        if !value.is_empty() {
            return value.into();
        }
    }
    let localized = data
        .get("names")
        .and_then(|v| v.get(lang))
        .and_then(|v| v.as_str());
    let value = localized
        .or_else(|| {
            ["display_name", "name"]
                .iter()
                .map(|key| scalar(data, key))
                .find(|v| !v.is_empty())
        })
        .unwrap_or_default();
    if !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control) {
        return value.into();
    }
    if let Some(presentation) = data.pointer("/semantics/presentation")
        && presentation.get("state").and_then(|v| v.as_str()) == Some("KNOWN")
        && let Some(name) = presentation.pointer("/value/name")
        && name.get("state").and_then(|v| v.as_str()) == Some("KNOWN")
    {
        let value = scalar(name, "value");
        if !value.is_empty() {
            return value.into();
        }
    }
    entity.key.clone()
}
/// Facts of a catalogue spell (`carrier` marks the payload). An absent or
/// unexpected value is left out, never shown as zero or "no".
fn spell_facts(data: &serde_json::Value, lang: &str) -> Vec<(String, String)> {
    let carrier = match scalar(data, "carrier") {
        "instant" => "carrier-instant",
        "rune" => "carrier-rune",
        _ => return Vec::new(),
    };
    let mut facts = vec![(t(lang, "carrier"), t(lang, carrier))];
    let mut push = |field: &str, value: String| {
        if !value.is_empty() {
            facts.push((t(lang, field), value));
        }
    };
    push("words", scalar(data, "words").into());
    let vocations: Vec<_> = data
        .get("vocations")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .collect();
    push("vocations", vocations.join(", "));
    for field in ["level", "magic_level", "mana", "soul"] {
        if let Some(value) = data.get(field).filter(|v| v.is_number()) {
            push(field, value.to_string());
        }
    }
    for field in ["premium", "wheel_unlock"] {
        if let Some(value) = data.get(field).and_then(|v| v.as_bool()) {
            push(field, t(lang, if value { "yes" } else { "no" }));
        }
    }
    let groups: Vec<_> = data
        .get("groups")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|group| {
            let name = scalar(group, "group");
            let cooldown = group.get("cooldown_ms").filter(|v| v.is_number())?;
            (!name.is_empty()).then(|| format!("{name} ({cooldown} ms)"))
        })
        .collect();
    push("groups", groups.join(", "));
    facts
}
struct Row {
    kind: String,
    key: String,
    thumbnail: Option<String>,
    title: String,
    href: String,
    category: String,
    classification: String,
}
fn row(entity: &Entity, lang: &str) -> Row {
    Row {
        kind: entity.kind.clone(),
        key: entity.key.clone(),
        thumbnail: None,
        title: name(entity, lang),
        href: format!(
            "/{lang}/wiki/{}/{}",
            route_kind(&entity.kind),
            segment(&entity.key)
        ),
        category: scalar(body(entity), "category").into(),
        classification: scalar(body(entity), "classification").into(),
    }
}
fn apply_thumbnails(rows: &mut [Row], kind: &str, urls: &HashMap<String, String>) {
    for row in rows.iter_mut().filter(|row| row.kind == kind) {
        row.thumbnail = urls.get(&row.key).cloned();
    }
}

impl Row {
    fn has_sprite_family(&self) -> bool {
        sprites::mapping_family(&self.kind).is_some()
    }
}

#[derive(Template)]
#[template(path = "wiki/entities_list.html", config = "wiki_askama.toml")]
struct Listing {
    lang: &'static str,
    filters: Filters,
    rows: Vec<Row>,
    guides: Vec<domain::Translation>,
    version: Option<String>,
    kinds: Vec<&'static str>,
    missing_kinds: Vec<&'static str>,
    partial: bool,
    suffix: String,
    next: i64,
    title: String,
    route: String,
    per_type: bool,
}
impl Listing {
    fn selected(&self, kind: &str) -> bool {
        self.filters.kind == kind
    }
    fn t(&self, key: &str) -> String {
        t(self.lang, key)
    }
}
async fn collect(
    state: &EntityState,
    version: uuid::Uuid,
    kinds: &[&str],
    filters: &Filters,
    lang: &str,
) -> Result<Vec<Row>, StatusCode> {
    let mut rows = Vec::new();
    let needed = filters.page.unwrap_or(1) as usize * PAGE_SIZE + 1;
    'kinds: for kind in kinds {
        let mut after = None;
        // Bounded scan through the public keyset API. Never silently truncate results.
        for batch in 0..100 {
            let entities = state
                .list_by_kind(world_kind(kind), after.as_deref(), 1000)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            for entity in &entities {
                if entity.version_id != version {
                    return Err(StatusCode::SERVICE_UNAVAILABLE);
                }
                let row = row(entity, lang);
                if (filters.category.is_empty() || row.category == filters.category)
                    && (filters.classification.is_empty()
                        || row.classification == filters.classification)
                    && (filters.q.is_empty()
                        || row.title.to_lowercase().contains(&filters.q.to_lowercase())
                        || entity
                            .key
                            .to_lowercase()
                            .contains(&filters.q.to_lowercase()))
                {
                    rows.push(row);
                    if rows.len() == needed {
                        break 'kinds;
                    }
                }
            }
            after = entities.last().map(|e| e.key.clone());
            if entities.len() < 1000 {
                break;
            }
            if batch == 99 {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
        }
    }
    if state
        .active_version_id()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        != Some(version)
    {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    Ok(rows)
}
enum ListingRoute {
    Home,
    Search,
    Kind(String),
}

async fn listing(
    state: &EntityState,
    lang: &'static str,
    mut filters: Filters,
    route: ListingRoute,
) -> Response {
    if !state.enabled {
        return error(StatusCode::NOT_FOUND, lang);
    }
    if let Err(status) = filters.validate() {
        return error(status, lang);
    }
    // The language switch keeps the request's own filters; the kind route supplies its kind.
    let suffix = filters.suffix();
    let search = matches!(route, ListingRoute::Search);
    let route = match route {
        ListingRoute::Home => "/wiki".into(),
        ListingRoute::Search => "/wiki/search".into(),
        ListingRoute::Kind(kind) => {
            let route = format!("/wiki/{kind}");
            filters.kind = kind;
            route
        }
    };
    let filtered = filters.has_entity_filters();
    let empty_search = search && filters.q.is_empty() && !filtered;
    let selected = state.selection().await;
    let mut kinds = Vec::new();
    let mut missing_kinds = Vec::new();
    let mut searched_kinds = Vec::new();
    let mut version = None;
    let mut rows = Vec::new();
    match selected {
        Ok((active, supported)) => {
            kinds = supported;
            if filters.kind.is_empty() {
                searched_kinds.clone_from(&kinds);
                missing_kinds = KINDS
                    .into_iter()
                    .filter(|kind| !kinds.contains(kind))
                    .collect();
            } else if kinds.contains(&filters.kind.as_str()) {
                searched_kinds.push(filters.kind.as_str());
            } else {
                return error(StatusCode::SERVICE_UNAVAILABLE, lang);
            }
            let result = if empty_search {
                Ok(Vec::new())
            } else if filtered && searched_kinds.is_empty() {
                Err(StatusCode::SERVICE_UNAVAILABLE)
            } else {
                collect(state, active, &searched_kinds, &filters, lang).await
            };
            match result {
                Ok(found) => {
                    rows = found;
                    version = Some(active);
                }
                Err(status) if filtered => return error(status, lang),
                Err(_) => kinds.clear(),
            }
        }
        Err(status) if filtered => return error(status, lang),
        Err(_) => {}
    }
    let number = filters.page.unwrap_or(1);
    let start = (number as usize - 1) * PAGE_SIZE;
    let next = if rows.len() > start + PAGE_SIZE {
        number + 1
    } else {
        0
    };
    let mut rows: Vec<_> = rows.into_iter().skip(start).take(PAGE_SIZE).collect();
    if let Some(active) = version.filter(|_| rows.iter().any(Row::has_sprite_family)) {
        state.thumbnails(active, &mut rows).await;
    }
    let repo = PublicRepository::new(state.pool.clone());
    let scope = version
        .filter(|_| filtered)
        .map(|version| GuideEntityFilters {
            version,
            kinds: &searched_kinds,
            category: &filters.category,
            classification: &filters.classification,
        });
    let guides = if search || filters.kind.is_empty() {
        match repo
            .search_scoped(lang, &filters.q, number, !search, scope)
            .await
        {
            Ok(v) => v,
            Err(_) => return error(StatusCode::SERVICE_UNAVAILABLE, lang),
        }
    } else {
        vec![]
    };
    if version.is_none() && guides.is_empty() {
        return error(StatusCode::SERVICE_UNAVAILABLE, lang);
    }
    let more_guides = if guides.len() == 12 && number < 1000 {
        match repo
            .search_scoped(lang, &filters.q, number + 1, !search, scope)
            .await
        {
            Ok(rows) => !rows.is_empty(),
            Err(_) => return error(StatusCode::SERVICE_UNAVAILABLE, lang),
        }
    } else {
        false
    };
    if (filtered || rows.iter().any(|row| row.thumbnail.is_some()))
        && state.active_version_id().await.ok().flatten() != version
    {
        return error(StatusCode::SERVICE_UNAVAILABLE, lang);
    }
    let next = if more_guides { number + 1 } else { next };
    let title = if filters.kind.is_empty() {
        t(lang, "wiki")
    } else {
        t(lang, &filters.kind)
    };
    let next = if number < 1000 { next } else { 0 };
    let per_type = !search && !filters.kind.is_empty();
    let other = if lang == "en" { "pl" } else { "en" };
    let alternate = format!("/{other}{route}{suffix}");
    let mut response = render(Listing {
        per_type,
        route,
        suffix,
        lang,
        filters,
        rows,
        guides,
        version: version.map(|version| version.to_string()),
        kinds,
        partial: version.is_some() && !missing_kinds.is_empty(),
        missing_kinds,
        next,
        title,
    });
    response
        .extensions_mut()
        .insert(oteryn_web::chrome::AlternateUrl(alternate));
    response
}
#[derive(Deserialize)]
struct EntityKind {
    kind: String,
}

async fn list(
    params: Result<Path<EntityKind>, PathRejection>,
    State(state): State<EntityState>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    query: Result<Query<Filters>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let kind = match params {
        Ok(Path(params)) => params.kind,
        Err(_) if uri.path().starts_with("/wiki/") => {
            uri.path().rsplit('/').next().unwrap_or_default().to_owned()
        }
        Err(rejection) => return rejection.into_response(),
    };
    let lang = match language(&uri, &headers) {
        Ok(v) => v,
        Err(s) => return error(s, "en"),
    };
    if !KINDS.contains(&kind.as_str()) {
        return error(StatusCode::NOT_FOUND, lang);
    }
    // Historical articles can still own a slug now reserved for an entity kind.
    if uri.path().starts_with("/wiki/") {
        let repo = PublicRepository::new(state.pool.clone());
        match crate::web::legacy_article_redirect(&repo, &uri, lang).await {
            Ok(response) => return response,
            Err(domain::Error::NotFound) => {}
            Err(_) => return error(StatusCode::SERVICE_UNAVAILABLE, lang),
        }
    }
    let filters = match query {
        Ok(Query(v)) => v,
        Err(_) => return error(StatusCode::BAD_REQUEST, lang),
    };
    if !filters.kind.is_empty() && filters.kind != kind {
        return error(StatusCode::BAD_REQUEST, lang);
    }
    listing(&state, lang, filters, ListingRoute::Kind(kind)).await
}
async fn dispatch(
    State(state): State<EntityState>,
    params: Result<Path<EntityKind>, PathRejection>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    let home = matches!(path, "/wiki" | "/en/wiki" | "/pl/wiki");
    let search = matches!(path, "/wiki/search" | "/en/wiki/search" | "/pl/wiki/search");
    let entity = path.split_once("/wiki/").is_some_and(|(_, suffix)| {
        KINDS.contains(&suffix)
            || params.is_ok_and(|Path(params)| KINDS.contains(&params.kind.as_str()))
    });
    let read = matches!(
        *request.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    );
    if read
        && request.extensions().get::<MatchedPath>().is_none()
        && !search
        && !entity
        && path
            .strip_prefix("/wiki/")
            .is_some_and(|slug| !slug.is_empty() && !slug.contains('/'))
    {
        let (parts, _) = request.into_parts();
        return oteryn_web::redirects::redirect(OriginalUri(parts.uri), parts.headers).await;
    }
    if !read || !state.enabled || (!home && !search && !entity) {
        return next.run(request).await;
    }
    let lang = match language(request.uri(), request.headers()) {
        Ok(v) => v,
        Err(s) => return error(s, "en"),
    };
    // Preserve the shared search abuse boundary when extending T13's route.
    {
        use axum::extract::FromRequestParts;
        let (mut parts, body) = request.into_parts();
        parts
            .extensions
            .insert(oteryn_web::ratelimit::RateLimiter::new(state.pool.clone()));
        parts.extensions.insert(if lang == "pl" {
            oteryn_web::Language::Pl
        } else {
            oteryn_web::Language::En
        });
        if let Err(rejection) = oteryn_web::ratelimit::RateLimit::<oteryn_web::ratelimit::WikiSearch>::from_request_parts(&mut parts, &()).await { return rejection.into_response() }
        let request = Request::from_parts(parts, body);
        if entity {
            return next.run(request).await;
        }
        dispatch_listing(state, request, lang, search).await
    }
}
async fn policy(request: Request, next: Next) -> Response {
    let path = request.uri().path();
    let wiki = path.split('/').any(|part| part == "wiki");
    let vary = crate::web::language_vary(path);
    let head = request.method() == axum::http::Method::HEAD;
    let mut response = next.run(request).await;
    if wiki {
        for (name, value) in [
            ("cache-control", "no-store"),
            ("vary", vary),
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
        ] {
            response
                .headers_mut()
                .insert(name, header::HeaderValue::from_static(value));
        }
        if head {
            *response.body_mut() = axum::body::Body::empty();
        }
    }
    response
}
async fn dispatch_listing(
    state: EntityState,
    request: Request,
    lang: &'static str,
    search: bool,
) -> Response {
    let filters = match Query::<Filters>::try_from_uri(request.uri()) {
        Ok(Query(v)) => v,
        Err(_) => return error(StatusCode::BAD_REQUEST, lang),
    };
    let route = if search {
        ListingRoute::Search
    } else {
        ListingRoute::Home
    };
    let mut response = listing(&state, lang, filters, route).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        header::VARY,
        header::HeaderValue::from_static(crate::web::language_vary(request.uri().path())),
    );
    response
}
#[derive(Template)]
#[template(path = "wiki/entity.html", config = "wiki_askama.toml")]
struct Detail {
    entity: Row,
    delivery_link: Option<String>,
    lang: &'static str,
    title: String,
    kind: String,
    key: String,
    version: String,
    classification: String,
    facts: Vec<(String, String)>,
    editorial: String,
    route: String,
    suffix: String,
}
impl Detail {
    fn t(&self, key: &str) -> String {
        t(self.lang, key)
    }

    fn delivery_label(&self) -> String {
        self.t(if self.kind == "creatures" {
            "creature-loot"
        } else {
            "item-sources"
        })
    }
}
async fn entity_editorials(
    pool: &PgPool,
    bindings: &[String],
    lang: &str,
    include_markdown: bool,
) -> Result<Vec<(String, i64, Option<String>)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT binding, matches, markdown
         FROM unnest($1::text[]) AS bindings(binding)
         CROSS JOIN LATERAL (
             SELECT COUNT(*) AS matches, MIN(markdown) AS markdown
             FROM (
                 SELECT CASE WHEN $3 THEN r.markdown END AS markdown
                 FROM wiki_guides g
                 JOIN wiki_revisions r ON r.guide_id=g.id AND r.version=g.revision_version
                 WHERE COALESCE(g.entity_key_extended,g.entity_key)=binding
                   AND g.status='published' AND g.published_at<=now() AND r.locale=$2
                 LIMIT 2
             ) AS published
         ) AS editorial
         WHERE matches>0",
    )
    .bind(bindings)
    .bind(lang)
    .bind(include_markdown)
    .fetch_all(pool)
    .await
}

#[derive(Deserialize)]
struct DetailQuery {
    version: Option<uuid::Uuid>,
}

async fn detail(
    State(state): State<EntityState>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    axum::extract::Path(params): axum::extract::Path<std::collections::HashMap<String, String>>,
) -> Response {
    let lang = match language(&uri, &headers) {
        Ok(v) => v,
        Err(s) => return error(s, "en"),
    };
    if !state.enabled {
        return error(StatusCode::NOT_FOUND, lang);
    }
    let kind = params.get("kind").map(String::as_str).unwrap_or_default();
    let key = params.get("key").map(String::as_str).unwrap_or_default();
    if !KINDS.contains(&kind) || !domain::world_key(key) || matches!(key, "." | "..") {
        return error(StatusCode::NOT_FOUND, lang);
    }
    let Ok(Query(query)) = Query::<DetailQuery>::try_from_uri(&uri) else {
        return error(StatusCode::NOT_FOUND, lang);
    };
    let entity = match state.get_entity(world_kind(kind), key).await {
        Ok(Some(v)) if query.version.is_none_or(|version| version == v.version_id) => v,
        Ok(_) => return error(StatusCode::NOT_FOUND, lang),
        Err(_) => return error(StatusCode::SERVICE_UNAVAILABLE, lang),
    };
    let mut facts = Vec::new();
    for field in [
        "health",
        "experience",
        "speed",
        "armor",
        "defense",
        "attack",
        "weight",
        "grade",
        "points",
        "cooldown_ms",
    ] {
        let value = body(&entity)
            .get(field)
            .or_else(|| {
                entity
                    .data
                    .pointer("/authoring/profile")
                    .and_then(|v| v.get(field))
            })
            .or_else(|| {
                entity
                    .data
                    .pointer("/authoring/profile/details")
                    .and_then(|v| v.get(field))
            });
        let hidden_health = field == "health"
            && entity
                .data
                .pointer("/authoring/profile/details/flags/health_hidden")
                .is_some_and(|v| v != &serde_json::Value::Bool(false));
        if let Some(value) = value.filter(|v| v.is_number() && !hidden_health) {
            facts.push((t(lang, field), value.to_string()));
        }
    }
    if entity.kind == "Spell" {
        facts.extend(spell_facts(body(&entity), lang));
    }
    // A publication-pinned link requires a resolvable editorial binding.
    let markdown = entity_editorials(&state.pool, &[format!("{kind}:{key}")], lang, true).await;
    let editorial = match markdown.as_deref() {
        Ok([(_, 1, Some(source))]) => domain::render(source),
        Ok([]) => String::new(),
        Ok(_) if query.version.is_none() => String::new(),
        _ => return error(StatusCode::SERVICE_UNAVAILABLE, lang),
    };
    let delivery_link = state.delivery_link(lang, kind, &entity).await;
    let mut card = row(&entity, lang);
    if card.has_sprite_family() {
        state
            .thumbnails(entity.version_id, std::slice::from_mut(&mut card))
            .await;
    }
    // Recheck after editorial, thumbnail and delivery I/O so a world switch or visibility denial cannot mix versions.
    match state.get_entity(world_kind(kind), key).await {
        Ok(Some(current)) if current.version_id == entity.version_id => {}
        Ok(None) => return error(StatusCode::NOT_FOUND, lang),
        Ok(_) if query.version.is_some() => return error(StatusCode::NOT_FOUND, lang),
        _ => return error(StatusCode::SERVICE_UNAVAILABLE, lang),
    }
    render(Detail {
        title: card.title.clone(),
        entity: card,
        route: format!("/wiki/{kind}/{}", segment(key)),
        suffix: query
            .version
            .map_or_else(String::new, |version| format!("?version={version}")),
        lang,
        kind: kind.into(),
        key: key.into(),
        version: entity.version_id.to_string(),
        classification: scalar(body(&entity), "classification").into(),
        delivery_link,
        facts,
        editorial,
    })
}

#[cfg(test)]
mod tests;
