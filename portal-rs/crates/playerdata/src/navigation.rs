//! Public page navigation owned by this module.
use oteryn_ui::{Group, Registry};

/// Register sections using the existing process enable/mount decisions.
pub fn register(registry: &mut Registry) {
    register_with(registry, |key| std::env::var(key).as_deref() == Ok("true"));
}

fn register_with(registry: &mut Registry, on: impl Fn(&str) -> bool) {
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
        crate::logins::Logins::history_enabled(
            on("OTERYN_PLAYERDATA_PROGRESS_READ_ENABLED"),
            on("OTERYN_PLAYERDATA_GAME_LOGIN_HISTORY_ENABLED"),
        ),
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

    const HUNTS: &str = "OTERYN_PLAYERDATA_HUNTS_READ";
    const REPORTS: &str = "OTERYN_JOURNAL_REPORTS_ENABLED";

    #[test]
    fn g9_links_follow_feature_flags_in_both_locales() {
        for enabled_flags in [&[][..], &[HUNTS], &[REPORTS], &[HUNTS, REPORTS]] {
            check_links(enabled_flags);
        }
    }

    fn check_links(enabled_flags: &[&str]) {
        let mut registry = Registry::default();
        registry.account = true;
        register_with(&mut registry, |flag| enabled_flags.contains(&flag));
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
                (HUNTS, "hunts", "account/hunts"),
                (REPORTS, "reports", "account/journal/reports"),
            ] {
                let enabled = enabled_flags.contains(&flag);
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
