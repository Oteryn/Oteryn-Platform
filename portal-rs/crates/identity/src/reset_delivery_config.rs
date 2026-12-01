use super::DeliveryKey;
use lettre::{
    AsyncSmtpTransport, Tokio1Executor, message::Mailbox,
    transport::smtp::authentication::Credentials,
};
use oteryn_notify::smtp::TransportConfig;
use std::env::VarError;

pub struct DeliveryConfig {
    pub key: DeliveryKey,
    pub smtp: AsyncSmtpTransport<Tokio1Executor>,
    pub from: Mailbox,
    pub origin: String,
}

impl std::fmt::Debug for DeliveryConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DeliveryConfig([redacted])")
    }
}

impl DeliveryConfig {
    pub fn configured() -> Result<Option<Self>, &'static str> {
        Self::from_lookup(|key| std::env::var(key))
    }

    /// The reset browser needs the same origin even when email cannot be sent.
    pub fn configured_origin() -> Result<String, &'static str> {
        Self::origin_from_lookup(&|key| std::env::var(key))
    }

    fn origin_from_lookup(
        get: &impl Fn(&str) -> Result<String, VarError>,
    ) -> Result<String, &'static str> {
        let origin = get("OTERYN_PUBLIC_ORIGIN")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .ok_or("reset delivery configuration unavailable")?;
        let uri: axum::http::Uri = origin.parse().map_err(|_| "invalid reset origin")?;
        if uri.scheme_str() != Some("https")
            || uri
                .authority()
                .is_none_or(|authority| authority.as_str().contains('@'))
            || uri.path() != "/"
            || uri.query().is_some()
            || origin.contains('#')
        {
            return Err("reset origin must be an HTTPS origin");
        }
        Ok(origin.trim_end_matches('/').to_owned())
    }

    pub(super) fn key_from_lookup(
        get: &impl Fn(&str) -> Result<String, VarError>,
    ) -> Result<Option<DeliveryKey>, &'static str> {
        if get("OTERYN_ACCOUNT_PASSWORD_RESET").as_deref() != Ok("true") {
            return Ok(None);
        }
        get("OTERYN_RESET_DELIVERY_KEY")
            .ok()
            .and_then(|key| DeliveryKey::parse(&key))
            .map(Some)
            .ok_or("invalid reset delivery key")
    }

    fn from_lookup(
        get: impl Fn(&str) -> Result<String, VarError>,
    ) -> Result<Option<Self>, &'static str> {
        let Some(key) = Self::key_from_lookup(&get)? else {
            return Ok(None);
        };
        let required = |key| {
            get(key)
                .ok()
                .filter(|value| !value.trim().is_empty())
                .ok_or("reset delivery configuration unavailable")
        };
        let optional = |key| match get(key) {
            Ok(value) => Ok(Some(value)),
            Err(VarError::NotPresent) => Ok(None),
            Err(_) => Err("invalid SMTP configuration encoding"),
        };
        let origin = Self::origin_from_lookup(&get)?;
        let smtp = TransportConfig::parse(
            optional("OTERYN_SMTP_TLS_MODE")?.as_deref(),
            optional("OTERYN_SMTP_PORT")?.as_deref(),
        )?
        .transport(
            &required("OTERYN_SMTP_HOST")?,
            Credentials::new(
                required("OTERYN_SMTP_USERNAME")?,
                required("OTERYN_SMTP_PASSWORD")?,
            ),
        )
        .map_err(|_| "invalid reset SMTP transport")?;
        let from = required("OTERYN_MAIL_FROM")?
            .parse()
            .map_err(|_| "invalid reset sender")?;
        Ok(Some(Self {
            key,
            smtp,
            from,
            origin,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_delivery_requires_shared_browser_and_worker_configuration() {
        let valid = [
            ("OTERYN_ACCOUNT_PASSWORD_RESET", "true".to_owned()),
            ("OTERYN_RESET_DELIVERY_KEY", "11".repeat(32)),
            (
                "OTERYN_PUBLIC_ORIGIN",
                "https://portal.example.test/".to_owned(),
            ),
            ("OTERYN_SMTP_HOST", "smtp.example.test".to_owned()),
            ("OTERYN_SMTP_USERNAME", "fixture".to_owned()),
            ("OTERYN_SMTP_PASSWORD", "fixture".to_owned()),
            ("OTERYN_MAIL_FROM", "fixture@example.test".to_owned()),
        ];
        let configured = |override_value: Option<(&str, Option<&str>)>| {
            DeliveryConfig::from_lookup(|key| {
                if let Some((setting, value)) = override_value
                    && key == setting
                {
                    return value.map(str::to_owned).ok_or(VarError::NotPresent);
                }
                valid
                    .iter()
                    .find(|(setting, _)| key == *setting)
                    .map(|(_, value)| value.clone())
                    .ok_or(VarError::NotPresent)
            })
        };
        assert!(
            matches!(configured(None), Ok(Some(config)) if config.origin == "https://portal.example.test")
        );
        assert!(matches!(
            configured(Some(("OTERYN_ACCOUNT_PASSWORD_RESET", None))),
            Ok(None)
        ));
        for setting in [
            "OTERYN_SMTP_HOST",
            "OTERYN_SMTP_USERNAME",
            "OTERYN_SMTP_PASSWORD",
            "OTERYN_MAIL_FROM",
        ] {
            assert!(configured(Some((setting, None))).is_err());
            assert!(configured(Some((setting, Some("")))).is_err());
        }
        assert!(
            configured(Some((
                "OTERYN_PUBLIC_ORIGIN",
                Some("https://user@portal.example.test")
            )))
            .is_err()
        );
        assert!(configured(Some(("OTERYN_SMTP_TLS_MODE", Some("plain")))).is_err());
    }
}
