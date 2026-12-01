use std::sync::{Arc, atomic::AtomicBool};

use axum::{Router, http::StatusCode};
use oteryn_web::search::{self, SearchState, WorldProvider};
use oteryn_world::{WorldOptions, WorldStore, catalog::CatalogStore};
use sqlx::PgPool;

pub(crate) fn configured(pool: PgPool, catalog_ready: Arc<AtomicBool>) -> Router {
    let enabled = std::env::var("PORTAL_WIKI_ENTITIES_ENABLED").as_deref() == Ok("true");
    let catalog = (enabled && oteryn_world::catalog::publication_enabled())
        .then(|| CatalogStore::configured(pool.clone(), catalog_ready));
    routes(pool, enabled, catalog)
}

pub(crate) fn routes(pool: PgPool, enabled: bool, catalog: Option<CatalogStore>) -> Router {
    let world = enabled.then(|| {
        let world = WorldStore::new(pool.clone(), WorldOptions { enabled: true });
        let selection = Arc::new({
            let catalog = catalog.clone();
            let world = world.clone();
            move || -> search::VisibilityFuture {
                let catalog = catalog.clone();
                let world = world.clone();
                Box::pin(async move {
                    let version = match catalog {
                        Some(catalog) => catalog.active_version_id().await.map_err(unavailable)?,
                        None => world.active_version_id().await.map_err(unavailable)?,
                    };
                    Ok(version.map(|version| version.to_string()))
                })
            }
        });
        let reader = Arc::new(
            move |lang: String, kind: String, key: String| -> search::VisibilityFuture {
                let world = world.clone();
                let catalog = catalog.clone();
                Box::pin(async move {
                    let entity = match catalog {
                        Some(catalog) => {
                            if !catalog.available(&kind).await.map_err(unavailable)? {
                                return Ok(None);
                            }
                            catalog.get_entity(&kind, &key).await.map_err(unavailable)?
                        }
                        None => world.get_entity(&kind, &key).await.map_err(unavailable)?,
                    };
                    Ok(entity.map(|entity| search::world_title(&entity.data, &entity.key, &lang)))
                })
            },
        );
        WorldProvider { selection, reader }
    });
    search::routes(SearchState {
        characters: oteryn_community::profiles::configured_search(pool.clone()),
        pool,
        world,
    })
}

fn unavailable(_: impl std::error::Error) -> StatusCode {
    StatusCode::SERVICE_UNAVAILABLE
}

#[cfg(test)]
mod tests;
