use super::*;
use crate::web;
use axum::{
    Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use fluent_bundle::{FluentResource, concurrent::FluentBundle};
use oteryn_world::{WorldOptions, WorldStore, catalog::CatalogStore};
use sqlx::PgPool;
use std::{
    collections::HashSet,
    path::{Path as FsPath, PathBuf},
    sync::Arc,
};

#[derive(Debug, Clone)]
struct Service {
    store: WorldStore,
    static_dir: PathBuf,
    atlas_directory: Option<PathBuf>,
    wiki_creatures: WikiCreatures,
    options: Options,
    computation: std::sync::Arc<tokio::sync::Semaphore>,
}
#[derive(Debug, Clone)]
pub(super) enum WikiCreatures {
    Disabled,
    Legacy,
    Catalog(Arc<CatalogStore>),
}
pub fn configured_router(
    pool: PgPool,
    wiki_entities: bool,
    wiki_catalog: Option<CatalogStore>,
) -> Router {
    let flags = crate::config::Flags::configured();
    with_static(
        pool,
        Options {
            enabled: flags.delivery,
        },
        WorldOptions {
            enabled: flags.world,
        },
        std::env::var_os("OTERYN_STATIC_DIR").map_or_else(|| "static".into(), Into::into),
        std::env::var_os("OTERYN_ATLAS_DIRECTORY")
            .filter(|directory| flags.viewer_enabled() && !directory.is_empty())
            .map(PathBuf::from),
        match (wiki_entities, wiki_catalog) {
            (false, _) => WikiCreatures::Disabled,
            (true, None) => WikiCreatures::Legacy,
            (true, Some(catalog)) => WikiCreatures::Catalog(Arc::new(catalog)),
        },
    )
}
pub fn router(pool: PgPool, options: Options, world: WorldOptions) -> Router {
    with_static(
        pool,
        options,
        world,
        "static".into(),
        None,
        WikiCreatures::Disabled,
    )
}
pub(super) fn with_static(
    pool: PgPool,
    options: Options,
    world: WorldOptions,
    static_dir: PathBuf,
    atlas_directory: Option<PathBuf>,
    wiki_creatures: WikiCreatures,
) -> Router {
    let options = Options {
        enabled: options.enabled && world.enabled,
    };
    let mut app = Router::new().route("/{lang}/atlas/delivery", get(page));
    if options.enabled {
        app = app.route("/atlas/delivery.css", get(css));
    }
    app.with_state(Service {
        store: WorldStore::new(pool, world),
        static_dir,
        atlas_directory,
        wiki_creatures,
        options,
        computation: std::sync::Arc::new(tokio::sync::Semaphore::new(2)),
    })
}
async fn css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        "body{font:1rem/1.6 system-ui;background:#101820;color:#f4f6f8;margin:0}img{max-width:100%;height:auto}main{max-width:65rem;margin:auto;padding:1rem;overflow-wrap:anywhere}a{color:#80d4ff}label{display:block}input,select,button{font:inherit;max-width:100%;box-sizing:border-box;padding:.6rem;margin:.25rem 0;min-height:44px}nav{display:flex;gap:1rem;flex-wrap:wrap}article{border:1px solid #91a0b0;padding:1rem;margin:1rem 0}.delivery-map{display:block;width:100%;max-width:32rem;height:auto;background:#111820}a:focus-visible,input:focus-visible,select:focus-visible,button:focus-visible{outline:3px solid #ffd66b;outline-offset:3px}",
    )
}
fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn viewer_coordinates(spawn: &Spawn) -> Option<(u8, u32, u32)> {
    Some((
        u8::try_from(spawn.floor).ok()?,
        u32::try_from(spawn.x).ok()?,
        u32::try_from(spawn.y).ok()?,
    ))
}

