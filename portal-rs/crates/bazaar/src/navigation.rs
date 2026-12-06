//! Public page navigation owned by this module.
use oteryn_ui::{
    Group, Registry,
    panels::{Entry, Panel, Permission},
};

/// Register trading links and the independently enabled account activity link.
pub fn register(registry: &mut Registry, runtime_available: bool, activity_enabled: bool) {
    registry.section(
        runtime_available,
        "bazaar",
        "shell-bazaar",
        "bazaar",
        Group::World,
        false,
    );
    registry.section(
        runtime_available,
        "account-bazaar",
        "shell-account-bazaar",
        "account/bazaar",
        Group::Account,
        false,
    );
    registry.panels.register(
        activity_enabled,
        Entry {
            panel: Panel::Player,
            route: "account/bazaar/activity",
            label: "bazaar-activity-title",
            permission: Permission::AccountOwner,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use oteryn_ui::Account;

    #[test]
    fn both_bazaar_links_follow_runtime_availability() {
        for runtime_available in [false, true] {
            let mut registry = Registry::default();
            register(&mut registry, runtime_available, false);
            for lang in ["en", "pl"] {
                let chrome = registry.chrome(lang, "/", Account::Anonymous);
                for (id, path) in [("bazaar", "bazaar"), ("account-bazaar", "account/bazaar")] {
                    assert_eq!(
                        chrome.link(id).map(|link| link.url.clone()),
                        runtime_available.then(|| format!("/{lang}/{path}"))
                    );
                }
            }
        }
    }

    #[test]
    fn account_activity_link_follows_its_own_flag() -> Result<(), &'static str> {
        for runtime_available in [false, true] {
            for activity_enabled in [false, true] {
                let mut registry = Registry::default();
                register(&mut registry, runtime_available, activity_enabled);
                for (lang, label) in [("en", "Bazaar activity"), ("pl", "Aktywność na Bazarze")] {
                    let href = format!(r#"href="/{lang}/account/bazaar/activity""#);
                    let account = Account::SignedIn {
                        csrf: String::new(),
                        passkeys_eligible: false,
                    };
                    let chrome = registry.chrome(lang, "/account", account);
                    let (header, _) =
                        oteryn_ui::shell_parts(&chrome).ok_or("render account shell")?;
                    assert_eq!(
                        header.contains(&href),
                        activity_enabled,
                        "{lang}, trading enabled: {runtime_available}"
                    );
                    if activity_enabled {
                        assert!(header.contains(&format!("{href}>{label}</a>")));
                    }
                    let anonymous = registry.chrome(lang, "/account", Account::Anonymous);
                    let (header, _) =
                        oteryn_ui::shell_parts(&anonymous).ok_or("render anonymous shell")?;
                    assert!(!header.contains("/account/bazaar/activity"));
                }
            }
        }
        Ok(())
    }
}
