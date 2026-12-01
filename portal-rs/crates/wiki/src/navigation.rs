//! Public page navigation owned by this module.
use oteryn_ui::{Group, Registry};

/// Register sections using the existing process enable/mount decisions.
pub fn register(registry: &mut Registry) {
    register_sections(
        registry,
        crate::entities::enabled(),
        std::env::var("PORTAL_CALCULATORS_ENABLED").as_deref() == Ok("true"),
        crate::places::enabled(),
    );
}

fn register_sections(registry: &mut Registry, entities: bool, calculators: bool, places: bool) {
    registry.section(true, "wiki", "shell-wiki", "wiki", Group::World, true);
    registry.section(
        entities,
        "creatures",
        "thais-home-bestiary",
        "wiki/creatures",
        Group::World,
        false,
    );
    registry.section(
        calculators,
        "calculators",
        "shell-calculators",
        "wiki/calculators",
        Group::World,
        false,
    );
    registry.section(
        places,
        "wiki-places",
        "shell-wiki-places",
        "wiki/places",
        Group::World,
        false,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_navigation_matches_the_feature_flag() -> Result<(), Box<dyn std::error::Error>> {
        for enabled in [false, true] {
            let mut registry = Registry::default();
            register_sections(&mut registry, false, false, enabled);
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
                        header.contains(&format!("href=\"/{lang}/wiki/places\"")),
                        enabled
                    );
                    assert!(header.contains(&format!("href=\"/{lang}/wiki\"")));
                }
            }
        }
        Ok(())
    }
}
