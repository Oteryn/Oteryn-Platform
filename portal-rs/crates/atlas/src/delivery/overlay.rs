//! Delivery map presentation over the viewer's publication-gated tile route.
use std::{
    collections::{BTreeMap, BTreeSet},
    io::ErrorKind,
    path::Path,
};

use askama::Template;
use oteryn_world::WorldStore;

use super::{Delivery, Spawn};
use crate::{tiles::Manifest, web};

#[derive(Template)]
#[template(path = "overlay.html", config = "src/delivery/askama.toml")]
struct Overlay<'a> {
    title: &'a str,
    floor_label: &'a str,
    floors: Vec<Floor>,
}

struct Floor {
    number: u8,
    tile: String,
    width: u32,
    height: u32,
    markers: Vec<(f64, f64)>,
}

pub(super) struct Map {
    waypoints: BTreeMap<u8, BTreeSet<(u32, u32)>>,
    pub(super) overview: Option<String>,
}

impl Map {
    pub(super) fn has_waypoint(&self, spawn: &Spawn) -> bool {
        let (Ok(floor), Ok(x), Ok(y)) = (
            u8::try_from(spawn.floor),
            u32::try_from(spawn.x),
            u32::try_from(spawn.y),
        ) else {
            return false;
        };
        self.waypoints
            .get(&floor)
            .is_some_and(|points| points.contains(&(x, y)))
    }
}

pub(super) async fn load(
    store: &WorldStore,
    directory: &Path,
    delivery: &Delivery,
    title: &str,
    floor_label: &str,
) -> Option<Map> {
    let (version, commit) = web::active_world(store).await.ok()?;
    if version != delivery.version
        || !matches!(commit.len(), 40 | 64)
        || !commit.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    let mut waypoints: BTreeMap<u8, BTreeSet<(u32, u32)>> = BTreeMap::new();
    for spawn in delivery.sources.iter().flat_map(|source| &source.spawns) {
        let (Ok(floor), Ok(x), Ok(y)) = (
            u8::try_from(spawn.floor),
            u32::try_from(spawn.x),
            u32::try_from(spawn.y),
        ) else {
            continue;
        };
        waypoints.entry(floor).or_default().insert((x, y));
    }

    let mut floors = Some(Vec::new());
    for (&floor, points) in &mut waypoints {
        let manifest = match web::read_manifest(directory, &commit, floor).await {
            Ok(manifest) => manifest,
            Err(error) => {
                points.clear();
                if error.kind() != ErrorKind::NotFound {
                    floors = None;
                }
                continue;
            }
        };
        points.retain(|&(x, y)| web::contains(&manifest, x, y));
        if let Some(floors_so_far) = &mut floors {
            match Floor::overview(&manifest, points) {
                Some(floor) if !floor.markers.is_empty() => floors_so_far.push(floor),
                Some(_) => {}
                None => floors = None,
            }
        }
    }
    // An import can republish the same commit under a different world version.
    if store.active_version_id().await.ok()? != Some(version) {
        return None;
    }
    let overview = floors
        .filter(|floors| !floors.is_empty())
        .and_then(|floors| {
            Overlay {
                title,
                floor_label,
                floors,
            }
            .render()
            .ok()
        });
    Some(Map {
        waypoints,
        overview,
    })
}

impl Floor {
    fn overview(manifest: &Manifest, points: &BTreeSet<(u32, u32)>) -> Option<Self> {
        let overview = manifest.levels.first()?;
        let bounds = &manifest.bounds;
        // The tile builder always fits its coarsest level in one padded tile.
        if overview.z != 0
            || !(1..=256).contains(&overview.width)
            || !(1..=256).contains(&overview.height)
            || overview.columns != 1
            || overview.rows != 1
            || !manifest.tiles.iter().any(|tile| tile.path == "0/0/0.webp")
        {
            return None;
        }
        let x_scale = f64::from(overview.width) / f64::from(bounds.max_x - bounds.min_x);
        let y_scale = f64::from(overview.height) / f64::from(bounds.max_y - bounds.min_y);
        let markers = points
            .iter()
            .map(|&(x, y)| {
                (
                    f64::from(x - bounds.min_x) * x_scale,
                    f64::from(y - bounds.min_y) * y_scale,
                )
            })
            .collect();
        Some(Self {
            number: manifest.floor,
            tile: format!(
                "/atlas/tiles/{}/{}/0/0/0.webp",
                manifest.world_version, manifest.floor
            ),
            width: overview.width,
            height: overview.height,
            markers,
        })
    }
}
