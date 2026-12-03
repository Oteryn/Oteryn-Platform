//! Authentication configuration schema. Locator-to-node metadata is not a purpose binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    Map,
    Single,
}
pub const LOCATOR_IDENTITIES: &str = "GAME_AUTH_NATIVE_RECOVERY_LOCATOR_IDENTITIES";
/// Default-off protocol 3 switch on the issuer (§19.1).
pub const PROTOCOL3_ENABLED: &str = "PORTAL_NATIVE_PROTOCOL3_ENABLED";
/// Default-off handle issuance and recovery services.
pub const RECOVERY_ENABLED: &str = "PORTAL_NATIVE_RECOVERY_ENABLED";

pub fn locator_enabled<T: AsRef<str>>(lookup: impl Fn(&str) -> Option<T>) -> bool {
    matches!(
        lookup("OTERYN_ENV").as_ref().map(AsRef::as_ref),
        Some("testing" | "preprod")
    ) && lookup(PROTOCOL3_ENABLED).as_ref().map(AsRef::as_ref) == Some("true")
        && lookup(RECOVERY_ENABLED).as_ref().map(AsRef::as_ref) == Some("true")
}

/// Add new authentication settings here when wiring a purpose. Do not register
/// metadata maps merely because their names end in `_IDENTITIES`.
pub fn shape(key: &str, locator_enabled: bool) -> Option<Shape> {
    if key == LOCATOR_IDENTITIES && !locator_enabled {
        return None;
    }
    SETTINGS
        .iter()
        .find_map(|(name, shape)| (*name == key).then_some(*shape))
}

pub fn keys() -> impl Iterator<Item = &'static str> {
    SETTINGS.iter().map(|(key, _)| *key)
}

const SETTINGS: &[(&str, Shape)] = &[
    (
        "GAME_AUTH_CHARACTER_BOOTSTRAP_INTENT_MTLS_CLIENT_IDENTITY",
        Shape::Single,
    ),
    ("GAME_AUTH_NATIVE_EVIDENCE_IDENTITIES", Shape::Map),
    (
        "GAME_AUTH_NATIVE_EVIDENCE_MTLS_CLIENT_IDENTITY",
        Shape::Single,
    ),
    (LOCATOR_IDENTITIES, Shape::Map),
    ("GAME_AUTH_NATIVE_RUNTIME_STATUS_IDENTITIES", Shape::Map),
    ("GAME_AUTH_NATIVE_SCOPE_ASSIGNMENT_IDENTITIES", Shape::Map),
    ("OTERYN_ADMIN_ANALYTICS_PEER_SAN", Shape::Single),
    ("OTERYN_GATEWAY_SAN", Shape::Single),
    ("PORTAL_CHARACTER_COMMAND_IDENTITIES", Shape::Map),
    ("PORTAL_CHARACTER_SERVICES_IDENTITY", Shape::Single),
    ("PORTAL_GAME_COINS_IDENTITIES", Shape::Map),
    ("PORTAL_GAME_ENFORCEMENT_READER_IDENTITY", Shape::Single),
    ("PORTAL_GAME_ENFORCEMENT_RESULTS_IDENTITY", Shape::Single),
    ("PORTAL_GAME_RESTORE_NOTICE_IDENTITY", Shape::Single),
    ("PORTAL_LCFA_INTERNAL_IDENTITY", Shape::Single),
    ("PORTAL_LOYALTY_STREAM_IDENTITY", Shape::Single),
    ("PORTAL_PLAYERDATA_JOURNAL_ITEMS_SAN", Shape::Single),
    ("PORTAL_PLAYERDATA_JOURNAL_PROGRESS_SAN", Shape::Single),
    ("PORTAL_PLAYERDATA_JOURNAL_SESSIONS_SAN", Shape::Single),
    ("PORTAL_PUBLIC_PROJECTIONS_SAN", Shape::Single),
    ("PORTAL_SANCTION_EXPORT_IDENTITY", Shape::Single),
    ("PORTAL_SECURITY_REVOCATION_EXPORT_IDENTITY", Shape::Single),
    (
        "PRODUCTS_ENTITLEMENTS_LOYALTY_SNAPSHOT_MTLS_CLIENT_IDENTITY",
        Shape::Single,
    ),
    (
        "PRODUCTS_ENTITLEMENTS_LOYALTY_STREAM_MTLS_CLIENT_IDENTITY",
        Shape::Single,
    ),
    (
        "PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_MTLS_CLIENT_IDENTITY",
        Shape::Single,
    ),
    (
        "PRODUCTS_ENTITLEMENTS_PROFILE_B_AUTHORITY_MTLS_CLIENT_IDENTITY",
        Shape::Single,
    ),
    (
        "PRODUCTS_ENTITLEMENTS_PROFILE_B_CHANGES_MTLS_CLIENT_IDENTITY",
        Shape::Single,
    ),
    (
        "PRODUCTS_ENTITLEMENTS_STORE_MTLS_CLIENT_IDENTITY",
        Shape::Single,
    ),
];
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn locator_node_metadata_is_not_an_authentication_purpose() {
        assert_eq!(shape(LOCATOR_IDENTITIES, true), Some(Shape::Map));
        assert_eq!(
            shape("PORTAL_NATIVE_RECOVERY_LOCATOR_IDENTITIES", true),
            None
        );
    }
}
