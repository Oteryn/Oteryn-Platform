//! Public page navigation owned by this module.
use oteryn_ui::{Group, Registry};

/// Register sections using the existing process enable/mount decisions.
pub fn register(registry: &mut Registry) {
    let on = |key| std::env::var(key).as_deref() == Ok("true");
    registry.section(
        on("OTERYN_PLAYERDATA_HUNTS_READ"),
        "hunts",
        "shell-hunts",
        "account/hunts",
        Group::Account,
        false,
    );
    registry.section(
        on("OTERYN_JOURNAL_REPORTS_ENABLED"),
        "reports",
        "shell-reports",
        "account/journal/reports",
        Group::Account,
        false,
    );
    registry.section(
        on("OTERYN_PLAYERDATA_PROGRESS_READ_ENABLED")
            && on("OTERYN_PLAYERDATA_GAME_LOGIN_HISTORY_ENABLED"),
        "logins",
        "shell-logins",
        "account/game-logins",
        Group::Account,
        false,
    );
    registry.section(
        on("OTERYN_PLAYERDATA_PLACES_AGGREGATE"),
        "places",
        "shell-places",
        "atlas/places",
        Group::World,
        false,
    );
    registry.section(
        true,
        "item-journal",
        "shell-item-journal",
        "account/journal/items",
        Group::Account,
        false,
    );
    registry.section(
        true,
        "weekly-notes",
        "shell-weekly-notes",
        "account/journal/reports/weekly-note",
        Group::Account,
        false,
    );
    registry.section(
        true,
        "player-journal",
        "shell-player-journal",
        "account/journal",
        Group::Account,
        false,
    );
    registry.section(
        true,
        "account-dashboard",
        "shell-account-dashboard",
        "account/dashboard",
        Group::Account,
        false,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn g9_links_follow_feature_flags_in_both_locales() {
        let mut registry = Registry::default();
        registry.account = true;
        register(&mut registry);
        for lang in ["en", "pl"] {
            let chrome = registry.chrome(
                lang,
                &format!("/{lang}/account"),
                oteryn_ui::Account::SignedIn {
                    csrf: String::new(),
                    passkeys_eligible: false,
                },
            );
            for (flag, section, path) in [
                ("OTERYN_PLAYERDATA_HUNTS_READ", "hunts", "account/hunts"),
                (
                    "OTERYN_JOURNAL_REPORTS_ENABLED",
                    "reports",
                    "account/journal/reports",
                ),
            ] {
                let enabled = std::env::var(flag).as_deref() == Ok("true");
                let url = format!("/{lang}/{path}");
                assert_eq!(chrome.link(section).is_some(), enabled);
                assert_eq!(
                    chrome.player_navigation.iter().any(|link| link.url == url),
                    enabled
                );
            }
            assert!(chrome.link("weekly-notes").is_some());
        }
    }
}
