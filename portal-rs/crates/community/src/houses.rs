//! G-4 house catalogue. Ingest evidence never grants public owner visibility.
use crate::{v2_watermark::Part, world_directories::WorldPicker};
use askama::Template;
use axum::{
    Extension, Router,
    extract::{OriginalUri, RawQuery, Request, State},
    http::{StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use oteryn_internal_api::guard::{self, IdentityMap, JsonRule, RoutePolicy};
use oteryn_web::chrome::{AlternateUrl, accepts_html};
use sqlx::{PgPool, Row};
use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
#[path = "houses_ingest.rs"]
mod houses_ingest;
#[path = "houses_schema.rs"]
mod houses_schema;
/// Implementations must resolve current identities without name reuse and prove
/// current profile/house visibility, including guild-member privacy where needed.
/// A displayed owner name is never an ownership or authorization join.
pub trait OwnerVisibility: Send + Sync {
    fn visible<'a>(
        &'a self,
        world: &'a str,
        kind: &'a str,
        name: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>>;
}
#[derive(Debug)]
pub struct DenyOwners;
impl OwnerVisibility for DenyOwners {
    fn visible<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async { false })
    }
}
#[derive(Clone, Debug, Default)]
pub struct Config {
    pub ingest: crate::ingest::Config,
    pub serving_enabled: bool,
}
#[derive(Clone)]
struct Houses {
    serving_qualified: bool,
    db: PgPool,
    config: Config,
    privacy: Arc<dyn OwnerVisibility>,
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
pub fn router<S: Clone + Send + Sync + 'static>(
    db: PgPool,
    identities: Arc<IdentityMap>,
    privacy: Arc<dyn OwnerVisibility>,
    config: Config,
) -> Router<S> {
    routes(db, identities, privacy, config, Part::All, true)
}
fn routes<S: Clone + Send + Sync + 'static>(
    db: PgPool,
    identities: Arc<IdentityMap>,
    privacy: Arc<dyn OwnerVisibility>,
    config: Config,
    part: Part,
    serving_qualified: bool,
) -> Router<S> {
    let state = Houses {
        serving_qualified,
        db,
        config: config.clone(),
        privacy,
    };
    let mut app = Router::new();
    for (path, bound) in [("house", 2048), ("watermark", 512)] {
        if !part.includes(path) {
            continue;
        }
        let route = Router::new()
            .route(
                &format!("/internal/v2/game-public/{path}"),
                post(houses_ingest::handle),
            )
            .layer(axum::Extension(path == "watermark"));
        app = app.merge(guard::protect(
            route,
            identities.clone(),
            RoutePolicy {
                enabled: config.ingest.enabled
                    && houses_schema::authority(&config.ingest.source_authority),
                group: "game-public".into(),
                max_body_bytes: bound,
                max_json_depth: 5,
                json: JsonRule::Object,
            },
        ));
    }
    for prefix in ["", "/pl", "/en"]
        .into_iter()
        .filter(|_| part != Part::Watermark)
    {
        app = app
            .route(&format!("{prefix}/houses"), get(page))
            .route(&format!("{prefix}/houses/{{key}}"), get(page));
    }
    app.with_state(state)
        .layer(axum::middleware::from_fn(headers))
}
/// The shared V2 watermark is mounted once by [`crate::v2_watermark`].
pub fn configured_router<S: Clone + Send + Sync + 'static>(db: PgPool) -> Router<S> {
    configured(db, Part::Payload)
}
/// Only the guarded watermark route, for [`crate::v2_watermark::router`].
pub fn configured_watermark_router(db: PgPool) -> Router {
    configured(db, Part::Watermark)
}
fn configured<S: Clone + Send + Sync + 'static>(db: PgPool, part: Part) -> Router<S> {
    let prerequisite = std::env::var("PORTAL_PUBLIC_PROJECTIONS_ENABLED").as_deref() == Ok("true")
        && oteryn_core::restricted_environment(|key| std::env::var(key).ok());
    let identities = std::env::var("PORTAL_PUBLIC_PROJECTIONS_SAN")
        .ok()
        .and_then(|s| guard::Identity::san(&s).ok())
        .and_then(|identity| {
            IdentityMap::new(vec![guard::Binding {
                identity,
                group: "game-public".into(),
            }])
            .ok()
        })
        .unwrap_or_default();
    routes(
        db,
        Arc::new(identities),
        Arc::new(DenyOwners),
        Config {
            ingest: crate::ingest::Config {
                enabled: prerequisite
                    && std::env::var("PORTAL_HOUSES_INGEST_ENABLED").as_deref() == Ok("true"),
                source_authority: std::env::var("PORTAL_PUBLIC_PROJECTIONS_AUTHORITY")
                    .unwrap_or_default(),
            },
            serving_enabled: crate::world_directories::houses_enabled(|key| {
                std::env::var(key).ok()
            }),
        },
        part,
        crate::deaths::g4_public_serving_qualified(|key| std::env::var(key).ok()),
    )
}
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Query {
    world: Option<String>,
    page: Option<usize>,
}
const PAGE_SIZE: usize = 50;
const MAX_PAGE: usize = 1_000_000;
struct House {
    name: String,
    world: String,
    world_name: String,
    key: String,
    kind: String,
    town: String,
    size: String,
    beds: String,
    rent: String,
    status: String,
    extras: Vec<(String, String)>,
}
#[derive(Template)]
#[template(path = "houses/page.html", config = "src/houses.askama.toml")]
struct Page {
    lang: &'static str,
    labels: Vec<String>,
    houses: Vec<House>,
    previous: String,
    next: String,
    unavailable: bool,
    detail: bool,
    base: String,
    back: String,
    picker: WorldPicker,
}
fn label(en: bool, key: &str) -> String {
    let mut bundle = fluent_bundle::FluentBundle::new(vec![if en {
        unic_langid::langid!("en")
    } else {
        unic_langid::langid!("pl")
    }]);
    let source = if en {
        include_str!("../../../templates/houses/en.ftl")
    } else {
        include_str!("../../../templates/houses/pl.ftl")
    };
    if let Ok(resource) = fluent_bundle::FluentResource::try_new(source.to_owned()) {
        let _ = bundle.add_resource(resource);
    }
    bundle
        .get_message(key)
        .and_then(|m| m.value())
        .map(|p| bundle.format_pattern(p, None, &mut vec![]).into_owned())
        .unwrap_or_default()
}
fn timestamp(value: &str) -> Option<String> {
    time::OffsetDateTime::from_unix_timestamp(value.parse().ok()?)
        .ok()?
        .format(&time::format_description::well_known::Rfc3339)
        .ok()
}
/// Names of the area keys that houses carry, from published and allow-listed World
/// content. The Game catalogue's town wins over an atlas area of the same key. A name
/// is display only, so a failed read falls back to the key-derived label instead of
/// hiding houses.
async fn town_names(db: &PgPool, keys: &[String]) -> std::collections::HashMap<String, String> {
    sqlx::query_as::<_, (String, String)>(
        "SELECT named.area_key, named.name FROM (
             SELECT 1 AS priority, e.key AS area_key, e.data->>'name' AS name
             FROM world_entities e
             JOIN world_active_version a ON a.version_id=e.version_id
             JOIN world_versions r ON r.id=e.version_id AND r.status='ready'
             JOIN world_visibility v ON v.kind=e.kind AND v.key=e.key AND v.allowed
             WHERE e.publishable AND e.kind='Area' AND e.key=ANY($1)
               AND jsonb_typeof(e.data->'name')='string'
             UNION ALL
             SELECT 2, e.data->>'area_key', e.data->>'name'
             FROM world_entities e
             JOIN world_catalog_versions c ON c.version_id=e.version_id
             JOIN world_catalog_publication p ON p.singleton AND p.snapshot_id=c.snapshot_id
             JOIN world_visibility v ON v.kind=e.kind AND v.key=e.key AND v.allowed
             WHERE e.publishable AND e.kind='Town' AND e.data->>'area_key'=ANY($1)
               AND jsonb_typeof(e.data->'name')='string'
         ) named WHERE named.name<>'' ORDER BY named.priority",
    )
    .bind(keys)
    .fetch_all(db)
    .await
    .map_or_else(
        |error| {
            tracing::warn!(%error, "house town names unavailable");
            Default::default()
        },
        |rows| rows.into_iter().collect(),
    )
}
/// `oteryn:content.area.city.liberty_bay` reads "Liberty Bay", and so do region and
/// subregion keys; any other shape is shown as published.
fn town_label(raw: &str) -> String {
    let words: Option<Vec<String>> = raw
        .strip_prefix("oteryn:content.area.")
        .and_then(|rest| rest.split_once('.'))
        .filter(|(level, _)| matches!(*level, "city" | "region" | "subregion"))
        .and_then(|(_, slug)| {
            slug.split('_')
                .map(|word| {
                    let mut chars = word.chars();
                    let first = chars.next()?;
                    word.bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                        .then(|| format!("{}{}", first.to_ascii_uppercase(), chars.as_str()))
                })
                .collect()
        });
    words.map_or_else(|| raw.to_owned(), |words| words.join(" "))
}
async fn load(
    state: &Houses,
    picker: &WorldPicker,
    key: Option<&str>,
    en: bool,
    start: usize,
) -> Result<(Vec<House>, bool), StatusCode> {
    let unavailable = StatusCode::SERVICE_UNAVAILABLE;
    let world = picker.selected();
    if !state.serving_qualified {
        return Err(unavailable);
    }
    let privacy_cut = crate::privacy::Cut::read(&state.db)
        .await
        .map_err(|_| unavailable)?;
    // One committed statement covers the watermark, shared epoch and the page's
    // rows. The watermark row survives an empty page; no row means no authority.
    // Withdrawn houses and unregistered Worlds are excluded before paging, while
    // the observed bound covers every row in scope, not only this page.
    let (world_ids, world_names): (Vec<_>, Vec<_>) = picker.options().iter().cloned().unzip();
    let rows = sqlx::query(
        r#"SELECT m.epoch::text AS generation, m.complete_through,
             EXISTS(SELECT 1 FROM public_houses_v2 o
                    WHERE o.epoch=m.epoch AND o.source_authority=m.source_authority
                      AND ($2::text IS NULL OR o.payload->>'world_id'=$2)
                      AND ($3::text IS NULL OR o.payload->>'house_key'=$3)
                      AND o.observed > m.complete_through) AS ahead,
             p.payload, p.world_name
           FROM public_houses_v2_watermark m
           JOIN public_projection_state s ON s.id=1 AND s.highest_epoch=m.epoch
           LEFT JOIN LATERAL (
             SELECT h.subject, h.payload, w.name AS world_name
             FROM public_houses_v2 h
             JOIN unnest($4::text[], $5::text[]) AS w(id, name) ON w.id=h.payload->>'world_id'
             WHERE h.epoch=m.epoch AND h.source_authority=m.source_authority
               AND ($2::text IS NULL OR h.payload->>'world_id'=$2)
               AND ($3::text IS NULL OR h.payload->>'house_key'=$3)
               AND h.payload->'house'->0 IS NOT NULL
             ORDER BY h.payload->'house'->0->>'name' COLLATE "C", w.name COLLATE "C",
                      h.payload->>'house_key' COLLATE "C", h.subject COLLATE "C"
             LIMIT $6 OFFSET $7
           ) p ON true
           WHERE m.id=1 AND NOT public_projection_conflicted('house') AND m.source_authority=$1
           ORDER BY p.payload->'house'->0->>'name' COLLATE "C", p.world_name COLLATE "C",
                    p.payload->>'house_key' COLLATE "C", p.subject COLLATE "C""#,
    )
    .bind(&state.config.ingest.source_authority)
    .bind(world)
    .bind(key)
    .bind(&world_ids)
    .bind(&world_names)
    .bind(PAGE_SIZE as i64 + 1)
    .bind(start as i64)
    .fetch_all(&state.db)
    .await
    .map_err(|_| unavailable)?;
    let Some(cut) = rows.first() else {
        return Err(unavailable);
    };
    let generation: String = cut.try_get("generation").map_err(|_| unavailable)?;
    let complete: i64 = cut.try_get("complete_through").map_err(|_| unavailable)?;
    if complete < 0
        || complete as u64 > now().saturating_add(1)
        || now().saturating_sub(complete as u64).saturating_add(1) > 30
        || cut.try_get::<bool, _>("ahead").map_err(|_| unavailable)?
    {
        return Err(unavailable);
    }
    let mut loaded = vec![];
    for row in &rows {
        let payload: Option<serde_json::Value> = row.try_get("payload").map_err(|_| unavailable)?;
        let Some(payload) = payload else {
            continue;
        };
        let world_name: String = row.try_get("world_name").map_err(|_| unavailable)?;
        loaded.push((payload, world_name));
    }
    let more = loaded.len() > PAGE_SIZE;
    loaded.truncate(PAGE_SIZE);
    let towns: Vec<String> = loaded
        .iter()
        .filter_map(|(v, _)| v["house"][0]["town"].as_str().map(str::to_owned))
        .collect();
    let names = if oteryn_core::world_enabled_from(&|key| std::env::var(key).ok()) {
        town_names(&state.db, &towns).await
    } else {
        Default::default()
    };
    let mut subjects = vec![];
    let mut payloads = vec![];
    let mut houses = vec![];
    for (v, world_name) in loaded {
        let w = v["world_id"].as_str().ok_or(unavailable)?;
        let k = v["house_key"].as_str().ok_or(unavailable)?;
        subjects.push(format!("{w}:{k}"));
        payloads.push(v.clone());
        let records = v["house"].as_array().ok_or(unavailable)?;
        let Some(h) = records.first() else {
            continue;
        };
        let value = |field: &str| h[field].as_str().map(str::to_owned).ok_or(unavailable);
        let mut status = value("status")?;
        let mut extras = vec![];
        if ["OWNED", "MOVE_OUT_PENDING"].contains(&status.as_str()) {
            let owner = value("owner_name")?;
            if state
                .privacy
                .visible(w, &value("owner_kind")?, &owner)
                .await
            {
                extras.push((label(en, "owner"), owner));
                extras.push((
                    label(en, "paid"),
                    timestamp(&value("paid_until")?).ok_or(unavailable)?,
                ));
                if status == "MOVE_OUT_PENDING" {
                    extras.push((
                        label(en, "move"),
                        timestamp(&value("move_out_at")?).ok_or(unavailable)?,
                    ));
                }
            } else {
                status = "UNAVAILABLE".into();
            }
        }
        if status == "AUCTION" {
            extras.push((label(en, "bid"), value("current_bid")?));
            extras.push((
                label(en, "ends"),
                timestamp(&value("auction_ends_at")?).ok_or(unavailable)?,
            ));
        }
        let town = value("town")?;
        houses.push(House {
            name: value("name")?,
            world: w.into(),
            world_name,
            key: k.into(),
            kind: label(en, &value("kind")?),
            town: names
                .get(&town)
                .cloned()
                .unwrap_or_else(|| town_label(&town)),
            size: value("size_sqm")?,
            beds: value("beds")?,
            rent: value("rent_gold")?,
            status: label(en, &status),
            extras,
        });
    }
    let mut fence = crate::privacy::read_fence(&state.db)
        .await
        .map_err(|_| unavailable)?;
    sqlx::query("SELECT id FROM public_projection_state WHERE id=1 FOR SHARE")
        .fetch_one(&mut *fence)
        .await
        .map_err(|_| unavailable)?;
    // Every row of the page must still be published exactly as loaded.
    let current: bool = sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM unnest($2::text[], $3::jsonb[]) AS loaded(subject, payload) WHERE NOT EXISTS(SELECT 1 FROM public_houses_v2 h WHERE NOT public_projection_conflicted('house') AND h.epoch=$1::numeric AND h.epoch=(SELECT highest_epoch FROM public_projection_state WHERE id=1) AND h.subject=loaded.subject AND h.payload=loaded.payload))").bind(&generation).bind(&subjects).bind(&payloads).fetch_one(&mut *fence).await.map_err(|_| unavailable)?;
    if !current {
        return Err(unavailable);
    }
    // Recheck after asynchronous privacy resolution; an epoch raise or elapsed
    // freshness budget must not publish the previously loaded cut.
    let current: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM public_projection_state WHERE id=1 AND highest_epoch=$1::numeric AND NOT public_projection_conflicted('house') AND EXISTS(SELECT 1 FROM public_houses_v2_watermark w WHERE w.id=1 AND w.epoch=highest_epoch AND w.source_authority=$2 AND w.complete_through >= $3))").bind(&generation).bind(&state.config.ingest.source_authority).bind(complete).fetch_one(&mut *fence).await.map_err(|_| unavailable)?;
    if !current || now().saturating_sub(complete as u64).saturating_add(1) > 30 {
        return Err(unavailable);
    }
    if !privacy_cut
        .validate(&mut fence)
        .await
        .map_err(|_| unavailable)?
    {
        return Err(unavailable);
    }
    fence.commit().await.map_err(|_| unavailable)?;
    if now().saturating_sub(complete as u64).saturating_add(1) > 30 {
        return Err(unavailable);
    }
    Ok((houses, more))
}
fn houses_url(lang: &str, world: Option<&str>, key: Option<&str>) -> String {
    match (world, key) {
        (Some(world), Some(key)) => format!("/{lang}/houses/{key}?world={world}"),
        (Some(world), None) => format!("/{lang}/houses?world={world}"),
        (None, _) => format!("/{lang}/houses"),
    }
}

