//! Public page navigation owned by this module.
use oteryn_ui::{Group, Registry};

/// Register sections using the existing process enable/mount decisions.
pub fn register(registry: &mut Registry) {
    registry.section(
        crate::web::configured_viewer_mounted(),
        "atlas",
        "shell-atlas",
        "atlas",
        Group::World,
        false,
    );
    registry.section(
        crate::delivery::wiki_map_links_enabled(),
        "delivery",
        "shell-delivery",
        "atlas/delivery",
        Group::World,
        false,
    );
    // The configured Bestiary has no qualified owner-data source yet.
}
