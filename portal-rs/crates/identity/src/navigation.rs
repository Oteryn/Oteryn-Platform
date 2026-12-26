//! Account navigation uses the same configuration as the account routes.
use oteryn_ui::{Account, Group, NavLink, Registry};

fn enabled(key: &str) -> bool {
    std::env::var(key).as_deref() == Ok("true")
}

pub fn overview_enabled() -> bool {
    enabled("OTERYN_ACCOUNT_OVERVIEW_ENABLED")
}

pub fn sudo_enabled() -> bool {
    enabled("OTERYN_ACCOUNT_CREDENTIALS")
}

pub fn export_action() -> Option<&'static str> {
    (crate::export::ExportConfig::configured().enabled && sudo_enabled())
        .then_some("account/privacy/export?start=true")
}

pub fn game_closure_enabled() -> bool {
    enabled("PORTAL_ACCOUNT_CLOSURE_ENABLED")
}

pub const SANCTION_CONFIRMATION_PATH: &str = "/admin/console/sanctions/confirm";

pub fn sanction_review_path(
    path: &str,
    lang: &str,
    id: Option<uuid::Uuid>,
    before: Option<uuid::Uuid>,
) -> String {
    let mut path = format!("{path}?lang={lang}");
    if let Some(id) = id {
        path.push_str(&format!("&id={id}"));
    }
    if let Some(before) = before {
        path.push_str(&format!("&before={before}"));
    }
    path
}

pub fn closure_enabled() -> bool {
    game_closure_enabled()
        && crate::termination::Config::from_env().is_ok_and(|config| config.enabled)
        && closure_intake_prerequisites(|key| std::env::var(key).ok())
}

pub(crate) fn closure_intake_prerequisites(get: impl Fn(&str) -> Option<String>) -> bool {
    // The request revokes every web session and returns to password login.
    // The closure ingress uses the LCFA publisher's default limits.
    get("OTERYN_ACCOUNT_LOGIN").as_deref() == Some("true")
        && get("OTERYN_LCFA_ENABLED").as_deref() == Some("true")
        && matches!(
            get("OTERYN_ENV").as_deref(),
            Some("testing" | "preprod" | "production")
        )
        && get("OTERYN_LCFA_SOURCE_AUTHORITY")
            .is_some_and(|authority| crate::termination::game_closure::valid_authority(&authority))
}

pub fn mfa_enabled() -> bool {
    enabled("OTERYN_ACCOUNT_MFA") && enabled("OTERYN_ACCOUNT_LOGIN")
}

fn email_change_enabled() -> bool {
    crate::email_change::readiness::configured_web_origin(|key| std::env::var(key).ok()).is_some()
}

pub fn device_sections() -> (bool, bool, bool) {
    (
        enabled("OTERYN_ACCOUNT_SESSIONS"),
        mfa_enabled(),
        sudo_enabled(),
    )
}

fn action_sections(registry: &mut Registry, pending_closure: bool) {
    let (sessions, browsers, game) = device_sections();
    for (enabled, section, label, path) in [
        (
            sessions || browsers || game,
            "account-devices",
            "shell-account-devices",
            "account/devices",
        ),
        (
            sudo_enabled(),
            "account-security",
            "shell-account-security",
            "password/change",
        ),
        (mfa_enabled(), "account-mfa", "shell-account-mfa", "mfa"),
        (
            mfa_enabled(),
            "account-remembered-devices",
            "shell-account-remembered-devices",
            "mfa#remembered-devices",
        ),
        (
            email_change_enabled(),
            "account-email-change",
            "shell-account-email-change",
            "account/security/email",
        ),
        (
            enabled("OTERYN_ACCOUNT_PASSKEYS"),
            "account-passkeys",
            "shell-account-passkeys",
            "account/passkeys/manage",
        ),
        (
            enabled("OTERYN_ACCOUNT_SESSIONS"),
            "account-sessions",
            "shell-account-sessions",
            "account/sessions",
        ),
        (
            enabled("OTERYN_ACCOUNT_PRIVACY_ENABLED"),
            "account-privacy",
            "shell-account-privacy",
            "account/privacy",
        ),
        (
            pending_closure || closure_enabled(),
            "account-closure",
            if pending_closure {
                "shell-account-closure-pending"
            } else {
                "shell-account-closure"
            },
            "account/privacy/delete",
        ),
    ] {
        registry.section(enabled, section, label, path, Group::Account, false);
    }
    if let Some(path) = export_action() {
        registry.section(
            true,
            "account-export",
            "shell-account-export-start",
            path,
            Group::Account,
            false,
        );
    }
}

fn native_devices(registry: &mut Registry) {
    registry.section(
        sudo_enabled(),
        "account-native-devices",
        "shell-account-native-devices",
        "account/security/native-devices",
        Group::Account,
        false,
    );
}

