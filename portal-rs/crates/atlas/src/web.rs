//! Public atlas viewer. Only active, successfully built world versions are served.
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    future::Future,
    path::{Path as FsPath, PathBuf},
    pin::Pin,
    sync::Arc,
};

use crate::tiles::{Bounds, FloorManifest, Manifest, NpcMarker};
use askama::Template;
use axum::{
    Extension, Router,
    extract::{Path, Query, State},
    http::{HeaderValue, StatusCode, header},
    middleware::map_response,
    response::{Html, IntoResponse, Response},
    routing::get,
};
use fluent_bundle::{FluentBundle, FluentResource};
use oteryn_world::{
    Entity, NpcMarkerSnapshot, WorldOptions, WorldStore, sprites::public as sprites,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{fs::File, io::AsyncReadExt};
use uuid::Uuid;

/// Public Wiki detail resolver supplied by the portal composition.
pub trait WikiLinks: Send + Sync {
    fn visible_keys<'a>(
        &'a self,
        lang: &'a str,
        version: Uuid,
        kind: &'a str,
        keys: &'a [&'a str],
    ) -> Pin<Box<dyn Future<Output = HashSet<String>> + Send + 'a>>;
}

pub(crate) fn wiki_entity_href(lang: &str, kind: &str, key: &str, version: Uuid) -> String {
    format!(
        "/{lang}/wiki/{kind}/{}?version={version}",
        crate::delivery::encode(key)
    )
}

#[derive(Debug, Clone)]
pub struct Viewer {
    pub enabled: bool,
    pub directory: PathBuf,
    pub world: WorldStore,
}

/// Whether the application enables public Wiki entity routes. Absent means disabled.
#[derive(Debug, Clone, Copy)]
pub struct WikiEntityLinks(pub bool);

/// Requires explicit enablement and a private T40 output directory, outside static/.
pub fn configured_router(pool: sqlx::PgPool) -> Router {
    let flags = crate::config::Flags::configured();
    router(Viewer {
        enabled: flags.viewer_enabled(),
        directory: configured_directory(),
        world: WorldStore::new(
            pool,
            WorldOptions {
                enabled: flags.world,
            },
        ),
    })
}

pub(crate) fn configured_directory() -> PathBuf {
    std::env::var_os("OTERYN_ATLAS_DIRECTORY")
        .map(PathBuf::from)
        .unwrap_or_default()
}

pub fn configured_viewer_mounted() -> bool {
    viewer_mounted(
        crate::config::Flags::configured().viewer_enabled(),
        &configured_directory(),
    )
}

fn viewer_mounted(enabled: bool, directory: &FsPath) -> bool {
    enabled && !directory.as_os_str().is_empty()
}

