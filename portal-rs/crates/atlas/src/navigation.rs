//! Public page navigation owned by this module.
use oteryn_ui::{Group, Registry};

/// Register sections using the existing process enable/mount decisions.
pub fn register(registry: &mut Registry) {
    let flags = crate::config::Flags::configured();
    let has_directory = std::env::var_os("OTERYN_ATLAS_DIRECTORY").is_some_and(|p| !p.is_empty());
    register_sections(registry, flags, has_directory);
}

fn register_sections(registry: &mut Registry, flags: crate::config::Flags, has_directory: bool) {
    registry.section(
        flags.viewer_enabled() && has_directory,
        "atlas",
        "shell-atlas",
        "atlas",
        Group::World,
        false,
    );
    registry.section(
        flags.delivery_enabled(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atlas_navigation_requires_each_feature_and_world_flag() {
        for (delivery, world) in [(false, true), (true, false), (true, true)] {
            let mut registry = Registry::default();
            let flags = crate::config::Flags {
                viewer: true,
                delivery,
                world,
            };
            register_sections(&mut registry, flags, true);
            for lang in ["en", "pl"] {
                let chrome = registry.chrome(lang, "/", oteryn_ui::Account::Anonymous);
                assert_eq!(
                    chrome
                        .entries
                        .iter()
                        .any(|link| link.url == format!("/{lang}/atlas/delivery")),
                    delivery && world,
                );
                assert_eq!(
                    chrome
                        .entries
                        .iter()
                        .any(|link| link.url == format!("/{lang}/atlas")),
                    world,
                );
                assert!(
                    chrome
                        .entries
                        .iter()
                        .any(|link| link.section == "atlas-bestiary")
                );
            }
        }
    }
}
