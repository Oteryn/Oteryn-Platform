//! Shared configuration, errors and identifiers for the Oteryn portal.

use std::net::SocketAddr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;
pub mod secret_file;

/// World reads require at least one flag and every supplied flag must enable reads.
pub fn world_enabled_from(lookup: &dyn Fn(&str) -> Option<String>) -> bool {
    let primary = lookup("OTERYN_WORLD_ENABLED");
    let legacy = lookup("PORTAL_WORLD_ENABLED");
    (primary.is_some() || legacy.is_some())
        && primary.as_deref().is_none_or(|v| v == "true")
        && legacy.as_deref().is_none_or(|v| v == "1")
}

/// Daily puzzle routes and links require both the puzzle flag and World reads.
pub fn daily_puzzles_enabled_from(lookup: &dyn Fn(&str) -> Option<String>) -> bool {
    lookup("OTERYN_DAILY_PUZZLES_ENABLED").as_deref() == Some("true") && world_enabled_from(lookup)
}

/// Deployment environment. Features that touch the game or money stay off unless enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Environment {
    /// Local development.
    Local,
    /// Automated tests.
    Testing,
    /// Pre-production on `oteryn-vps-2`.
    Preprod,
    /// Production.
    Production,
}

impl Environment {
    /// Parses the canonical OTERYN_ENV spelling.
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw {
            "local" => Ok(Self::Local),
            "testing" => Ok(Self::Testing),
            "preprod" => Ok(Self::Preprod),
            "production" => Ok(Self::Production),
            other => Err(ConfigError::Invalid {
                key: "OTERYN_ENV",
                value: other.to_owned(),
            }),
        }
    }
}

/// Process configuration read from the environment. Secrets are never logged.
#[derive(Clone)]
pub struct Config {
    /// Environment the process runs in.
    pub environment: Environment,
    /// Public listener address.
    pub bind: SocketAddr,
    /// PostgreSQL connection string.
    database_url: String,
    /// Connection limit of the process's main pool; `None` keeps the default.
    pub database_max_connections: Option<u32>,
    /// Mark every page as a test server and keep it out of search indexes.
    pub test_server_notice: bool,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("environment", &self.environment)
            .field("bind", &self.bind)
            .field("database_url", &"<redacted>")
            .field("database_max_connections", &self.database_max_connections)
            .field("test_server_notice", &self.test_server_notice)
            .finish()
    }
}

/// Configuration errors.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// A required variable is missing.
    #[error("missing environment variable {0}")]
    Missing(&'static str),
    /// A variable has an invalid value.
    #[error("invalid value for {key}: {value}")]
    Invalid {
        /// Variable name.
        key: &'static str,
        /// Rejected value (never a secret).
        value: String,
    },
    /// Production never presents itself as a test server.
    #[error("OTERYN_TEST_SERVER_NOTICE=true is refused when OTERYN_ENV=production")]
    TestServerNoticeInProduction,
}

impl Config {
    /// Reads configuration through `lookup`, so tests do not touch the process environment.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let environment =
            Environment::parse(&lookup("OTERYN_ENV").unwrap_or_else(|| "local".to_owned()))?;
        let bind_raw = lookup("OTERYN_BIND").unwrap_or_else(|| "127.0.0.1:8080".to_owned());
        let bind = bind_raw.parse().map_err(|_| ConfigError::Invalid {
            key: "OTERYN_BIND",
            value: bind_raw.clone(),
        })?;
        let database_url =
            lookup("OTERYN_DATABASE_URL").ok_or(ConfigError::Missing("OTERYN_DATABASE_URL"))?;
        let database_max_connections = lookup("OTERYN_DATABASE_MAX_CONNECTIONS")
            .map(|raw| {
                raw.parse::<u32>()
                    .ok()
                    .filter(|n| raw == n.to_string() && (2..=256).contains(n))
                    .ok_or(ConfigError::Invalid {
                        key: "OTERYN_DATABASE_MAX_CONNECTIONS",
                        value: raw,
                    })
            })
            .transpose()?;
        let test_server_notice = match lookup("OTERYN_TEST_SERVER_NOTICE").as_deref() {
            None | Some("false") => false,
            Some("true") => true,
            Some(other) => {
                return Err(ConfigError::Invalid {
                    key: "OTERYN_TEST_SERVER_NOTICE",
                    value: other.to_owned(),
                });
            }
        };
        if test_server_notice && environment == Environment::Production {
            return Err(ConfigError::TestServerNoticeInProduction);
        }
        Ok(Self {
            environment,
            bind,
            database_url,
            database_max_connections,
            test_server_notice,
        })
    }

    /// Reads configuration from the process environment.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// PostgreSQL connection string. Do not log it.
    pub fn database_url(&self) -> &str {
        &self.database_url
    }
}