async fn viewable_spawns(
    store: &WorldStore,
    directory: &FsPath,
    data: &Delivery,
) -> BTreeSet<(u8, u32, u32)> {
    let mut viewable = BTreeSet::new();
    let mut floors: BTreeMap<u8, BTreeSet<(u32, u32)>> = BTreeMap::new();
    for (floor, x, y) in data
        .sources
        .iter()
        .flat_map(|source| &source.spawns)
        .filter_map(viewer_coordinates)
    {
        floors.entry(floor).or_default().insert((x, y));
    }
    if floors.is_empty() {
        return viewable;
    }
    let Ok((version, commit)) = web::active_world(store).await else {
        return viewable;
    };
    if version != data.version {
        return viewable;
    }
    for (floor, points) in floors {
        let Some(manifest) = web::manifest(directory, &commit, floor).await else {
            continue;
        };
        let Some(level) = manifest.levels.last() else {
            continue;
        };
        // A viewer link without a zoom opens at the finest level, where one
        // world cell is one pixel. Group points so each required tile is read once.
        let mut required: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (x, y) in points {
            if !web::contains(&manifest.bounds, x, y) {
                continue;
            }
            let column = (x - manifest.bounds.min_x) / manifest.tile_size;
            let row = (y - manifest.bounds.min_y) / manifest.tile_size;
            if column < level.columns && row < level.rows {
                let path = format!("{}/{column}/{row}.webp", level.z);
                required.entry(path).or_default().push((floor, x, y));
            }
        }
        for tile in &manifest.tiles {
            if required.is_empty() {
                break;
            }
            if let Some((path, points)) = required.remove_entry(&tile.path)
                && web::read_tile(
                    &directory.join(&commit).join(floor.to_string()).join(&path),
                    &tile.sha256,
                )
                .await
                .is_some()
            {
                viewable.extend(points);
            }
        }
    }
    viewable
}

