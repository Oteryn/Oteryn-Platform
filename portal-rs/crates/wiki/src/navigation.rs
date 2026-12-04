//! Public page navigation owned by this module.
use oteryn_ui::{Group, Registry};

/// Register sections using the existing process enable/mount decisions.
pub fn register(registry: &mut Registry) {
    let on = |key| std::env::var(key).as_deref() == Ok("true");
    registry.section(true, "wiki", "shell-wiki", "wiki", Group::World, true);
    registry.section(
        on("PORTAL_WIKI_ENTITIES_ENABLED"),
        "creatures",
        "thais-home-bestiary",
        "wiki/creatures",
        Group::World,
        false,
    );
    registry.section(
        on("PORTAL_CALCULATORS_ENABLED"),
        "calculators",
        "shell-calculators",
        "wiki/calculators",
        Group::World,
        false,
    );
    register_places(registry, crate::places::sample_catalog_enabled());
}

fn register_places(registry: &mut Registry, enabled: bool) {
    registry.section(
        enabled,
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
    fn hunting_places_navigation_requires_the_feature() {
        for enabled in [false, true] {
            let mut registry = Registry::default();
            register_places(&mut registry, enabled);
            for lang in ["en", "pl"] {
                let chrome = registry.chrome(lang, "/", oteryn_ui::Account::Anonymous);
                assert_eq!(
                    chrome.link("wiki-places").map(|link| link.url.as_str()),
                    enabled.then(|| format!("/{lang}/wiki/places")).as_deref(),
                );
            }
        }
    }
}
