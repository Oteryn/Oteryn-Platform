//! Authentication configuration schema. Locator-to-node metadata is not a purpose binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    Map,
    Single,
}
pub const RECOVERY_LOCATOR_IDENTITIES: &str = "GAME_AUTH_NATIVE_RECOVERY_LOCATOR_IDENTITIES";

/// The locator route and every SAN registry use the same deployment policy.
pub fn recovery_locator_enabled<T: AsRef<str>>(lookup: impl Fn(&str) -> Option<T>) -> bool {
    lookup("PORTAL_NATIVE_PROTOCOL3_ENABLED")
        .as_ref()
        .map(AsRef::as_ref)
        == Some("true")
        && lookup("PORTAL_NATIVE_RECOVERY_ENABLED")
            .as_ref()
            .map(AsRef::as_ref)
            == Some("true")
        && matches!(
            lookup("OTERYN_ENV").as_ref().map(AsRef::as_ref),
            Some("testing" | "preprod")
        )
}

/// The purpose binding applies only while the locator can be served.
pub fn active_shape(key: &str, locator_enabled: bool) -> Option<Shape> {
    if key == RECOVERY_LOCATOR_IDENTITIES && !locator_enabled {
        return None;
    }
    shape(key)
}

/// Add new authentication settings here when wiring a purpose. Do not register
/// metadata maps merely because their names end in `_IDENTITIES`.
pub fn shape(key: &str) -> Option<Shape> {
    match key {
        "GAME_AUTH_CHARACTER_BOOTSTRAP_INTENT_MTLS_CLIENT_IDENTITY" => Some(Shape::Single),
        "GAME_AUTH_NATIVE_EVIDENCE_IDENTITIES" => Some(Shape::Map),
        "GAME_AUTH_NATIVE_EVIDENCE_MTLS_CLIENT_IDENTITY" => Some(Shape::Single),
        RECOVERY_LOCATOR_IDENTITIES => Some(Shape::Map),
        "GAME_AUTH_NATIVE_RUNTIME_STATUS_IDENTITIES" => Some(Shape::Map),
        "GAME_AUTH_NATIVE_SCOPE_ASSIGNMENT_IDENTITIES" => Some(Shape::Map),
        "OTERYN_ADMIN_ANALYTICS_PEER_SAN" => Some(Shape::Single),
        "OTERYN_GATEWAY_SAN" => Some(Shape::Single),
        "PORTAL_CHARACTER_COMMAND_IDENTITIES" => Some(Shape::Map),
        "PORTAL_CHARACTER_SERVICES_IDENTITY" => Some(Shape::Single),
        "PORTAL_GAME_COINS_IDENTITIES" => Some(Shape::Map),
        "PORTAL_GAME_ENFORCEMENT_READER_IDENTITY" => Some(Shape::Single),
        "PORTAL_GAME_ENFORCEMENT_RESULTS_IDENTITY" => Some(Shape::Single),
        "PORTAL_GAME_RESTORE_NOTICE_IDENTITY" => Some(Shape::Single),
        "PORTAL_LCFA_INTERNAL_IDENTITY" => Some(Shape::Single),
        "PORTAL_LOYALTY_STREAM_IDENTITY" => Some(Shape::Single),
        "PORTAL_PLAYERDATA_JOURNAL_ITEMS_SAN" => Some(Shape::Single),
        "PORTAL_PLAYERDATA_JOURNAL_PROGRESS_SAN" => Some(Shape::Single),
        "PORTAL_PLAYERDATA_JOURNAL_SESSIONS_SAN" => Some(Shape::Single),
        "PORTAL_PUBLIC_PROJECTIONS_SAN" => Some(Shape::Single),
        "PORTAL_SANCTION_EXPORT_IDENTITY" => Some(Shape::Single),
        "PORTAL_SECURITY_REVOCATION_EXPORT_IDENTITY" => Some(Shape::Single),
        "PRODUCTS_ENTITLEMENTS_LOYALTY_SNAPSHOT_MTLS_CLIENT_IDENTITY" => Some(Shape::Single),
        "PRODUCTS_ENTITLEMENTS_LOYALTY_STREAM_MTLS_CLIENT_IDENTITY" => Some(Shape::Single),
        "PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_MTLS_CLIENT_IDENTITY" => Some(Shape::Single),
        "PRODUCTS_ENTITLEMENTS_PROFILE_B_AUTHORITY_MTLS_CLIENT_IDENTITY" => Some(Shape::Single),
        "PRODUCTS_ENTITLEMENTS_PROFILE_B_CHANGES_MTLS_CLIENT_IDENTITY" => Some(Shape::Single),
        "PRODUCTS_ENTITLEMENTS_STORE_MTLS_CLIENT_IDENTITY" => Some(Shape::Single),
        _ => None,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn locator_node_metadata_is_not_an_authentication_purpose() {
        assert_eq!(
            shape("GAME_AUTH_NATIVE_RECOVERY_LOCATOR_IDENTITIES"),
            Some(Shape::Map)
        );
        assert_eq!(shape("PORTAL_NATIVE_RECOVERY_LOCATOR_IDENTITIES"), None);
    }

    #[test]
    fn locator_binding_requires_both_flags_and_a_qualified_environment() {
        for env in ["testing", "preprod", "production"] {
            for (protocol, recovery) in [("true", "false"), ("false", "true"), ("true", "true")] {
                let enabled = recovery_locator_enabled(|key| match key {
                    "PORTAL_NATIVE_PROTOCOL3_ENABLED" => Some(protocol),
                    "PORTAL_NATIVE_RECOVERY_ENABLED" => Some(recovery),
                    "OTERYN_ENV" => Some(env),
                    _ => None,
                });
                assert_eq!(
                    enabled,
                    env != "production" && protocol == "true" && recovery == "true"
                );
                assert_eq!(
                    active_shape(RECOVERY_LOCATOR_IDENTITIES, enabled),
                    enabled.then_some(Shape::Map)
                );
                assert_eq!(
                    active_shape("GAME_AUTH_NATIVE_RUNTIME_STATUS_IDENTITIES", enabled),
                    Some(Shape::Map)
                );
            }
        }
    }
}
