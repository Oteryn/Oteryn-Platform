//! Public page navigation owned by this module.
use oteryn_ui::{Group, Registry};

/// Register sections using the existing process enable/mount decisions.
pub fn register(registry: &mut Registry, sandbox_checkout: bool) {
    let on = |key| std::env::var(key).as_deref() == Ok("true");
    registry.section(
        on("PANEL_PREMIUM_PAYMENTS"),
        "premium",
        "shell-premium",
        "panel/premium",
        Group::Account,
        false,
    );
    registry.section(
        on("PANEL_PREMIUM_PAYMENTS"),
        "payments",
        "shell-payments",
        "panel/payments",
        Group::Account,
        false,
    );
    registry.section(
        sandbox_checkout,
        "sandbox-coin-checkout",
        "shell-sandbox-coin-checkout",
        "panel/payments/coin-checkout",
        Group::Account,
        false,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_navigation_requires_a_mounted_sandbox() {
        for lang in ["pl", "en"] {
            for enabled in [false, true] {
                let mut registry = Registry::default();
                register(&mut registry, enabled);
                let chrome = registry.chrome(lang, "/", oteryn_ui::Account::Anonymous);
                assert_eq!(chrome.link("sandbox-coin-checkout").is_some(), enabled);
            }
        }
    }
}
