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
    /// Callers check [`valid_host`] first: lettre parses the TLS server name only at delivery.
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
    if username.is_empty() || password.is_empty() {
        return Err("SMTP username and password must be nonempty".into());
    }
    if !valid_host(host) {
        return Err("invalid SMTP host".into());
    }
    Ok(TransportConfig::from_env()?.transport(host, Credentials::new(username, password))?)
}

/// Reject hosts the TLS client cannot use as a server name, before any delivery.
pub fn valid_host(host: &str) -> bool {
    rustls_pki_types::ServerName::try_from(host).is_ok()
}

/// Parse a configured origin and serialize it as browsers do in the Origin header.
pub fn public_origin(value: &str) -> Option<String> {
    let uri: http::Uri = value.parse().ok()?;
    if !matches!(uri.scheme_str(), Some("http" | "https"))
        || uri.authority()?.as_str().contains('@')
        || uri.path() != "/"
        || uri.query().is_some()
        || value.contains(['#', '\\'])
    {
        return None;
    }
    Some(url::Url::parse(value).ok()?.origin().ascii_serialization())
}

/// Check a bare recipient with the same address parser used by SMTP delivery.
pub fn valid_recipient(email: &str) -> bool {
    email
        .parse::<lettre::message::Mailbox>()
        .is_ok_and(|mailbox| {
            mailbox.name.is_none() && AsRef::<str>::as_ref(&mailbox.email) == email
        })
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

/// Use the browser-serialized origin for comparison and link generation.
pub fn configured_public_origin() -> Option<String> {
    public_origin(&std::env::var("OTERYN_PUBLIC_ORIGIN").ok()?)
}

impl AccountMail {
    pub fn configured() -> crate::Result<Self> {
        Self::from_lookup(|key| std::env::var(key)).map_err(Into::into)
    }

    /// Address changes use the security sender when set, with the same
    /// origin, transport and credential checks as signup.
    pub fn configured_for_changes() -> crate::Result<Self> {
        Self::from_lookup(|key| {
            if key == "OTERYN_MAIL_FROM" {
                match std::env::var("OTERYN_SMTP_FROM") {
                    Err(std::env::VarError::NotPresent) => (),
                    value => return value,
                }
            }
            std::env::var(key)
        })
        .map_err(Into::into)
    }

    pub fn from_lookup(
        get: impl Fn(&str) -> Result<String, std::env::VarError>,
    ) -> Result<Self, &'static str> {
        let required = |key| {
            get(key)
                .ok()
                .filter(|value| !value.trim().is_empty())
                .ok_or("account mail configuration unavailable")
        };
        let optional = |key| match get(key) {
            Ok(value) => Ok(Some(value)),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(_) => Err("invalid SMTP configuration encoding"),
        };
        let origin = public_origin(&required("OTERYN_PUBLIC_ORIGIN")?)
            .filter(|origin| {
                origin.starts_with("https://")
                    && origin
                        .parse::<http::Uri>()
                        .is_ok_and(|uri| uri.port_u16() != Some(0))
            })
            .ok_or("account mail origin must be an HTTPS origin")?;
        let from: lettre::message::Mailbox = required("OTERYN_MAIL_FROM")?
            .parse()
            .map_err(|_| "invalid account mail sender")?;
        if let Some(override_sender) = optional("OTERYN_SMTP_FROM")? {
            override_sender
                .parse::<lettre::message::Mailbox>()
                .map_err(|_| "invalid security mail sender")?;
        }
        let transport = TransportConfig::parse(
            optional("OTERYN_SMTP_TLS_MODE")?.as_deref(),
            optional("OTERYN_SMTP_PORT")?.as_deref(),
        )?
        .transport(
            Some(required("OTERYN_SMTP_HOST")?)
                .filter(|host| valid_host(host))
                .ok_or("invalid account mail transport")?
                .as_str(),
            Credentials::new(
                required("OTERYN_SMTP_USERNAME")?,
                required("OTERYN_SMTP_PASSWORD")?,
            ),
        )
        .map_err(|_| "invalid account mail transport")?;
        Ok(Self {
            transport,
            from,
            origin,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_transport_rejects_malformed_hosts() {
        for host in ["https://smtp.example.test", "smtp example", ""] {
            let error = transport(host, "local".into(), "fixture".into())
                .err()
                .map(|error| error.to_string());
            assert_eq!(error.as_deref(), Some("invalid SMTP host"), "{host}");
        }
        for host in ["smtp.example.test", "localhost", "127.0.0.1"] {
            assert!(valid_host(host), "{host}");
        }
    }

    #[test]
    fn shared_transport_rejects_empty_credentials() {
        for (username, password) in [("", "fixture"), ("local", "")] {
            let error = transport("localhost", username.into(), password.into())
                .err()
                .map(|error| error.to_string());
            assert_eq!(
                error.as_deref(),
                Some("SMTP username and password must be nonempty")
            );
        }
    }

    #[test]
    fn configured_origin_matches_browser_serialization() {
        for (configured, expected) in [
            (
                "https://PORTAL.example.test:443/",
                "https://portal.example.test",
            ),
            ("http://localhost:3000/", "http://localhost:3000"),
        ] {
            assert_eq!(public_origin(configured).as_deref(), Some(expected));
        }
        for invalid in [
            "https://name@portal.example.test/",
            "https://portal.example.test/extra",
            "https://portal.example.test/?",
            "https://portal.example.test/#",
            "https://portal.example.test:99999",
            "javascript://portal.example.test/",
        ] {
            assert_eq!(public_origin(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn public_origin_matches_browser_serialization_and_rejects_non_origins() {
        for spelling in ["https://portal.example", "https://PORTAL.example:443/"] {
            assert_eq!(
                public_origin(spelling).as_deref(),
                Some("https://portal.example")
            );
        }
        assert_eq!(
            public_origin("https://portal.example:8443/").as_deref(),
            Some("https://portal.example:8443")
        );
        assert_eq!(
            public_origin("http://localhost:18080/").as_deref(),
            Some("http://localhost:18080")
        );
        for invalid in [
            "ftp://portal.example",
            "https://portal.example/path",
            "https://portal.example/?q",
            "https://portal.example/#",
            "https://user@portal.example",
            "https://portal.example//",
        ] {
            assert!(public_origin(invalid).is_none(), "{invalid}");
        }
    }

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
