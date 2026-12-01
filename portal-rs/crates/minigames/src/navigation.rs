//! Public page navigation owned by this module.
use oteryn_ui::{Group, Registry};

/// Register sections using the existing process enable/mount decisions.
pub fn register(registry: &mut Registry) {
    let on = |key| std::env::var(key).as_deref() == Ok("true");
    registry.section(
        on("OTERYN_LEAGUE_ENABLED"),
        "league",
        "shell-league",
        "league",
        Group::Play,
        false,
    );
    registry.section(
        crate::puzzles::Flags::configured().daily_puzzles,
        "puzzles",
        "shell-puzzles",
        "puzzles",
        Group::Play,
        false,
    );
    registry.section(
        on("OTERYN_COLLECTION_ENABLED"),
        "collection",
        "shell-collection",
        "collection",
        Group::Play,
        false,
    );
    registry.section(
        on("OTERYN_SEASON_PASS_ENABLED"),
        "pass",
        "shell-pass",
        "pass",
        Group::Play,
        false,
    );
    let collection_pvp = crate::collection_pvp::http::configured_flags();
    registry.section(
        collection_pvp.pvp || collection_pvp.sets,
        "collection-pvp",
        "shell-collection-pvp",
        "collection-pvp",
        Group::Play,
        false,
    );
}
