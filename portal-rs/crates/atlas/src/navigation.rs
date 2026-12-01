//! Public page navigation owned by this module.
use oteryn_ui::{Group, Registry};

/// Register sections using the existing process enable/mount decisions.
pub fn register(registry: &mut Registry) {
    let flags = crate::config::Flags::configured();
    register_sections(
        registry,
        flags.viewer && !crate::web::configured_directory().as_os_str().is_empty(),
        flags,
        crate::bestiary::web::enabled(),
    );
}

fn register_sections(
    registry: &mut Registry,
    viewer: bool,
    flags: crate::config::Flags,
    bestiary: bool,
) {
    registry.section(viewer, "atlas", "shell-atlas", "atlas", Group::World, false);
    registry.section(
        flags.delivery && flags.world,
        "delivery",
        "shell-delivery",
        "atlas/delivery",
        Group::World,
        false,
    );
    registry.section(
        bestiary,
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
    fn bestiary_navigation_matches_the_feature_flag() -> Result<(), Box<dyn std::error::Error>> {
        for enabled in [false, true] {
            let mut registry = Registry::default();
            register_sections(
                &mut registry,
                true,
                crate::config::Flags {
                    viewer: true,
                    delivery: false,
                    world: false,
                },
                enabled,
            );
            for lang in ["pl", "en"] {
                for account in [
                    oteryn_ui::Account::Anonymous,
                    oteryn_ui::Account::SignedIn {
                        csrf: String::new(),
                        passkeys_eligible: false,
                    },
                ] {
                    let chrome = registry.chrome(lang, "/", account);
                    let (header, _) =
                        oteryn_ui::shell_parts(&chrome).ok_or("missing portal shell")?;
                    assert_eq!(
                        header.contains(&format!("href=\"/{lang}/atlas/bestiary\"")),
                        enabled
                    );
                    assert!(header.contains(&format!("href=\"/{lang}/atlas\"")));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn delivery_navigation_requires_delivery_and_world() -> Result<(), Box<dyn std::error::Error>> {
        for delivery in [false, true] {
            for world in [false, true] {
                let mut registry = Registry::default();
                register_sections(
                    &mut registry,
                    true,
                    crate::config::Flags {
                        viewer: true,
                        delivery,
                        world,
                    },
                    false,
                );
                for lang in ["pl", "en"] {
                    let chrome = registry.chrome(lang, "/", oteryn_ui::Account::Anonymous);
                    let (header, _) =
                        oteryn_ui::shell_parts(&chrome).ok_or("missing portal shell")?;
                    assert_eq!(
                        header.contains(&format!("href=\"/{lang}/atlas/delivery\"")),
                        delivery && world
                    );
                    assert!(header.contains(&format!("href=\"/{lang}/atlas\"")));
                }
            }
        }
        Ok(())
    }
}