/// New time-ordered identifier (UUIDv7), used for every primary key.
pub fn new_id() -> Uuid {
    Uuid::now_v7()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    #[test]
    fn config_reads_defaults_and_redacts_the_database_url() -> Result<(), ConfigError> {
        let config = Config::from_lookup(lookup(&[(
            "OTERYN_DATABASE_URL",
            "postgres://u:secret@h/db",
        )]))?;
        assert_eq!(config.environment, Environment::Local);
        assert_eq!(config.bind.to_string(), "127.0.0.1:8080");
        assert!(!format!("{config:?}").contains("secret"));
        Ok(())
    }

    #[test]
    fn config_rejects_missing_database_and_unknown_environment() {
        assert!(matches!(
            Config::from_lookup(lookup(&[])),
            Err(ConfigError::Missing(_))
        ));
        assert!(matches!(
            Config::from_lookup(lookup(&[
                ("OTERYN_DATABASE_URL", "x"),
                ("OTERYN_ENV", "prod")
            ])),
            Err(ConfigError::Invalid { .. })
        ));
    }

    #[test]
    fn database_max_connections_is_optional_and_bounded() -> Result<(), ConfigError> {
        let read = |value: Option<&str>| {
            Config::from_lookup(|key| match key {
                "OTERYN_DATABASE_URL" => Some("x".to_owned()),
                "OTERYN_DATABASE_MAX_CONNECTIONS" => value.map(str::to_owned),
                _ => None,
            })
        };
        assert_eq!(read(None)?.database_max_connections, None);
        for (raw, expected) in [("2", 2), ("16", 16), ("256", 256)] {
            assert_eq!(read(Some(raw))?.database_max_connections, Some(expected));
        }
        for raw in [
            "",
            "0",
            "1",
            "257",
            "-1",
            "+16",
            "016",
            " 16",
            "16 ",
            "1.5",
            "many",
            "4294967297",
        ] {
            assert!(
                matches!(
                    read(Some(raw)),
                    Err(ConfigError::Invalid {
                        key: "OTERYN_DATABASE_MAX_CONNECTIONS",
                        ..
                    })
                ),
                "{raw:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_server_notice_is_a_strict_flag_refused_in_production() -> Result<(), ConfigError> {
        let read = |environment: Option<&str>, value: Option<&str>| {
            Config::from_lookup(|key| match key {
                "OTERYN_DATABASE_URL" => Some("x".to_owned()),
                "OTERYN_ENV" => environment.map(str::to_owned),
                "OTERYN_TEST_SERVER_NOTICE" => value.map(str::to_owned),
                _ => None,
            })
        };
        assert!(!read(None, None)?.test_server_notice);
        assert!(!read(None, Some("false"))?.test_server_notice);
        for environment in ["local", "testing", "preprod"] {
            assert!(read(Some(environment), Some("true"))?.test_server_notice);
        }
        for value in [None, Some("false")] {
            assert!(!read(Some("production"), value)?.test_server_notice);
        }
        assert!(matches!(
            read(Some("production"), Some("true")),
            Err(ConfigError::TestServerNoticeInProduction)
        ));
        for raw in ["", "1", "0", "TRUE", "False", "yes", "true ", " false"] {
            assert!(
                matches!(
                    read(None, Some(raw)),
                    Err(ConfigError::Invalid {
                        key: "OTERYN_TEST_SERVER_NOTICE",
                        ..
                    })
                ),
                "{raw:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn ids_are_version_seven_and_ordered() {
        let first = new_id();
        let second = new_id();
        assert_eq!(first.get_version_num(), 7);
        assert!(first < second);
    }
}

/// Both deployment selectors must permit restricted testing/preproduction facilities.
/// Missing or invalid canonical configuration fails closed.
pub fn restricted_environment(lookup: impl Fn(&str) -> Option<String>) -> bool {
    matches!(lookup("OTERYN_ENV").as_deref(), Some("testing" | "preprod"))
        && matches!(
            lookup("APP_ENV").as_deref(),
            Some("testing" | "preproduction")
        )
}
#[cfg(test)]
mod restricted_tests {
    #[test]
    fn production_vetoes_testing_selector() {
        for canonical in [None, Some("production"), Some("local"), Some("invalid")] {
            assert!(!super::restricted_environment(|key| if key == "APP_ENV" {
                Some("testing".into())
            } else {
                canonical.map(str::to_owned)
            }));
        }
        for canonical in ["testing", "preprod"] {
            assert!(super::restricted_environment(|key| Some(
                if key == "APP_ENV" {
                    "testing"
                } else {
                    canonical
                }
                .into()
            )));
        }
    }
}
