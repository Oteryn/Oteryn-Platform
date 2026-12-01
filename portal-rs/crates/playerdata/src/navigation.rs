//! Public page navigation owned by this module.
use oteryn_ui::{Group, Registry};

/// Register sections using the existing process enable/mount decisions.
pub fn register(registry: &mut Registry) {
    register_from(registry, |key| std::env::var(key).as_deref() == Ok("true"));
}

fn register_from(registry: &mut Registry, on: impl Fn(&str) -> bool) {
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
    use oteryn_ui::{Account, panels::Panel};

    #[test]
    fn reports_flag_controls_navigation_and_player_panel_in_both_locales() {
        for enabled in [false, true] {
            let mut registry = Registry::default();
            register_from(&mut registry, |key| {
                enabled && key == "OTERYN_JOURNAL_REPORTS_ENABLED"
            });
            for lang in ["pl", "en"] {
                let report = format!("/{lang}/account/journal/reports");
                let notes = format!("{report}/weekly-note");
                let chrome = registry.chrome(lang, &report, Account::Anonymous);
                assert_eq!(
                    chrome.link("reports").map(|link| &link.url),
                    enabled.then_some(&report)
                );
                assert_eq!(
                    chrome.link("weekly-notes").map(|link| &link.url),
                    Some(&notes)
                );
                let links = registry.panels.links(Panel::Player, lang, |_| true);
                assert_eq!(links.iter().any(|link| link.url == report), enabled);
                assert!(links.iter().any(|link| link.url == notes));
            }
        }
    }
}