pub fn router(viewer: Viewer) -> Router {
    if !viewer_mounted(viewer.enabled, &viewer.directory) {
        return Router::new();
    }
    Router::new()
        .route("/{lang}/atlas", get(page))
        .route("/{lang}/atlas/{floor}/{x}/{y}", get(coordinate_page))
        .route("/atlas/tiles/{version}/{floor}/{zoom}/{x}/{y}", get(tile))
        .route_layer(map_response(|mut response: Response| async {
            if matches!(
                response.status(),
                StatusCode::SERVICE_UNAVAILABLE | StatusCode::CONFLICT
            ) {
                response
                    .headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            }
            response
        }))
        .with_state(Arc::new(viewer))
        .merge(oteryn_web::redirects::atlas_entries::<Coordinates>())
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Coordinates {
    #[serde(skip_serializing_if = "Option::is_none")]
    x: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    y: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    z: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    zoom: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    q: Option<String>,
}

impl Coordinates {
    fn resolve(&self, m: &Manifest) -> Result<(u32, u32, u32), StatusCode> {
        if self.x.is_some() != self.y.is_some() {
            return Err(StatusCode::BAD_REQUEST);
        }
        let x = self
            .x
            .unwrap_or(m.bounds.min_x + (m.bounds.max_x - m.bounds.min_x) / 2);
        let y = self
            .y
            .unwrap_or(m.bounds.min_y + (m.bounds.max_y - m.bounds.min_y) / 2);
        let zoom = self
            .zoom
            .unwrap_or_else(|| m.levels.last().map_or(0, |l| l.z));
        if !contains(&m.bounds, x, y) || !m.levels.iter().any(|l| l.z == zoom) {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok((x, y, zoom))
    }
}

pub(crate) fn contains(bounds: &Bounds, x: u32, y: u32) -> bool {
    (bounds.min_x..bounds.max_x).contains(&x) && (bounds.min_y..bounds.max_y).contains(&y)
}

pub(crate) async fn active_world(world: &WorldStore) -> Result<(Uuid, String), StatusCode> {
    let id = world
        .active_version_id()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let report = world
        .import_report(id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    if report.status != oteryn_world::VersionStatus::Ready {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    Ok((id, report.source_commit))
}
/// Staff publication preflight for the mounted Atlas. The release directory is
/// immutable after installation, so verification can finish before World locks its pointer.
pub fn configured_publication_check() -> Option<oteryn_world::admin::PublicationArtifacts> {
    let flags = crate::config::Flags::configured();
    (viewer_mounted(flags.viewer_enabled(), &configured_directory())).then_some(
        oteryn_world::admin::PublicationArtifacts(|version| {
            Box::pin(async move { release_available(&configured_directory(), &version).await })
        }),
    )
}

async fn release_available(directory: &FsPath, version: &str) -> bool {
    if !matches!(version.len(), 40 | 64)
        || !version
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return false;
    }
    let Ok(mut entries) = tokio::fs::read_dir(directory.join(version)).await else {
        return false;
    };
    let mut found = false;
    loop {
        let entry = match entries.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => return found,
            Err(_) => return false,
        };
        let name = entry.file_name();
        let Some(floor) = name.to_str().and_then(|name| {
            let floor = name.parse::<u8>().ok()?;
            (name == floor.to_string()).then_some(floor)
        }) else {
            continue;
        };
        let Some(manifest) = manifest(directory, version, floor).await else {
            return false;
        };
        if !verify_floor(&entry.path(), &manifest).await {
            return false;
        }
        found = true;
    }
}

async fn verify_floor(directory: &FsPath, manifest: &Manifest) -> bool {
    let tiles: HashMap<_, _> = manifest
        .tiles
        .iter()
        .map(|tile| (&tile.path, &tile.sha256))
        .collect();
    let size = manifest.tile_size;
    let mut expected_tiles = 0_u64;
    let mut width = manifest.bounds.max_x - manifest.bounds.min_x;
    let mut height = manifest.bounds.max_y - manifest.bounds.min_y;
    for (index, level) in manifest.levels.iter().rev().enumerate() {
        if level.z as usize != manifest.levels.len() - 1 - index
            || (level.width, level.height) != (width, height)
            || (level.columns, level.rows) != (width.div_ceil(size), height.div_ceil(size))
        {
            return false;
        }
        let count = u64::from(level.columns) * u64::from(level.rows);
        // Bound the work even for a malformed manifest claiming a very large floor.
        expected_tiles += count;
        if expected_tiles > tiles.len() as u64 {
            return false;
        }
        for x in 0..level.columns {
            for y in 0..level.rows {
                let path = format!("{}/{x}/{y}.webp", level.z);
                let Some(digest) = tiles.get(&path) else {
                    return false;
                };
                if read_tile(&directory.join(path), digest).await.is_none() {
                    return false;
                }
            }
        }
        width = width.div_ceil(2);
        height = height.div_ceil(2);
    }
    expected_tiles == manifest.tiles.len() as u64
}

pub(crate) async fn manifest(directory: &FsPath, version: &str, floor: u8) -> Option<Manifest> {
    Some(read_manifest(directory, version, floor).await?.tiles)
}

pub(crate) async fn read_manifest(
    directory: &FsPath,
    version: &str,
    floor: u8,
) -> Option<FloorManifest> {
    const MAX_BYTES: u64 = 8 * 1024 * 1024;
    let file = File::open(
        directory
            .join(version)
            .join(floor.to_string())
            .join("manifest.json"),
    )
    .await
    .ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    let manifest: FloorManifest = serde_json::from_slice(&bytes).ok()?;
    let m = &manifest.tiles;
    (m.format_version == 1
        && m.world_version == version
        && m.floor == floor
        && m.tile_size == 256
        && m.bounds.max_x > m.bounds.min_x
        && m.bounds.max_y > m.bounds.min_y
        && !m.levels.is_empty())
    .then_some(manifest)
}

#[derive(Serialize)]
pub(crate) struct Fullscreen {
    enter: String,
    exit: String,
    failed: String,
}

impl Fullscreen {
    pub(crate) fn new(lang: &str) -> Self {
        Self {
            enter: translate(lang, "fullscreen"),
            exit: translate(lang, "exit-fullscreen"),
            failed: translate(lang, "fullscreen-failed"),
        }
    }
}

#[derive(Serialize)]
struct MapData {
    fullscreen: Fullscreen,
    publication: Uuid,
    wiki_entities: bool,
    manifests: Vec<Manifest>,
    markers: Vec<NpcMarker>,
    npc_names: BTreeMap<String, String>,
    npc_thumbnails: HashMap<String, String>,
    wiki_npcs: HashSet<String>,
    npc_wiki_links: HashMap<String, String>,
    x: u32,
    y: u32,
    floor: u8,
    zoom: u32,
}

struct SearchHit {
    name: String,
    x: u32,
    y: u32,
    floor: u8,
}

#[derive(Template)]
#[template(path = "atlas/page.html", config = "src/web-askama.toml")]
struct Page {
    lang: String,
    locale_route: String,
    title: String,
    help: String,
    controls: String,
    floors: Vec<u8>,
    waypoints: Vec<SearchHit>,
    current: String,
    position: String,
    floor: String,
    zoom_in: String,
    zoom_out: String,
    north: String,
    south: String,
    west: String,
    east: String,
    map: String,
    markers: String,
    missing: String,
    publication: Uuid,
    query: String,
    search_label: String,
    search_button: String,
    search_empty: String,
    hits: Vec<SearchHit>,
    data: String,
    nonce: String,
}

#[derive(Template)]
#[template(path = "atlas/unavailable.html", config = "src/web-askama.toml")]
struct Unavailable<'a> {
    lang: &'a str,
    title: String,
    message: String,
}

fn unavailable(lang: &str) -> Result<Response, StatusCode> {
    notice(lang, StatusCode::SERVICE_UNAVAILABLE, "unavailable")
}

fn notice(lang: &str, status: StatusCode, key: &str) -> Result<Response, StatusCode> {
    let template = Unavailable {
        lang,
        title: translate(lang, "title"),
        message: translate(lang, key),
    };
    let html = template
        .render()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok((status, Html(html)).into_response())
}

async fn page(
    State(v): State<Arc<Viewer>>,
    wiki_enabled: Option<Extension<WikiEntityLinks>>,
    Path(lang): Path<String>,
    Query(coords): Query<Coordinates>,
    wiki: Option<Extension<Arc<dyn WikiLinks>>>,
) -> Result<Response, StatusCode> {
    render_page(&v, &lang, coords, false, wiki_enabled, wiki).await
}

async fn coordinate_page(
    State(v): State<Arc<Viewer>>,
    wiki_enabled: Option<Extension<WikiEntityLinks>>,
    Path((lang, floor, x, y)): Path<(String, u8, u32, u32)>,
    Query(mut coords): Query<Coordinates>,
    wiki: Option<Extension<Arc<dyn WikiLinks>>>,
) -> Result<Response, StatusCode> {
    if coords.x.is_some() || coords.y.is_some() || coords.z.is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    coords.x = Some(x);
    coords.y = Some(y);
    coords.z = Some(floor);
    render_page(&v, &lang, coords, true, wiki_enabled, wiki).await
}

async fn render_page(
    v: &Viewer,
    lang: &str,
    coords: Coordinates,
    path_coordinates: bool,
    wiki_enabled: Option<Extension<WikiEntityLinks>>,
    wiki: Option<Extension<Arc<dyn WikiLinks>>>,
) -> Result<Response, StatusCode> {
    if lang != "pl" && lang != "en" {
        return Err(StatusCode::NOT_FOUND);
    }
    let query = coords.q.as_deref().unwrap_or_default();
    if query.chars().count() > 256 || query.chars().any(char::is_control) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let query = query.trim();
    let Ok((id, version)) = active_world(&v.world).await else {
        return unavailable(lang);
    };
    if coords.version.is_some_and(|requested| requested != id) {
        return notice(lang, StatusCode::CONFLICT, "version-stale");
    }
    let mut manifests = Vec::new();
    for floor in 0..=u8::MAX {
        if let Some(m) = read_manifest(&v.directory, &version, floor).await {
            manifests.push(m);
        }
    }
    if manifests.is_empty() {
        return unavailable(lang);
    }
    let Some(m) = manifests
        .iter()
        .map(|m| &m.tiles)
        .find(|m| m.floor == coords.z.unwrap_or(7))
        .or_else(|| {
            if coords.z.is_none() {
                manifests.first().map(|m| &m.tiles)
            } else {
                None
            }
        })
    else {
        return if coords.version.is_some() {
            unavailable(lang)
        } else {
            Err(StatusCode::NOT_FOUND)
        };
    };
    let (x, y, zoom) = coords.resolve(m)?;
    let floor = m.floor;
    // Read the placements and their approved targets in the same publication snapshot.
    let release_keys: HashSet<_> = manifests
        .iter()
        .flat_map(|m| &m.published_markers)
        .filter_map(|published| published.placement_key.as_deref())
        .collect();
    let Some(snapshot) = v
        .world
        .npc_marker_snapshot(&release_keys.into_iter().collect::<Vec<_>>())
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    else {
        return unavailable(lang);
    };
    if snapshot.version_id != id {
        return unavailable(lang);
    }
    let npcs: HashMap<_, _> = snapshot
        .public_entities
        .iter()
        .filter(|entity| entity.kind == "NPC")
        .map(|entity| (entity.key.as_str(), entity))
        .collect();
    let mut markers = marker_candidates(&manifests, &snapshot, &npcs);
    let manifests: Vec<_> = manifests.into_iter().map(|m| m.tiles).collect();
    let wiki_npcs = if let Some(Extension(wiki)) = wiki {
        let keys: HashSet<_> = markers
            .iter()
            .map(|marker| marker.entity_key.as_str())
            .collect();
        wiki.visible_keys(lang, id, "npcs", &keys.into_iter().collect::<Vec<_>>())
            .await
    } else {
        HashSet::new()
    };
    // The pinned map import can omit NPC definitions. A release marker may
    // also use the same staff-approved NPC target that the public Wiki serves.
    markers.retain(|marker| {
        npcs.contains_key(marker.entity_key.as_str()) || wiki_npcs.contains(&marker.entity_key)
    });
    let hits = rank_markers(query, lang, &markers, &npcs);
    // Atlas resolves sprite mappings from its pinned WorldStore publication.
    // A native Wiki target can authorize a label without a WorldStore sprite mapping.
    let npc_names: BTreeMap<_, _> = markers
        .iter()
        .filter_map(|marker| {
            let key = &marker.entity_key;
            npcs.get(key.as_str())
                .map(|npc| (key.clone(), entity_name(npc, lang).to_owned()))
        })
        .collect();
    let waypoints = markers
        .iter()
        .filter(|marker| marker.floor == floor)
        .map(|marker| SearchHit {
            name: npc_names
                .get(&marker.entity_key)
                .unwrap_or(&marker.entity_key)
                .clone(),
            x: marker.x,
            y: marker.y,
            floor,
        })
        .collect();
    let keys: HashSet<_> = markers
        .iter()
        .map(|marker| marker.entity_key.as_str())
        .collect();
    let npc_thumbnails = thumbnails(
        &v.world,
        &version,
        id,
        "NPC",
        &keys.into_iter().collect::<Vec<_>>(),
    )
    .await;
    let floors = manifests.iter().map(|m| m.floor).collect();
    if active_world(&v.world).await.ok() != Some((id, version)) {
        return unavailable(lang);
    }
    let data = serde_json::to_string(&MapData {
        fullscreen: Fullscreen::new(lang),
        publication: id,
        wiki_entities: wiki_enabled.is_some_and(|Extension(links)| links.0),
        manifests,
        markers,
        npc_names,
        npc_thumbnails,
        npc_wiki_links: wiki_npcs
            .iter()
            .map(|key| (key.clone(), wiki_entity_href(lang, "npcs", key, id)))
            .collect(),
        wiki_npcs,
        x,
        y,
        floor,
        zoom,
    })
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let nonce: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    // The other language edition reopens the same validated viewport and publication.
    let route = if path_coordinates {
        format!("/atlas/{floor}/{x}/{y}")
    } else {
        "/atlas".to_owned()
    };
    let suffix = oteryn_web::chrome::query_suffix(Coordinates {
        x: (!path_coordinates).then_some(x),
        y: (!path_coordinates).then_some(y),
        z: (!path_coordinates).then_some(floor),
        zoom: Some(zoom),
        version: Some(id),
        q: (!query.is_empty()).then(|| query.to_owned()),
    });
    let text = |key| translate(lang, key);
    let template = Page {
        lang: lang.to_owned(),
        locale_route: format!("{route}{suffix}"),
        title: text("title"),
        help: text("help"),
        controls: text("controls"),
        floors,
        waypoints,
        current: text("position")
            .replace("%x", &x.to_string())
            .replace("%y", &y.to_string())
            .replace("%floor", &floor.to_string())
            .replace("%zoom", &zoom.to_string()),
        position: text("position"),
        floor: text("floor"),
        zoom_in: text("zoom-in"),
        zoom_out: text("zoom-out"),
        north: text("north"),
        south: text("south"),
        west: text("west"),
        east: text("east"),
        map: text("map"),
        markers: text("markers"),
        missing: text("missing"),
        publication: id,
        query: query.to_owned(),
        search_label: text("search-label"),
        search_button: text("search-button"),
        search_empty: text("search-empty"),
        hits,
        data,
        nonce: nonce.clone(),
    };
    let mut response = Html(
        template
            .render()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
    )
    .into_response();
    response
        .extensions_mut()
        .insert(oteryn_web::chrome::AlternateUrl::localized(
            lang, &route, &suffix,
        ));
    let csp = format!(
        "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'self'; img-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'"
    );
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        csp.parse().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        "nosniff"
            .parse()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        "no-store"
            .parse()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
    );
    Ok(response)
}

