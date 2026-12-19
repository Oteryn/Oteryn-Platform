//! Game world data read-only from a pinned game release: entities, links, map and sprites (design T14, T42).
pub mod sprites;

mod import;
mod store;
mod types;

pub use store::{NpcMarkerSnapshot, WorldStore};
pub use types::{
    Entity, ImportConfig, ImportIssue, ImportMapping, ImportReport, SchemaScope, VersionStatus,
    WorldError, WorldOptions,
};

pub mod admin;

/// Locked native offline catalogue consumer (inactive candidates only).
pub mod catalog;

#[cfg(test)]
mod begin_guard_tests;

#[cfg(test)]
#[path = "../tests/support/catalog.rs"]
mod catalog_fixture;

/// Canonical public entity families shared by imports, approvals, wiki and atlas.
/// Unknown application-specific families retain their identity.
pub fn canonical_kind(kind: &str) -> &str {
    match kind {
        "items" => "Item",
        "creatures" => "Creature",
        "npcs" => "NPC",
        "spells" => "Spell",
        "quests" => "Quest",
        "loot" => "Loot",
        "achievements" => "Achievement",
        "areas" => "Area",
        "spawns" => "Spawn.Source",
        _ => kind,
    }
}

#[cfg(test)]
#[path = "../../admin/src/test_staff.rs"]
pub mod test_staff;

/// Resolve world reads consistently across public consumers. All explicit flags must enable reads.
pub fn configured_world_enabled() -> bool {
    configured_world_enabled_from(&|key| std::env::var(key).ok())
}

/// Resolve world reads with the same rules using a supplied configuration source.
pub fn configured_world_enabled_from<T: AsRef<std::ffi::OsStr>>(
    lookup: &dyn Fn(&str) -> Option<T>,
) -> bool {
    let primary = lookup("OTERYN_WORLD_ENABLED");
    let legacy = lookup("PORTAL_WORLD_ENABLED");
    (primary.is_some() || legacy.is_some())
        && primary.is_none_or(|value| value.as_ref() == "true")
        && legacy.is_none_or(|value| value.as_ref() == "1")
}
