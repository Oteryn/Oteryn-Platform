//! Public page navigation owned by this module.
use oteryn_ui::{Group, Registry};

/// Register sections using the existing process enable/mount decisions.
pub fn register(registry: &mut Registry) {
    registry.section(true, "start", "thais-nav-start", "start", Group::Play, true);
    registry.section(true, "faq", "shell-faq", "faq", Group::Community, true);
    registry.section(true, "news", "shell-news", "news", Group::Community, true);
    registry.section(
        true,
        "events",
        "shell-events",
        "events",
        Group::Community,
        false,
    );
    registry.section(
        true,
        "support",
        "shell-support",
        "support/report-a-bug",
        Group::Community,
        true,
    );
    registry.section(
        true,
        "privacy",
        "shell-privacy",
        "legal/privacy",
        Group::Account,
        true,
    );
    registry.section(
        true,
        "terms",
        "shell-terms",
        "legal/terms",
        Group::Account,
        true,
    );
    registry.section(
        true,
        "today",
        "thais-home-today",
        "today",
        Group::Community,
        false,
    );
    registry.section(
        true,
        "cookies",
        "thais-foot-legal",
        "legal/cookies",
        Group::Account,
        true,
    );
    registry.section(true, "rules", "shell-rules", "rules", Group::World, false);
    registry.section(
        true,
        "server",
        "shell-server",
        "server-information",
        Group::World,
        false,
    );
}

#[cfg(test)]
#[tokio::test]
async fn cookie_policy_is_a_localized_footer_link() -> crate::last_wait_tests::TestResult {
    let mut registry = Registry::default();
    register(&mut registry);
    for (lang, label) in [("pl", "Polityka plików cookie"), ("en", "Cookie policy")] {
        let chrome = registry.chrome(lang, "/", oteryn_ui::Account::Anonymous);
        let page = oteryn_ui::home(&chrome, &Default::default());
        let body = String::from_utf8(
            axum::body::to_bytes(page.into_body(), 200000)
                .await?
                .to_vec(),
        )?;
        assert!(body.contains(&format!(r#"<a href="/{lang}/legal/cookies">{label}</a>"#)));
    }
    Ok(())
}