fn marker_candidates(
    manifests: &[FloorManifest],
    snapshot: &NpcMarkerSnapshot,
    npcs: &HashMap<&str, &Entity>,
) -> Vec<NpcMarker> {
    let vetoed_keys: HashSet<_> = snapshot
        .placement_vetoes
        .iter()
        .map(|(key, _)| key.as_str())
        .collect();
    let vetoed_cells: HashSet<_> = snapshot
        .placement_vetoes
        .iter()
        .filter_map(|(_, data)| placement_marker(data.as_ref()?))
        .collect();
    let mut markers: Vec<_> = snapshot
        .public_entities
        .iter()
        .filter(|entity| entity.kind == "npc-placements")
        .filter_map(|entity| placement_marker(&entity.data))
        .filter(|marker| npcs.contains_key(marker.entity_key.as_str()))
        .chain(manifests.iter().flat_map(|m| {
            let vetoed_keys = &vetoed_keys;
            let vetoed_cells = &vetoed_cells;
            m.published_markers
                .iter()
                .filter(move |published| {
                    published
                        .placement_key
                        .as_deref()
                        .is_none_or(|key| !vetoed_keys.contains(key))
                        && !vetoed_cells.contains(&published.marker)
                        && published.marker.floor == m.tiles.floor
                        && contains(&m.tiles.bounds, published.marker.x, published.marker.y)
                })
                .map(|published| published.marker.clone())
        }))
        .filter(|marker| {
            manifests.iter().any(|m| {
                m.tiles.floor == marker.floor && contains(&m.tiles.bounds, marker.x, marker.y)
            })
        })
        .collect();
    let cell_order = |a: &NpcMarker, b: &NpcMarker| {
        (&a.entity_key, a.floor, a.x, a.y).cmp(&(&b.entity_key, b.floor, b.x, b.y))
    };
    markers.sort_unstable_by(cell_order);
    markers.dedup_by(|a, b| cell_order(a, b).is_eq());
    markers
}

