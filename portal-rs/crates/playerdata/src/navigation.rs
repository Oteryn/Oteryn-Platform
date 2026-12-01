//! Public page navigation owned by this module.
use oteryn_ui::{Group, Registry};

/// Register sections using the existing process enable/mount decisions.
pub fn register(registry: &mut Registry) {
    register_from(registry, |key| std::env::var(key).ok());
}

pub(crate) fn register_from(registry: &mut Registry, get: impl Fn(&str) -> Option<String>) {
    let on = |key| get(key).as_deref() == Some("true");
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
        crate::logins::Flags::read_flags(&get)
            .history_visible(&get(crate::journal::PROGRESS_SOURCE).unwrap_or_default()),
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
    fn shell_login_history_requires_both_read_flags_and_configured_source() {
        for progress in [false, true] {
            for logins in [false, true] {
                for source in ["", "journal.test"] {
                    let mut registry = Registry::default();
                    register_from(&mut registry, |key| match key {
                        "OTERYN_PLAYERDATA_PROGRESS_READ_ENABLED" => Some(progress.to_string()),
                        "OTERYN_PLAYERDATA_GAME_LOGIN_HISTORY_ENABLED" => Some(logins.to_string()),
                        crate::journal::PROGRESS_SOURCE => Some(source.to_owned()),
                        _ => None,
                    });
                    for lang in ["en", "pl"] {
                        let chrome = registry.chrome(lang, "/", oteryn_ui::Account::Anonymous);
                        let link = chrome.link("logins");
                        assert_eq!(link.is_some(), progress && logins && !source.is_empty());
                        if let Some(link) = link {
                            assert_eq!(link.url, format!("/{lang}/account/game-logins"));
                        }
                        assert!(chrome.link("player-journal").is_some());
                    }
                }
            }
        }
    }
}