struct Messages(FluentBundle<FluentResource>);
impl Messages {
    fn new(lang: &str) -> Option<Self> {
        let id = lang.parse().ok()?;
        let mut bundle = FluentBundle::new_concurrent(vec![id]);
        let resource = FluentResource::try_new(
            if lang == "pl" {
                include_str!("pl.ftl")
            } else {
                include_str!("en.ftl")
            }
            .into(),
        )
        .ok()?;
        bundle.add_resource(resource).ok()?;
        Some(Self(bundle))
    }
    fn message(&self, key: &str) -> String {
        let Some(pattern) = self.0.get_message(key).and_then(|m| m.value()) else {
            return String::new();
        };
        self.0
            .format_pattern(pattern, None, &mut Vec::new())
            .into_owned()
    }
    fn text(&self, key: &str) -> String {
        escape(&self.message(key))
    }
}
async fn page(
    State(service): State<Service>,
    Path(lang): Path<String>,
    query: Result<Query<Filters>, axum::extract::rejection::QueryRejection>,
) -> Response {
    if !["pl", "en"].contains(&lang.as_str()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(t) = Messages::new(&lang) else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let title = escape(&oteryn_ui::text(&lang, "shell-delivery"));
    let stylesheet = if service.options.enabled {
        r#"<link rel="stylesheet" href="/atlas/delivery.css">"#
    } else {
        ""
    };
    let mut body = format!(
        "<!doctype html><html lang=\"{lang}\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{title}</title>{stylesheet}<main><h1>{title}</h1>"
    );
    let finish = |status: StatusCode, body: String| {
        (
            status,
            [(header::CACHE_CONTROL, "no-store")],
            Html(format!("{body}</main></html>")),
        )
            .into_response()
    };
    if !service.options.enabled {
        body += &format!("<p>{}</p>", t.text("unavailable"));
        return finish(StatusCode::NOT_FOUND, body);
    }
    let mut filters = match query {
        Ok(Query(f)) if f.validate().is_ok() => f,
        _ => {
            body += &t.text("invalid");
            return finish(StatusCode::BAD_REQUEST, body);
        }
    };
    let permit = match service.computation.clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => return finish(StatusCode::SERVICE_UNAVAILABLE, body),
    };
    let snapshot = match load(&service.store).await {
        Ok(s) => s,
        Err(_) => {
            body += &format!("<p>{}</p>", t.text("unavailable"));
            return finish(StatusCode::SERVICE_UNAVAILABLE, body);
        }
    };
    if filters
        .version
        .is_some_and(|version| version != snapshot.version)
    {
        body += &format!("<p>{}</p>", t.text("version-missing"));
        return finish(StatusCode::NOT_FOUND, body);
    }
    // The other language edition replays these filters against the same publication.
    filters.version = Some(snapshot.version);
    let alternate = oteryn_web::chrome::AlternateUrl::localized(
        &lang,
        "/atlas/delivery",
        &oteryn_web::chrome::query_suffix(&filters),
    );
    body += &format!(
        "<p>{}: {}</p><p>{}</p><nav aria-label=\"{}\">",
        t.text("version"),
        snapshot.version,
        t.text("estimate"),
        t.text("tabs")
    );
    let mut tab_filters = String::new();
    for (key, value) in [
        ("item", filters.item.as_deref()),
        ("creature", filters.creature.as_deref()),
        ("q", filters.q.as_deref()),
        ("city", filters.city.as_deref()),
    ] {
        if let Some(value) = value {
            tab_filters += &format!("&amp;{key}={}", encode(value));
        }
    }
    for (key, value) in [
        ("count", filters.count.map(i64::from)),
        ("level", filters.level.map(i64::from)),
        ("floor", filters.floor),
        ("rarity", filters.rarity.map(i64::from)),
    ] {
        if let Some(value) = value {
            tab_filters += &format!("&amp;{key}={value}");
        }
    }
    for (value, key) in [
        ("all", "all"),
        ("creatures", "creatures"),
        ("quests", "quests"),
    ] {
        body += &format!(
            "<a href=\"?tab={value}&amp;version={}{tab_filters}\">{}</a>",
            snapshot.version,
            t.text(key)
        );
    }
    body += &format!(
        "</nav><form method=\"get\"><input type=\"hidden\" name=\"version\" value=\"{}\">",
        snapshot.version
    );
    body += &format!(
        "<label for=\"item\">{}</label><input id=\"item\" name=\"item\" list=\"items\" value=\"{}\"><datalist id=\"items\">",
        t.text("item"),
        escape(filters.item.as_deref().unwrap_or_default())
    );
    let requirements = snapshot.requirements();
    let quest_items: BTreeSet<_> = requirements
        .iter()
        .filter_map(|r| r.item.as_deref())
        .collect();
    let creature_items = filters
        .creature
        .as_ref()
        .map(|c| snapshot.creature_items(c));
    for item in snapshot.items() {
        if filters.tab.as_deref() == Some("quests") && !quest_items.contains(item.as_str()) {
            continue;
        }
        if creature_items
            .as_ref()
            .is_some_and(|items| !items.contains(&item))
        {
            continue;
        }
        body += &format!("<option value=\"{}\"></option>", escape(&item));
    }
    body += "</datalist>";
    if let Some(tab) = &filters.tab {
        body += &format!(
            "<input type=\"hidden\" name=\"tab\" value=\"{}\">",
            escape(tab)
        );
    }
    for (name, key, value, kind) in [
        ("q", "search", filters.q.clone().unwrap_or_default(), "text"),
        (
            "creature",
            "creatures",
            filters.creature.clone().unwrap_or_default(),
            "text",
        ),
        (
            "count",
            "count",
            filters.count.map(|v| v.to_string()).unwrap_or_default(),
            "number",
        ),
        (
            "level",
            "level",
            filters.level.map(|v| v.to_string()).unwrap_or_default(),
            "number",
        ),
        (
            "floor",
            "floor",
            filters.floor.map(|v| v.to_string()).unwrap_or_default(),
            "number",
        ),
        (
            "city",
            "city",
            filters.city.clone().unwrap_or_default(),
            "text",
        ),
        (
            "rarity",
            "rarity",
            filters.rarity.map(|v| v.to_string()).unwrap_or_default(),
            "number",
        ),
    ] {
        body += &format!(
            "<label for=\"{name}\">{}</label><input id=\"{name}\" name=\"{name}\" type=\"{kind}\" value=\"{}\">",
            t.text(key),
            escape(&value)
        );
    }
    body += &format!("<button>{}</button></form>", t.text("filter"));
    if filters.tab.as_deref() != Some("creatures") {
        body += &format!("<h2>{}</h2><ul>", t.text("quests"));
        for r in &requirements {
            body += "<li>";
            body += &escape(&r.quest);
            body += " / ";
            body += &escape(&r.step);
            if r.reward {
                body += &format!(" · {}", t.text("reward"));
            }
            match &r.item {
                Some(item) => {
                    body += &format!(
                        " <a href=\"?item={}&amp;version={}{}\">{}</a>",
                        encode(item),
                        snapshot.version,
                        r.count
                            .map(|n| format!("&amp;count={n}"))
                            .unwrap_or_default(),
                        escape(item)
                    )
                }
                None => body += &format!(" — {}", t.text("unresolved")),
            };
            body += "</li>";
        }
        body += "</ul>";
    }
    if let Some(item) = filters.item.as_deref() {
        if snapshot.get("Item", item).is_none() {
            body += &t.text("invalid");
            return finish(StatusCode::BAD_REQUEST, body);
        }
        let sprite = if let Some(mapping) = snapshot
            .get(sprite::KIND, item)
            .and_then(|data| sprite::Mapping::deserialize(data).ok())
            && let Ok(Some(report)) = service.store.import_report(snapshot.version).await
        {
            sprite::url(&service.static_dir, &report.source_commit, &mapping).await
        } else {
            None
        };
        let creature_only =
            filters.tab.as_deref() == Some("creatures") || filters.creature.is_some();
        let options = service.options;
        let calculation = tokio::task::spawn_blocking(move || {
            let data = snapshot.discover(options, &filters);
            (permit, data)
        })
        .await;
        let (_permit, data) = match calculation {
            Ok((permit, Ok(data))) => (permit, data),
            Ok((_, Err(_))) | Err(_) => {
                body += &t.text("unavailable");
                return finish(StatusCode::NOT_FOUND, body);
            }
        };
        body += &format!("<h2>{}</h2>", escape(&data.item));
        if let Some(url) = sprite {
            body += &format!(
                "<p><img src=\"{}\" alt=\"{}\"></p>",
                escape(&url),
                t.text("sprite")
            );
        } else {
            body += &format!("<p>{}: {}</p>", t.text("sprite"), t.text("unavailable"));
        }
        let viewable = if let Some(directory) = &service.atlas_directory
            && data.sources.iter().any(|source| !source.spawns.is_empty())
        {
            let mut map = overlay::render(
                &service.store,
                directory,
                &data,
                &t.message("source-map"),
                &t.message("floor"),
            )
            .await;
            let mut viewable = viewable_spawns(&service.store, directory, &data).await;
            // Both outputs must still refer to the active publication after the last asset read.
            if (map.is_some() || !viewable.is_empty())
                && service.store.active_version_id().await.ok().flatten() != Some(data.version)
            {
                map = None;
                viewable.clear();
            }
            match map {
                Some(map) => body += &map,
                None => body += &format!("<p>{}</p>", t.text("source-map-unavailable")),
            }
            viewable
        } else {
            BTreeSet::new()
        };
        if !creature_only {
            body += &format!("<section><h2>{}</h2>", t.text("shops"));
            if data.shops.is_empty() {
                body += &format!("<p>{}</p>", t.text("unavailable"));
            }
            for offer in data.shops {
                let direction = match offer.direction {
                    shops::Direction::NpcSellOffer => "npc-sells",
                    shops::Direction::NpcBuyOffer => "npc-buys",
                };
                body += &format!(
                    "<article><h3>{}: {}</h3><p>{}: {} {}; {}: {}</p></article>",
                    t.text(direction),
                    escape(&offer.npc),
                    t.text("unit-price"),
                    offer.unit_price,
                    escape(&offer.currency),
                    t.text("subtype"),
                    offer.item_subtype
                );
            }
            body += "</section>";
        }
        body += &format!("<h2>{}</h2>", t.text("creatures"));
        if data.sources.is_empty() {
            body += &format!("<p>{}</p>", t.text("unavailable"));
        }
        let wiki_keys: HashSet<String> = match &service.wiki_creatures {
            WikiCreatures::Catalog(catalog) => {
                let keys: Vec<_> = data.sources.iter().map(|s| s.creature.as_str()).collect();
                catalog
                    .visible_keys("Creature", &keys)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .collect()
            }
            WikiCreatures::Legacy if !data.sources.is_empty() => {
                // Check the active version and current approvals in the same read.
                match service.store.public_snapshot(&["Creature"]).await {
                    Ok(Some((version, creatures))) if version == data.version => {
                        creatures.into_iter().map(|creature| creature.key).collect()
                    }
                    _ => HashSet::new(),
                }
            }
            _ => HashSet::new(),
        };
        for s in data.sources {
            let name = escape(&s.creature);
            let routable = !s.creature.is_empty()
                && s.creature.len() <= 512
                && !s.creature.chars().any(char::is_control)
                && !matches!(s.creature.as_str(), "." | "..");
            let creature = if routable && wiki_keys.contains(&s.creature) {
                format!(
                    "<a href=\"/{lang}/wiki/creatures/{}\">{name}</a>",
                    encode(&s.creature)
                )
            } else {
                name
            };
            body += &format!(
                "<article><h2>{creature}</h2><p>{}: {} / 1000000; {}: {}–{}; {}: {}</p>",
                t.text("chance"),
                s.probability_ppm,
                t.text("quantity"),
                s.min_count,
                s.max_count,
                t.text("tier"),
                s.tier
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| t.text("unavailable"))
            );
            if let Some(e) = s.estimate {
                body += &format!(
                    "<p>{}: {:.2}; P50: {}; P80: {}; P95: {}</p>",
                    t.text("kills"),
                    e.expected_kills,
                    e.p50_kills,
                    e.p80_kills,
                    e.p95_kills
                );
            } else {
                body += &format!("<p>{}: {}</p>", t.text("kills"), t.text("unavailable"));
            }
            if s.spawns.is_empty() {
                body += &format!("<p>{}: {}</p>", t.text("map"), t.text("unavailable"));
            }
            body += "<ul>";
            for p in s.spawns {
                let coordinates = format!("({}, {}, {})", p.x, p.y, p.floor);
                if viewer_coordinates(&p).is_some_and(|point| viewable.contains(&point)) {
                    body += &format!(
                        "<li><a href=\"/{lang}/atlas?x={}&amp;y={}&amp;z={}&amp;version={}\">{} {coordinates}</a></li>",
                        p.x,
                        p.y,
                        p.floor,
                        data.version,
                        t.text("map"),
                    );
                } else {
                    body += &format!("<li>{coordinates}</li>");
                }
            }
            body += "</ul></article>";
        }
    }
    let mut response = finish(StatusCode::OK, body);
    response.extensions_mut().insert(alternate);
    response
}

