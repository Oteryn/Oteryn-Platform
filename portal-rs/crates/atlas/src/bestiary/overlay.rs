use super::{Error, Map, PageQuery, Result, Snapshot};
use crate::{spawns::Cell, tiles::Manifest, web::Viewer};
use oteryn_world::VersionStatus;
use serde::Serialize;
use tokio::io::AsyncReadExt;

/// The shared browser viewer reads this shape. Its public NPC layer is empty;
/// the bestiary layer gets its markers from the accessible list in the template.
#[derive(Serialize)]
pub(super) struct View {
    fullscreen: crate::web::Fullscreen,
    manifests: Vec<Manifest>,
    markers: [(); 0],
    x: u32,
    y: u32,
    floor: u8,
    zoom: u32,
}

impl View {
    pub(super) async fn load(
        viewer: &Viewer,
        snapshot: &Snapshot,
        map: &Map,
        query: &PageQuery,
        lang: &str,
    ) -> Result<Option<Self>> {
        let id = snapshot.world_version_id;
        let commit = &snapshot.world_version;
        if !viewer.enabled
            || viewer.directory.as_os_str().is_empty()
            || viewer.world.active_version_id().await.ok().flatten() != Some(id)
            || !viewer
                .world
                .import_report(id)
                .await
                .ok()
                .flatten()
                .is_some_and(|report| {
                    report.status == VersionStatus::Ready && report.source_commit == *commit
                })
        {
            return Ok(None);
        }

        let mut manifests = Vec::new();
        for floor in 0..=15 {
            if let Some(manifest) = manifest(viewer, commit, floor).await {
                manifests.push(manifest);
            }
        }
        if viewer.world.active_version_id().await.ok().flatten() != Some(id) {
            return Ok(None);
        }
        let Some(first) = map
            .entries
            .iter()
            .flat_map(|entry| &entry.spawns)
            .find(|point| manifests.iter().any(|m| contains(m, point.cell)))
        else {
            return Ok(None);
        };

        let floor = query.z.unwrap_or(first.cell.floor);
        let m = manifests
            .iter()
            .find(|m| m.floor == floor)
            .ok_or(Error::BadInput)?;
        let x = query.x.unwrap_or_else(|| {
            if floor == first.cell.floor {
                u32::from(first.cell.x)
            } else {
                m.bounds.min_x + (m.bounds.max_x - m.bounds.min_x) / 2
            }
        });
        let y = query.y.unwrap_or_else(|| {
            if floor == first.cell.floor {
                u32::from(first.cell.y)
            } else {
                m.bounds.min_y + (m.bounds.max_y - m.bounds.min_y) / 2
            }
        });
        let zoom = query
            .zoom
            .unwrap_or_else(|| m.levels.last().map_or(0, |level| level.z));
        if !(m.bounds.min_x..m.bounds.max_x).contains(&x)
            || !(m.bounds.min_y..m.bounds.max_y).contains(&y)
            || !m.levels.iter().any(|level| level.z == zoom)
        {
            return Err(Error::BadInput);
        }
        Ok(Some(Self {
            fullscreen: crate::web::Fullscreen::new(lang),
            manifests,
            markers: [],
            x,
            y,
            floor,
            zoom,
        }))
    }

    pub(super) fn contains(&self, cell: &Cell) -> bool {
        self.manifests.iter().any(|m| contains(m, *cell))
    }

    pub(super) fn data(&self) -> std::result::Result<String, askama::Error> {
        serde_json::to_string(self).map_err(|_| askama::Error::Fmt)
    }
}

fn contains(manifest: &Manifest, cell: Cell) -> bool {
    manifest.floor == cell.floor
        && (manifest.bounds.min_x..manifest.bounds.max_x).contains(&u32::from(cell.x))
        && (manifest.bounds.min_y..manifest.bounds.max_y).contains(&u32::from(cell.y))
}

async fn manifest(viewer: &Viewer, commit: &str, floor: u8) -> Option<Manifest> {
    const MAX_BYTES: u64 = 8 * 1024 * 1024;
    let file = tokio::fs::File::open(
        viewer
            .directory
            .join(commit)
            .join(floor.to_string())
            .join("manifest.json"),
    )
    .await
    .ok()?;
    let mut bytes = Vec::new();
    let len = file
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    if len as u64 > MAX_BYTES {
        return None;
    }
    let mut m: Manifest = serde_json::from_slice(&bytes).ok()?;
    if m.format_version != 1
        || m.world_version != commit
        || m.floor != floor
        || m.tile_size != 256
        || m.bounds.max_x <= m.bounds.min_x
        || m.bounds.max_y <= m.bounds.min_y
        || m.levels.is_empty()
        || m.levels.len() > 32
        || m.levels
            .iter()
            .enumerate()
            .any(|(i, level)| u32::try_from(i).ok() != Some(level.z))
        || m.tiles.is_empty()
    {
        return None;
    }
    // The browser only needs the tile grid; the tile endpoint checks tile hashes.
    m.tiles = Vec::new();
    Some(m)
}
