//! Public page navigation owned by this module.
use oteryn_ui::{Group, Registry};

/// Register sections using the existing process enable/mount decisions.
pub fn register(registry: &mut Registry) {
    let flags = crate::config::Flags::configured();
    registry.section(
        crate::web::configured_viewer_mounted(),
        "atlas",
        "shell-atlas",
        "atlas",
        Group::World,
        false,
    );
    registry.section(
        flags.delivery,
        "delivery",
        "shell-delivery",
        "atlas/delivery",
        Group::World,
        false,
    );
    registry.section(
        true,
        "atlas-bestiary",
        "shell-atlas-bestiary",
        "atlas/bestiary",
        Group::World,
        false,
    );
}
