//! Shared configuration for the staff panel and its browser routes.
use axum::http::{HeaderMap, header, uri::Authority};

#[derive(Debug, Clone, Default)]
pub struct PanelConfig {
    pub admin_panel: bool,
    pub host: String,
}

#[derive(Debug, thiserror::Error)]
#[error("invalid admin host")]
pub struct InvalidHost;

impl PanelConfig {
    pub fn configured() -> Result<Self, InvalidHost> {
        Self::from_lookup(&|key| std::env::var(key).ok())
    }

    pub fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Result<Self, InvalidHost> {
        let admin_panel = lookup("OTERYN_ADMIN_PANEL").is_some_and(|value| value == "true");
        let host = lookup("OTERYN_ADMIN_HOST").unwrap_or_default();
        if admin_panel && (host.contains('@') || host.parse::<Authority>().is_err()) {
            return Err(InvalidHost);
        }
        Ok(Self { admin_panel, host })
    }

    pub fn matches_host(&self, headers: &HeaderMap) -> bool {
        let mut hosts = headers.get_all(header::HOST).iter();
        self.admin_panel
            && !self.host.is_empty()
            && hosts
                .next()
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.eq_ignore_ascii_case(&self.host))
            && hosts.next().is_none()
    }

    pub fn csrf_origin(&self) -> String {
        format!("https://{}", self.host.to_ascii_lowercase())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn panel_requires_enabled_flag_and_one_matching_host() -> Result<(), InvalidHost> {
        let panel = |flag: Option<&str>, host: Option<&str>| {
            PanelConfig::from_lookup(&|key| match key {
                "OTERYN_ADMIN_PANEL" => flag.map(str::to_owned),
                "OTERYN_ADMIN_HOST" => host.map(str::to_owned),
                _ => None,
            })
        };
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("STAFF.example.test"));
        assert!(!panel(None, Some("staff.example.test"))?.matches_host(&headers));
        let enabled = panel(Some("true"), Some("staff.example.test"))?;
        assert!(enabled.matches_host(&headers));
        headers.append(header::HOST, HeaderValue::from_static("staff.example.test"));
        assert!(!enabled.matches_host(&headers));
        assert!(panel(Some("true"), None).is_err());
        assert!(panel(Some("true"), Some("userinfo@staff.example.test")).is_err());
        Ok(())
    }
}
