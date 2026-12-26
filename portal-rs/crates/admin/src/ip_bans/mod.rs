//! IP bans: the Platform's private policy, its immutable command journal and the
//! staff page. `docs/contracts/OTERYN_V2_IP_BAN_OWNERSHIP_AMENDMENT_2026-11-29.md`
//! sections 1 and 3. The `/internal/v2` routes that carry the journal to the game
//! are in `oteryn_support::sanctions::ip_bans`.
//!
//! A ban recorded here has no effect until the game confirms it. An address is kept
//! only in the policy table and inside the private command.
pub mod address;
pub mod command;
mod expiry;
pub mod store;

#[cfg(test)]
mod tests;

pub use address::Address;
pub use expiry::ExpiryJob;

use axum::{Router, http::StatusCode};
use sqlx::PgPool;

pub const FLAG: &str = "OTERYN_IP_BANS_ENABLED";
pub const POLICY_REVISION: &str = "OTERYN_IP_BANS_POLICY_REVISION";

/// The stable numbers sent as `reason_code`, with the text key of each. Numbers are
/// never reused; add new ones at the end.
pub const REASONS: &[(u16, &str)] = &[
    (1, "ip-ban-reason-attack"),
    (2, "ip-ban-reason-evasion"),
    (3, "ip-ban-reason-automation"),
    (4, "ip-ban-reason-fraud"),
    (5, "ip-ban-reason-abuse"),
    (6, "ip-ban-reason-appeal"),
    (7, "ip-ban-reason-mistake"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub policy_revision: i64,
}
impl Settings {
    /// `None` when the feature is off; an error when the policy revision, 1 unless
    /// set, is not a canonical positive integer.
    pub fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Result<Option<Self>, Error> {
        if lookup(FLAG).as_deref() != Some("true") {
            return Ok(None);
        }
        let raw = lookup(POLICY_REVISION).unwrap_or_else(|| "1".into());
        raw.parse::<i64>()
            .ok()
            .filter(|revision| *revision >= 1 && revision.to_string() == raw)
            .map(|policy_revision| Some(Self { policy_revision }))
            .ok_or(Error::Unavailable)
    }
}

/// No variant carries a value: a refusal must not repeat the address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("access denied")]
    Denied,
    #[error("fresh step-up required")]
    StepUp,
    #[error("one exact host address is required")]
    Address,
    #[error("the ban length is out of range")]
    Days,
    #[error("the reason is unknown")]
    Reason,
    #[error("a short note without any address is required")]
    Note,
    #[error("the address already has an active ban")]
    Duplicate,
    #[error("the game refused this ban, so it has no terms to change")]
    NotHeld,
    #[error("the ban changed in the meantime")]
    Conflict,
    #[error("no such ban")]
    NotFound,
    #[error("IP bans unavailable")]
    Unavailable,
}
impl Error {
    pub fn status(self) -> StatusCode {
        match self {
            Self::Denied | Self::StepUp => StatusCode::FORBIDDEN,
            Self::Address | Self::Days | Self::Reason | Self::Note => StatusCode::BAD_REQUEST,
            Self::Duplicate | Self::NotHeld | Self::Conflict => StatusCode::CONFLICT,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}
impl From<sqlx::Error> for Error {
    /// Database errors can quote row values, so only the code is kept.
    fn from(error: sqlx::Error) -> Self {
        let code = error
            .as_database_error()
            .and_then(|error| error.code().map(|code| code.into_owned()));
        tracing::error!(code = code.as_deref(), "IP ban storage failed");
        Self::Unavailable
    }
}
impl From<crate::rbac::Error> for Error {
    fn from(error: crate::rbac::Error) -> Self {
        match error {
            crate::rbac::Error::Storage(error) => error.into(),
            _ => Self::Denied,
        }
    }
}

/// The staff page. Off by default; no route exists while the flag is off.
pub fn configured_router(pool: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    configured_router_from(pool, &|key| std::env::var(key).ok())
}

/// [`configured_router`] reading its configuration through `lookup`.
pub fn configured_router_from(
    pool: PgPool,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Router, Box<dyn std::error::Error>> {
    match Settings::from_lookup(lookup)? {
        None => Ok(Router::new()),
        Some(settings) => crate::console::ip_bans::router(pool, settings, lookup),
    }
}