pub fn register(registry: &mut Registry) {
    registry.section(
        overview_enabled(),
        "account-overview",
        "shell-account-overview",
        "/account",
        Group::Account,
        false,
    );
    action_sections(registry, false);
    registry.section(
        enabled("OTERYN_SECURITY_WIZARD_ENABLED"),
        "account-wizard",
        "shell-account-wizard",
        "account/security/wizard",
        Group::Account,
        false,
    );
    registry.section(
        enabled("OTERYN_ACCOUNT_RECOVERY_KEYS"),
        "account-recovery-key",
        "shell-account-recovery-key",
        "account/recovery-key",
        Group::Account,
        false,
    );
    registry.section(
        true,
        "account-notifications",
        "shell-account-notifications",
        "account/notifications",
        Group::Account,
        false,
    );
    registry.section(
        crate::consents::OptionalConfig::configured().enabled,
        "account-consents",
        "shell-account-consents",
        "account/consents",
        Group::Account,
        false,
    );
    registry.section(
        export_action().is_some(),
        "account-export-confirmation",
        "shell-account-export",
        "account/privacy/export",
        Group::Account,
        false,
    );
    native_devices(registry);
}

pub fn overview_actions(
    lang: &str,
    passkeys_eligible: bool,
    pending_closure: bool,
) -> Vec<NavLink> {
    let mut registry = Registry::default();
    action_sections(&mut registry, pending_closure);
    native_devices(&mut registry);
    registry
        .chrome(
            lang,
            "/account",
            Account::SignedIn {
                csrf: String::new(),
                passkeys_eligible,
            },
        )
        .entries
}

pub const GAME_ENFORCEMENT_CONFIRMATION: &str = "admin/moderation/enforcement/confirm";

#[derive(Clone, Copy, Debug, Default, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SudoReturn {
    #[default]
    Security,
    Export,
    Closure,
    Mfa,
    #[serde(rename = "native-devices")]
    NativeDevices,
    #[serde(rename = "roles")]
    StaffRoles,
    #[serde(skip)]
    StaffInvites(StaffInviteReturn),
    #[serde(skip)]
    StaffEnforcement,
    #[serde(rename = "sanction-reviews")]
    SanctionReviews,
}

#[derive(Clone, Copy, Debug, Default, serde::Deserialize)]
pub struct StaffInviteReturn {
    pub approval: Option<uuid::Uuid>,
    pub before: Option<uuid::Uuid>,
}

impl StaffInviteReturn {
    fn filters(self) -> String {
        let mut query = String::new();
        if let Some(approval) = self.approval {
            query.push_str(&format!("&approval={approval}"));
        }
        if let Some(before) = self.before {
            query.push_str(&format!("&before={before}"));
        }
        query
    }
}

impl SudoReturn {
    pub fn path(self, lang: &str) -> String {
        let path = match self {
            Self::Security => "account/security",
            Self::Export => "account/privacy/export",
            Self::Closure => "account/privacy/delete",
            Self::Mfa => "mfa",
            Self::NativeDevices => "account/security/native-devices",
            Self::StaffRoles => return "/admin/roles".into(),
            Self::StaffInvites(invites) => {
                return format!("/admin/staff-invites?lang={lang}{}", invites.filters());
            }
            Self::StaffEnforcement => return "/admin/moderation/enforcement/create".into(),
            Self::SanctionReviews => return format!("/admin/console/sanctions?lang={lang}"),
        };
        format!("/{lang}/{path}")
    }

    pub fn query(self) -> &'static str {
        match self {
            Self::Security => "",
            Self::Export => "?return_to=export",
            Self::Closure => "?return_to=closure",
            Self::Mfa => "?return_to=mfa",
            Self::NativeDevices => "?return_to=native-devices",
            Self::StaffRoles => "?return_to=roles",
            Self::StaffInvites(_) => "?return_to=staff-invites",
            Self::StaffEnforcement => "",
            Self::SanctionReviews => "?return_to=sanction-reviews",
        }
    }

    pub fn sudo_path(self, lang: &str) -> String {
        match self {
            Self::StaffRoles => format!("/{lang}/admin/roles/confirm"),
            Self::StaffInvites(invites) => {
                format!(
                    "/{lang}/admin/roles/confirm{}{}",
                    self.query(),
                    invites.filters()
                )
            }
            Self::StaffEnforcement => format!("/{lang}/{GAME_ENFORCEMENT_CONFIRMATION}"),
            _ => format!("/{lang}/account/sudo{}", self.query()),
        }
    }
}

pub fn profile_enabled() -> bool {
    std::env::var("OTERYN_ACCOUNT_LOGIN").as_deref() == Ok("true")
}

