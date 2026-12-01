//! Shared, certificate-validating SMTP transport configuration for every sender.
use lettre::{AsyncSmtpTransport, Tokio1Executor, transport::smtp::authentication::Credentials};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TlsMode {
    StartTls,
    Implicit,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransportConfig {
    pub mode: TlsMode,
    pub port: u16,
}
impl TransportConfig {
    pub fn parse(mode: Option<&str>, port: Option<&str>) -> Result<Self, &'static str> {
        let mode = match mode.unwrap_or("starttls") {
            "starttls" => TlsMode::StartTls,
            "implicit" => TlsMode::Implicit,
            _ => return Err("invalid SMTP TLS mode"),
        };
        let port = match port {
            Some(value) => value
                .parse::<u16>()
                .ok()
                .filter(|v| *v != 0)
                .ok_or("invalid SMTP port")?,
            None => {
                if mode == TlsMode::StartTls {
                    587
                } else {
                    465
                }
            }
        };
        Ok(Self { mode, port })
    }
    pub fn from_env() -> Result<Self, &'static str> {
        fn optional(key: &str) -> Result<Option<String>, &'static str> {
            match std::env::var(key) {
                Ok(value) => Ok(Some(value)),
                Err(std::env::VarError::NotPresent) => Ok(None),
                Err(_) => Err("invalid SMTP configuration encoding"),
            }
        }
        Self::parse(
            optional("OTERYN_SMTP_TLS_MODE")?.as_deref(),
            optional("OTERYN_SMTP_PORT")?.as_deref(),
        )
    }
    pub fn transport(
        self,
        host: &str,
        credentials: Credentials,
    ) -> Result<AsyncSmtpTransport<Tokio1Executor>, lettre::transport::smtp::Error> {
        let builder = match self.mode {
            TlsMode::StartTls => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(host)?,
            TlsMode::Implicit => AsyncSmtpTransport::<Tokio1Executor>::relay(host)?,
        };
        Ok(builder.port(self.port).credentials(credentials).build())
    }
}
pub fn transport(
    host: &str,
    username: String,
    password: String,
) -> crate::Result<AsyncSmtpTransport<Tokio1Executor>> {
    Ok(TransportConfig::from_env()?.transport(host, Credentials::new(username, password))?)
}
/// Shared prerequisites for registration and password-reset mail. The worker
/// also starts the security sender whenever an SMTP host is configured.
pub struct AccountMail {
    pub transport: AsyncSmtpTransport<Tokio1Executor>,
    pub from: lettre::message::Mailbox,
    pub origin: String,
}

impl std::fmt::Debug for AccountMail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AccountMail([redacted])")
    }
}

impl AccountMail {
    pub fn configured() -> crate::Result<Self> {
        let origin = std::env::var("OTERYN_PUBLIC_ORIGIN")?;
        let uri: http::Uri = origin.parse()?;
        if uri.scheme_str() != Some("https")
            || uri
                .authority()
                .is_none_or(|authority| authority.as_str().contains('@'))
            || uri.path() != "/"
            || uri.query().is_some()
            || origin.contains('#')
        {
            return Err("account mail origin must be an HTTPS origin".into());
        }
        let _: lettre::message::Mailbox = std::env::var("OTERYN_SMTP_FROM")?.parse()?;
        Ok(Self {
            transport: transport(
                &std::env::var("OTERYN_SMTP_HOST")?,
                std::env::var("OTERYN_SMTP_USERNAME")?,
                std::env::var("OTERYN_SMTP_PASSWORD")?,
            )?,
            from: std::env::var("OTERYN_MAIL_FROM")?.parse()?,
            origin: origin.trim_end_matches('/').into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shared_tls_mode_and_port_are_explicit_and_validated() {
        assert_eq!(
            TransportConfig::parse(None, None),
            Ok(TransportConfig {
                mode: TlsMode::StartTls,
                port: 587
            })
        );
        assert_eq!(
            TransportConfig::parse(Some("implicit"), Some("2465")),
            Ok(TransportConfig {
                mode: TlsMode::Implicit,
                port: 2465
            })
        );
        for mode in ["plain", "", "tls"] {
            assert!(TransportConfig::parse(Some(mode), None).is_err());
        }
        for port in ["0", "65536", "bad"] {
            assert!(TransportConfig::parse(None, Some(port)).is_err());
        }
    }
}
