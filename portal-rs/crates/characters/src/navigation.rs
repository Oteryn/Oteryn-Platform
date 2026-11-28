//! Account section navigation, using existing feature flags.
use oteryn_ui::{Group, Registry};
/// Register character and account display links.
pub fn register(registry: &mut Registry) {
    registry.section(
        crate::create_web::Settings::configured().exchange_ready(),
        "create-character",
        "shell-create-character",
        "account/characters/new",
        Group::Account,
        false,
    );
    registry.section(
        std::env::var("OTERYN_ACCOUNT_BADGES_ENABLED").as_deref() == Ok("true"),
        "account-badges",
        "shell-account-badges",
        "account/badges",
        Group::Account,
        false,
    );
    registry.section(
        true,
        "account-display",
        "shell-account-display",
        "account/display",
        Group::Account,
        false,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, process::Command};

    #[test]
    fn character_creation_link_requires_all_route_flags() -> std::io::Result<()> {
        const EXPECT_LINK: &str = "OTERYN_TEST_EXPECT_CHARACTER_CREATION_LINK";
        const SOURCE: &str = "oteryn:character-authority:primary";
        if let Ok(expected) = env::var(EXPECT_LINK) {
            crate::create_web::Settings::configure_exchange(crate::commands::Settings {
                enabled: true,
                source_authority: SOURCE.into(),
                ..Default::default()
            });
            let mut registry = Registry::default();
            register(&mut registry);
            let chrome = registry.chrome("en", "/en/", oteryn_ui::Account::Anonymous);
            assert_eq!(
                chrome.link("create-character").is_some(),
                expected == "true"
            );
            return Ok(());
        }

        let flags = [
            "OTERYN_CHARACTER_CREATE_WEB_ENABLED",
            "OTERYN_CHARACTER_COMMANDS_ENABLED",
            "OTERYN_CHARACTER_COMMAND_CREATE_ENABLED",
        ];
        // Isolate the flag combinations from other tests without changing process globals.
        for disabled in flags.into_iter().map(Some).chain([None]) {
            let mut child = Command::new(env::current_exe()?);
            child.args([
                "--exact",
                "navigation::tests::character_creation_link_requires_all_route_flags",
            ]);
            child.env(EXPECT_LINK, disabled.is_none().to_string());
            child.env("OTERYN_CHARACTER_COMMAND_SOURCE_AUTHORITY", SOURCE);
            for flag in flags {
                child.env(
                    flag,
                    if disabled == Some(flag) {
                        "false"
                    } else {
                        "true"
                    },
                );
            }
            let output = child.output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed;"),
                "disabled flag: {disabled:?}\n{}",
                stdout,
            );
        }
        Ok(())
    }
}