#[cfg(test)]
mod computation_tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    #[tokio::test(flavor = "current_thread")]
    async fn delivery_admission_is_bounded_and_heartbeat_remains_responsive()
    -> Result<(), Box<dyn std::error::Error>> {
        let computation = std::sync::Arc::new(tokio::sync::Semaphore::new(2));
        let pool = oteryn_db::lazy_pool("postgres://localhost/unreachable")?;
        let service = Service {
            store: WorldStore::new(pool, WorldOptions { enabled: true }),
            options: Options { enabled: true },
            computation: computation.clone(),
            static_dir: "static".into(),
            atlas_directory: None,
            wiki_creatures: WikiCreatures::Disabled,
        };
        let app = Router::new()
            .route("/{lang}/atlas/delivery", get(page))
            .route("/heartbeat", get(|| async { StatusCode::OK }))
            .with_state(service);
        let first = computation.clone().try_acquire_owned()?;
        let second = computation.clone().try_acquire_owned()?;
        let busy = app
            .clone()
            .oneshot(
                Request::get("/en/atlas/delivery?item=item%3Aore&count=100000")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
        drop(first);
        drop(second);
        let mut snapshot = super::super::tests::snapshot();
        for i in 0..1000 {
            snapshot.entities.insert(
                ("Creature".into(), format!("source-{i}")),
                serde_json::json!({"loot":"loot:rat","level":1}),
            );
        }
        let permit = computation.clone().try_acquire_owned()?;
        let calculation = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            snapshot.discover(
                Options { enabled: true },
                &Filters {
                    item: Some("item:ore".into()),
                    count: Some(100_000),
                    ..Default::default()
                },
            )
        });
        let heartbeat = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            app.oneshot(Request::get("/heartbeat").body(Body::empty())?),
        )
        .await??;
        assert_eq!(heartbeat.status(), StatusCode::OK);
        let result = calculation.await?.map_err(|_| "discovery failed")?;
        assert_eq!(result.sources.len(), 1001);
        assert!(result.sources.iter().all(|s| s.estimate.is_none()));
        assert_eq!(computation.available_permits(), 2);
        Ok(())
    }
}
