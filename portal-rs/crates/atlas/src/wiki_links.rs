use std::{collections::HashSet, sync::Arc};

use oteryn_world::{WorldStore, catalog::CatalogStore};
use uuid::Uuid;

/// The public entity reader selected by Wiki. An absent router extension means
/// Wiki entities are disabled.
#[derive(Clone, Debug)]
pub enum WikiLinks {
    Legacy(WorldStore),
    Catalogue(Arc<CatalogStore>),
}

pub(crate) async fn visible_keys<'a>(
    wiki: Option<&WikiLinks>,
    kind: &str,
    legacy_version: Uuid,
    keys: impl Iterator<Item = &'a str>,
) -> HashSet<String> {
    let Some(wiki) = wiki else {
        return HashSet::new();
    };
    // The Wiki detail route accepts these labels, and a browser can navigate
    // to them as a single path segment.
    let keys: HashSet<_> = keys
        .filter(|key| {
            !matches!(*key, "" | "." | "..")
                && key.len() <= 512
                && !key.chars().any(char::is_control)
        })
        .collect();
    if keys.is_empty() {
        return HashSet::new();
    }
    let keys: Vec<_> = keys.into_iter().collect();
    let visible = match wiki {
        WikiLinks::Legacy(world) => world
            .visible_entity_keys(kind, legacy_version, &keys)
            .await
            .ok(),
        WikiLinks::Catalogue(catalog) => catalog.visible_entity_keys(kind, &keys).await.ok(),
    };
    visible.into_iter().flatten().collect()
}
