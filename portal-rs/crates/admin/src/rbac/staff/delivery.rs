//! Mail setup shared by invitation issuance and the registration outbox worker.
use axum::http::Uri;
use lettre::{AsyncSmtpTransport, Tokio1Executor, message::Mailbox};

const SMTP_SETTINGS: [&str; 7] = [
    "OTERYN_SMTP_HOST",
    "OTERYN_SMTP_PORT",
    "OTERYN_SMTP_TLS_MODE",
    "OTERYN_SMTP_USERNAME",
    "OTERYN_SMTP_PASSWORD",
    "OTERYN_SMTP_FROM",
    "OTERYN_MAIL_FROM",
];

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("registration mail setting {0} is missing, empty or invalid UTF-8")]
    MissingSetting(&'static str),
    #[error("registration mail origin must be an HTTPS origin")]
    Origin,
    #[error("registration mail sender is invalid")]
    Sender,
    #[error("SMTP configuration invalid")]
    Smtp,
}

pub struct MailConfig {
    pub smtp: AsyncSmtpTransport<Tokio1Executor>,
    pub from: Mailbox,
    pub origin: String,
}

impl std::fmt::Debug for MailConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("MailConfig").finish_non_exhaustive()
    }
}

impl MailConfig {
    /// Any SMTP setting opts into mail setup. With no settings the worker
    /// leaves the mail consumers disabled.
    pub fn configured() -> bool {
        SMTP_SETTINGS
            .iter()
            .any(|setting| std::env::var_os(setting).is_some())
    }

    /// Build the same transport, sender and link origin that delivery will use.
    /// Transport construction validates the settings without connecting to SMTP.
    pub fn from_env() -> Result<Option<Self>, ConfigError> {
        if !Self::configured() {
            return Ok(None);
        }
        let origin = https_origin(required("OTERYN_PUBLIC_ORIGIN")?)?;
        let from = required("OTERYN_MAIL_FROM")?
            .parse()
            .map_err(|_| ConfigError::Sender)?;
        let smtp = oteryn_notify::smtp::transport(
            &required("OTERYN_SMTP_HOST")?,
            required("OTERYN_SMTP_USERNAME")?,
            required("OTERYN_SMTP_PASSWORD")?,
        )
        .map_err(|_| ConfigError::Smtp)?;
        Ok(Some(Self { smtp, from, origin }))
    }
}

fn required(setting: &'static str) -> Result<String, ConfigError> {
    std::env::var(setting)
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or(ConfigError::MissingSetting(setting))
}

fn https_origin(origin: String) -> Result<String, ConfigError> {
    let uri: Uri = origin.parse().map_err(|_| ConfigError::Origin)?;
    let authority = uri.authority().ok_or(ConfigError::Origin)?;
    if uri.scheme_str() != Some("https")
        || authority.as_str().contains('@')
        || authority.host().is_empty()
        || (authority.as_str() != authority.host()
            && authority.port_u16().is_none_or(|port| port == 0))
        || uri.path() != "/"
        || uri.query().is_some()
        || origin.contains('#')
    {
        return Err(ConfigError::Origin);
    }
    Ok(origin.trim_end_matches('/').into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invitation_mail_origin_requires_a_bare_https_origin() {
        for valid in [
            "https://portal.test",
            "https://portal.test:8443",
            "https://[::1]:8443",
        ] {
            assert_eq!(
                https_origin(format!("{valid}/")).ok().as_deref(),
                Some(valid)
            );
        }
        for invalid in [
            "http://portal.test",
            "https://",
            "https://portal.test/path",
            "https://portal.test/?query",
            "https://portal.test/#fragment",
            "https://name@portal.test",
            "https://portal.test:bad",
            "https://portal.test:0",
        ] {
            assert!(
                matches!(https_origin(invalid.into()), Err(ConfigError::Origin)),
                "{invalid}"
            );
        }
    }
}
