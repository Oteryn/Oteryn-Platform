//! Configuration for the compile-time isolated ENT-1 fixture ledger.

/// Generic entitlement fixture admission. Live adapters require separate enrollment.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EntitlementLedgerFlags {
    enabled: bool,
}

impl EntitlementLedgerFlags {
    /// Only an exact opt-in enables the fixture ledger.
    pub fn from_lookup(mut get: impl FnMut(&str) -> Option<String>) -> Self {
        Self {
            enabled: get("PRODUCTS_ENTITLEMENTS_GENERIC_LEDGER_ENABLED").as_deref() == Some("true"),
        }
    }

    /// Whether fixture issuance can accept new effects.
    pub fn enabled(self) -> bool {
        self.enabled
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_ledger_requires_exact_opt_in() {
        for value in [None, Some("false"), Some("TRUE"), Some(" true"), Some("")] {
            assert!(!EntitlementLedgerFlags::from_lookup(|_| value.map(str::to_owned)).enabled());
        }
        assert!(EntitlementLedgerFlags::from_lookup(|_| Some("true".into())).enabled());
        assert!(!EntitlementLedgerFlags::default().enabled());
    }
}
