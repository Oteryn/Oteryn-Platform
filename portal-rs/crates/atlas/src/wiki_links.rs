use uuid::Uuid;

/// Atlas reads the legacy world pointer. Only a Wiki using that same authority
/// can resolve the entities Atlas has already verified as public.
#[derive(Clone, Copy, Debug, Default)]
pub struct WikiLinks(bool);

impl WikiLinks {
    pub fn new(entities_enabled: bool, native_catalog: bool) -> Self {
        Self(entities_enabled && !native_catalog)
    }

    pub(crate) fn configured() -> Self {
        Self::new(
            std::env::var("PORTAL_WIKI_ENTITIES_ENABLED").as_deref() == Ok("true"),
            oteryn_world::catalog::publication_enabled(),
        )
    }

    pub(crate) fn href(self, lang: &str, kind: &str, key: &str, version: Uuid) -> Option<String> {
        // Browsers normalize dot segments, even when the dots are percent-encoded.
        if !self.0
            || !matches!(lang, "pl" | "en")
            || matches!(key, "" | "." | "..")
            || key.len() > 512
            || key.chars().any(char::is_control)
        {
            return None;
        }
        let key = crate::delivery::encode(key);
        Some(format!("/{lang}/wiki/{kind}/{key}?publication={version}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wiki_entity_href_encodes_keys_and_rejects_unroutable_segments() {
        let links = WikiLinks::new(true, false);
        let version = Uuid::nil();
        assert_eq!(
            links.href("pl", "npcs", "npc:Zażółć/#?", version),
            Some(format!(
                "/pl/wiki/npcs/npc%3AZa%C5%BC%C3%B3%C5%82%C4%87%2F%23%3F?publication={version}"
            ))
        );
        for key in ["", ".", "..", "hidden\nkey"] {
            assert!(links.href("en", "npcs", key, version).is_none());
        }
        assert!(links.href("fr", "npcs", "guide", version).is_none());
    }
}
