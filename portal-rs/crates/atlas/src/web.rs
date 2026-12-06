//! Public atlas viewer. Only active, successfully built world versions are served.
use std::{
    collections::{HashMap, HashSet},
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
        kind: &'a str,
        keys: &'a [&'a str],
    ) -> Pin<Box<dyn Future<Output = HashSet<String>> + Send + 'a>>;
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
        enabled: flags.viewer,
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
        crate::config::Flags::configured().viewer,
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
            if response.status() == StatusCode::SERVICE_UNAVAILABLE {
                response
                    .headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            }
            response
        }))
        .with_state(Arc::new(viewer))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Coordinates {
    x: Option<u32>,
    y: Option<u32>,
    z: Option<u8>,
    zoom: Option<u32>,
    version: Option<Uuid>,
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
