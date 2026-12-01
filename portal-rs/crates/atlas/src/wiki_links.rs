//! Resolve Atlas links against the same public source selected by Wiki.
use oteryn_world::{WorldStore, catalog::CatalogStore};
use std::{collections::HashSet, sync::Arc};
use uuid::Uuid;

#[derive(Clone, Debug, Default)]
pub enum WikiEntityLinks {
    #[default]
    Disabled,
    Legacy,
    Catalog(Arc<CatalogStore>),
}

impl WikiEntityLinks {
    pub fn new(enabled: bool, catalog: Option<&CatalogStore>) -> Self {
        match (enabled, catalog) {
            (false, _) => Self::Disabled,
            (true, None) => Self::Legacy,
            (true, Some(catalog)) => Self::Catalog(Arc::new(catalog.clone())),
        }
    }

    /// Candidates must already be public in the supplied legacy publication.
    pub(crate) async fn visible_keys<'a>(
        &self,
        world: &WorldStore,
        publication: Uuid,
        kind: &str,
        candidates: impl IntoIterator<Item = &'a str>,
    ) -> HashSet<String> {
        if matches!(self, Self::Disabled) {
            return HashSet::new();
        }
        let keys: HashSet<_> = candidates
            .into_iter()
            // Dot segments are normalized by browsers before they reach Wiki.
            .filter(|key| {
                !key.is_empty()
                    && key.len() <= 512
                    && !key.chars().any(char::is_control)
                    && !matches!(*key, "." | "..")
            })
            .collect();
        match self {
            Self::Catalog(catalog) => {
                let keys: Vec<_> = keys.into_iter().collect();
                catalog
                    .visible_keys(kind, &keys)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .collect()
            }
            Self::Legacy if world.active_version_id().await.ok().flatten() == Some(publication) => {
                keys.into_iter().map(str::to_owned).collect()
            }
            _ => HashSet::new(),
        }
    }
}
