//! Public page navigation owned by this module.
use oteryn_ui::{Group, Registry};

use crate::entities::EntityState;

/// Register sections using the existing process enable/mount decisions.
pub fn register(registry: &mut Registry) {
    let on = |key| std::env::var(key).as_deref() == Ok("true");
    registry.section(true, "wiki", "shell-wiki", "wiki", Group::World, true);
    registry.section(
        on("PORTAL_CALCULATORS_ENABLED"),
        "calculators",
        "shell-calculators",
        "wiki/calculators",
        Group::World,
        false,
    );
    registry.section(
        true,
        "wiki-places",
        "shell-wiki-places",
        "wiki/places",
        Group::World,
        false,
    );
}

/// Register the Bestiary on a request-local registry using the Wiki's current source.
pub async fn register_catalogue(registry: &mut Registry, entities: &EntityState) {
    let creatures = entities
        .selection()
        .await
        .is_ok_and(|selection| selection.kinds.contains(&"creatures"));
    registry.section(
        creatures,
        "creatures",
        "thais-home-bestiary",
        "wiki/creatures",
        Group::World,
        false,
    );
}