#[derive(Deserialize)]
struct TileQuery {
    publication: Option<Uuid>,
}

async fn tile(
    State(v): State<Arc<Viewer>>,
    Path((requested, floor, zoom, x, y)): Path<(String, u8, u32, u32, String)>,
    Query(query): Query<TileQuery>,
) -> Result<Response, StatusCode> {
    let (id, version) = active_world(&v.world).await?;
    if query.publication.is_some_and(|requested| requested != id) {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    if requested != version {
        return Err(StatusCode::NOT_FOUND);
    }
    let y = y
        .strip_suffix(".webp")
        .and_then(|y| y.parse::<u32>().ok())
        .ok_or(StatusCode::NOT_FOUND)?;
    let m = manifest(&v.directory, &version, floor)
        .await
        .ok_or(StatusCode::NOT_FOUND)?;
    let path = format!("{zoom}/{x}/{y}.webp");
    let t = m
        .tiles
        .iter()
        .find(|t| t.path == path)
        .ok_or(StatusCode::NOT_FOUND)?;
    let bytes = read_tile(
        &v.directory
            .join(&version)
            .join(floor.to_string())
            .join(path),
        &t.sha256,
    )
    .await
    .ok_or(StatusCode::NOT_FOUND)?;
    if active_world(&v.world).await? != (id, version) {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    Ok((
        [
            (header::CONTENT_TYPE, "image/webp"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        bytes,
    )
        .into_response())
}

pub(crate) async fn read_tile(path: &FsPath, sha256: &str) -> Option<Vec<u8>> {
    let bytes = tokio::fs::read(path).await.ok()?;
    (hex::encode(Sha256::digest(&bytes)) == sha256).then_some(bytes)
}

fn rank_markers(
    query: &str,
    lang: &str,
    markers: &[NpcMarker],
    npcs: &HashMap<&str, &Entity>,
) -> Vec<SearchHit> {
    if query.is_empty() {
        return Vec::new();
    }
    let query = query.to_lowercase();
    let score = |value: &str| {
        let value = value.to_lowercase();
        if value == query {
            3
        } else if value.starts_with(&query) {
            2
        } else if value.contains(&query) {
            1
        } else {
            0
        }
    };
    let mut ranked: Vec<_> = markers
        .iter()
        .filter_map(|marker| {
            let name = npcs
                .get(marker.entity_key.as_str())
                .map_or(marker.entity_key.as_str(), |npc| entity_name(npc, lang));
            let rank = score(name).max(score(&marker.entity_key));
            (rank > 0).then_some((rank, name, marker))
        })
        .collect();
    ranked.sort_by_key(|(rank, _, _)| std::cmp::Reverse(*rank));
    ranked
        .into_iter()
        .take(20)
        .map(|(_, name, marker)| SearchHit {
            name: name.to_owned(),
            x: marker.x,
            y: marker.y,
            floor: marker.floor,
        })
        .collect()
}

pub(crate) async fn thumbnails(
    world: &WorldStore,
    commit: &str,
    id: Uuid,
    kind: &str,
    keys: &[&str],
) -> HashMap<String, String> {
    if !keys.is_empty()
        && let Some((family, _)) = sprites::mapping_family(kind)
    {
        let mappings = world.get_entities(family, keys).await.unwrap_or_default();
        sprites::entity_urls(
            &sprites::configured_static_dir(),
            commit,
            id,
            kind,
            &mappings,
        )
        .await
    } else {
        HashMap::new()
    }
}

pub(crate) fn entity_name<'a>(entity: &'a Entity, lang: &str) -> &'a str {
    let definition = entity
        .data
        .get("definition")
        .or_else(|| entity.data.get("declaration"))
        .unwrap_or(&entity.data);
    let presentation = definition.pointer("/semantics/presentation");
    let native_name = presentation
        .filter(|value| value.get("state").and_then(serde_json::Value::as_str) == Some("KNOWN"))
        .and_then(|value| value.pointer("/value/name"))
        .filter(|value| value.get("state").and_then(serde_json::Value::as_str) == Some("KNOWN"))
        .and_then(|value| value.get("value"));
    [
        entity
            .data
            .pointer("/authoring/profile/details/display_name"),
        definition.get("names").and_then(|names| names.get(lang)),
        definition.get("display_name"),
        definition.get("name"),
        native_name,
    ]
    .into_iter()
    .flatten()
    .filter_map(serde_json::Value::as_str)
    .find(|name| {
        !name.trim().is_empty() && name.len() <= 256 && !name.chars().any(char::is_control)
    })
    .unwrap_or(&entity.key)
}

// SOURCE: Oteryn/Oteryn-Game @857f15f376907c592bb28d854fccff18a15cdf87,
// content/world/npc-placements/placements-00000-00032.json (declaration shape).
pub(crate) fn placement_marker(data: &serde_json::Value) -> Option<NpcMarker> {
    let declaration = data.get("declaration")?;
    let cell = declaration.get("cell")?;
    Some(NpcMarker {
        entity_key: declaration.get("npc")?.as_str()?.to_owned(),
        x: u32::try_from(cell.get("x")?.as_u64()?).ok()?,
        y: u32::try_from(cell.get("y")?.as_u64()?).ok()?,
        floor: u8::try_from(cell.get("floor")?.as_u64()?).ok()?,
    })
}

fn translate(lang: &str, key: &str) -> String {
    let source = if lang == "pl" {
        include_str!("../../../templates/atlas/pl.ftl")
    } else {
        include_str!("../../../templates/atlas/en.ftl")
    };
    let locale = if lang == "pl" {
        unic_langid::langid!("pl")
    } else {
        unic_langid::langid!("en")
    };
    let mut bundle = FluentBundle::new(vec![locale]);
    if let Ok(resource) = FluentResource::try_new(source.into())
        && bundle.add_resource(resource).is_ok()
        && let Some(pattern) = bundle.get_message(key).and_then(|m| m.value())
    {
        return bundle
            .format_pattern(pattern, None, &mut Vec::new())
            .into_owned();
    }
    String::new()
}

#[cfg(test)]
#[path = "web_tests.rs"]
mod tests;

#[cfg(test)]
mod release_guard_tests {
    use super::*;

    #[tokio::test]
    async fn publication_requires_the_matching_installed_atlas_release() {
        let directory =
            FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../../test-support/staging-atlas");
        assert!(release_available(&directory, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").await);
        assert!(!release_available(&directory, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb").await);
    }

    #[tokio::test]
    async fn activation_requires_matching_atlas_release() {
        let directory =
            FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../../test-support/staging-atlas");
        assert!(release_available(&directory, &"a".repeat(40)).await);
        assert!(!release_available(&directory, &"b".repeat(40)).await);
    }
}