pub fn register_identity_panel(registry: &mut oteryn_ui::panels::Registry) {
    use oteryn_ui::panels::{Entry, Panel, Permission};
    for (enabled, route, label) in [
        (
            profile_enabled(),
            "account/profile",
            "panel-identity-profile",
        ),
        (
            profile_enabled() && std::env::var("OTERYN_ACCOUNT_MFA").as_deref() == Ok("true"),
            "mfa",
            "panel-identity-mfa",
        ),
    ] {
        registry.register(
            enabled,
            Entry {
                panel: Panel::Player,
                route,
                label,
                permission: Permission::AccountOwner,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closure_intake_requires_login_and_a_qualified_portfolio_publisher() {
        let settings = [
            ("OTERYN_ACCOUNT_LOGIN", "true"),
            ("OTERYN_LCFA_ENABLED", "true"),
            ("OTERYN_ENV", "testing"),
            ("OTERYN_LCFA_SOURCE_AUTHORITY", "oteryn:portfolio"),
        ];
        let qualified = |override_setting| {
            closure_intake_prerequisites(|key| {
                let (name, value) = settings.iter().copied().find(|(name, _)| *name == key)?;
                Some(
                    match override_setting {
                        Some((changed, value)) if changed == name => value,
                        _ => value,
                    }
                    .to_owned(),
                )
            })
        };
        assert!(qualified(None));
        for setting in [
            ("OTERYN_ACCOUNT_LOGIN", "false"),
            ("OTERYN_LCFA_ENABLED", "false"),
            ("OTERYN_ENV", "local"),
            ("OTERYN_LCFA_SOURCE_AUTHORITY", "invalid authority"),
        ] {
            assert!(!qualified(Some(setting)), "{setting:?}");
        }
    }

    #[test]
    fn closure_link_follows_intake_gate_in_both_locales() -> Result<(), Box<dyn std::error::Error>>
    {
        const CASE: &str = "OTERYN_TEST_CLOSURE_LINK_STATE";
        if let Ok(enabled) = std::env::var(CASE) {
            let mut registry = Registry::default();
            register(&mut registry);
            for locale in ["en", "pl"] {
                let path = format!("/{locale}/account/privacy/delete");
                let chrome = registry.chrome(
                    locale,
                    &path,
                    Account::SignedIn {
                        csrf: String::new(),
                        passkeys_eligible: false,
                    },
                );
                let closure = chrome
                    .entries
                    .iter()
                    .find(|link| link.section == "account-closure");
                assert_eq!(closure.is_some(), enabled == "true", "{locale}");
                if let Some(closure) = closure {
                    assert_eq!(closure.url, path);
                    assert!(!closure.label.is_empty());
                }
                assert!(
                    chrome
                        .entries
                        .iter()
                        .any(|link| link.section == "account-notifications")
                );
            }
        } else {
            for enabled in ["false", "true"] {
                let status = std::process::Command::new(std::env::current_exe()?)
                    .args([
                        "--exact",
                        "navigation::tests::closure_link_follows_intake_gate_in_both_locales",
                    ])
                    .env(CASE, enabled)
                    .env("PORTAL_ACCOUNT_CLOSURE_ENABLED", enabled)
                    .env("PORTAL_ACCOUNT_TERMINATION_ENABLED", "true")
                    .env("PORTAL_ACCOUNT_TERMINATION_GRACE_DAYS", "14")
                    .env("OTERYN_ACCOUNT_LOGIN", "true")
                    .env("OTERYN_LCFA_ENABLED", "true")
                    .env("OTERYN_ENV", "testing")
                    .env("OTERYN_LCFA_SOURCE_AUTHORITY", "oteryn:portfolio")
                    .status()?;
                assert!(status.success(), "closure flag {enabled}");
            }
        }
        Ok(())
    }

    #[test]
    fn sudo_return_targets_are_localized() {
        assert_eq!(SudoReturn::default().path("pl"), "/pl/account/security");
        assert_eq!(SudoReturn::Export.path("en"), "/en/account/privacy/export");
        assert_eq!(SudoReturn::Closure.path("pl"), "/pl/account/privacy/delete");
    }

    #[test]
    fn sudo_return_targets_accept_only_named_actions() -> Result<(), serde::de::value::Error> {
        use serde::Deserialize;
        use serde::de::value::{Error, StrDeserializer};
        let parse = |value| SudoReturn::deserialize(StrDeserializer::<Error>::new(value));
        assert!(matches!(parse("export"), Ok(SudoReturn::Export)));
        assert!(matches!(parse("closure"), Ok(SudoReturn::Closure)));
        let mfa = parse("mfa")?;
        for lang in ["en", "pl"] {
            assert_eq!(mfa.path(lang), format!("/{lang}/mfa"));
            assert_eq!(
                mfa.sudo_path(lang),
                format!("/{lang}/account/sudo?return_to=mfa")
            );
        }
        for value in [
            "",
            "unknown",
            "staffgameenforcement",
            "/account",
            "/pl/mfa",
            "//example.invalid",
            "https://example.invalid",
        ] {
            assert!(parse(value).is_err());
        }
        Ok(())
    }
}