fn not_found(request: &Request, alternate: impl FnOnce(&str) -> String) -> Response {
    if accepts_html(request)
        && let Some(mut chrome) = request.extensions().get::<oteryn_ui::Chrome>().cloned()
    {
        chrome.alternate_url = alternate(&chrome.alternate_lang);
        return oteryn_ui::error(&chrome, StatusCode::NOT_FOUND);
    }
    StatusCode::NOT_FOUND.into_response()
}

async fn page(
    State(state): State<Houses>,
    OriginalUri(uri): OriginalUri,
    RawQuery(raw): RawQuery,
    request: Request,
) -> Response {
    if !state.config.serving_enabled {
        return not_found(&request, |other| format!("/{other}/"));
    }
    let Ok(query) = serde_urlencoded::from_str::<Query>(raw.as_deref().unwrap_or("")) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let key = uri.path().split_once("/houses/").map(|(_, s)| s);
    let world = query.world.filter(|value| !value.is_empty());
    let index = query.page.unwrap_or(1);
    if world.as_deref().is_some_and(|s| !houses_schema::world(s))
        || key.is_some_and(|s| !houses_schema::house_key(s))
        || (key.is_some() && world.is_none())
        || index == 0
        || index > MAX_PAGE
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let en = match uri.path().split('/').nth(1) {
        Some("en") => true,
        Some("pl") => false,
        _ => oteryn_ui::preferred_language(request.headers()) == "en",
    };
    // A detail is one house; only the listing is paged.
    let start = if key.is_some() {
        0
    } else {
        (index - 1) * PAGE_SIZE
    };
    let (picker, result) = match WorldPicker::load(&state.db, world.as_deref()).await {
        Ok(picker) => {
            let result = load(&state, &picker, key, en, start).await;
            (picker, result)
        }
        Err(StatusCode::NOT_FOUND) => return StatusCode::NOT_FOUND.into_response(),
        Err(status) => (WorldPicker::default(), Err(status)),
    };
    let lang = if en { "en" } else { "pl" };
    let base = format!("/{lang}/houses");
    let back = houses_url(lang, picker.selected(), None);
    let unavailable = result.is_err();
    let (houses, more) = result.unwrap_or_default();
    if !unavailable && key.is_some() && houses.is_empty() {
        return not_found(&request, |other| houses_url(other, picker.selected(), key));
    }
    let world_query = picker
        .selected()
        .map_or_else(String::new, |id| format!("&world={id}"));
    let link = |p| format!("{}?page={p}{world_query}", uri.path());
    let previous = if key.is_none() && index > 1 {
        link(index - 1)
    } else {
        String::new()
    };
    let next = if key.is_none() && more && index < MAX_PAGE {
        link(index + 1)
    } else {
        String::new()
    };
    let page = Page {
        lang,
        labels: [
            "title",
            "unavailable",
            "empty",
            "kind",
            "town",
            "size",
            "beds",
            "rent",
            "status",
            "details",
            "world",
            "all-worlds",
            "apply",
            "back",
            "previous",
            "next",
        ]
        .iter()
        .map(|k| label(en, k))
        .collect(),
        houses,
        previous,
        next,
        unavailable,
        detail: key.is_some(),
        base,
        back,
        picker,
    };
    let Ok(html) = page.render() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let status = if unavailable {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    // Keep the selected world and listing page when switching language.
    let other = if en { "pl" } else { "en" };
    let mut alternate = houses_url(other, page.picker.selected(), key);
    if key.is_none() && index > 1 {
        let separator = if page.picker.selected().is_some() {
            '&'
        } else {
            '?'
        };
        alternate = format!("{alternate}{separator}page={index}");
    }
    (status, Extension(AlternateUrl(alternate)), Html(html)).into_response()
}
async fn headers(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let mut response = next.run(request).await;
    if response.status() == StatusCode::PAYLOAD_TOO_LARGE {
        *response.status_mut() = StatusCode::BAD_REQUEST;
    }
    for (name, value) in [
        (header::CACHE_CONTROL, "private, no-store"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'",
        ),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (
            header::STRICT_TRANSPORT_SECURITY,
            "max-age=63072000; includeSubDomains",
        ),
        (header::REFERRER_POLICY, "strict-origin-when-cross-origin"),
        (
            header::HeaderName::from_static("permissions-policy"),
            "camera=(), microphone=(), geolocation=()",
        ),
    ] {
        response
            .headers_mut()
            .insert(name, axum::http::HeaderValue::from_static(value));
    }
    response
}
#[cfg(test)]
#[path = "houses_tests.rs"]
mod houses_tests;
