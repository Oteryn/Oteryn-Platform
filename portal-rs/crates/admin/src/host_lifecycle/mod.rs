//! ADM-03 host lifecycle, Platform half: staff request `status` or `start`, a
//! relay on the host collects the signed command and returns the signed receipt.
//! `stop` and `restart` have their own switch and need a preview from the host and
//! a second administrator.
//! See `docs/contracts/ADMIN_HOST_LIFECYCLE_RELAY_CONTRACT.md`.
pub mod config;
mod relay;
pub mod store;
pub mod wire;

#[cfg(test)]
mod tests;

use axum::{Router, http::StatusCode};
use sqlx::PgPool;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("access denied")]
    Denied,
    #[error("fresh step-up required")]
    StepUp,
    #[error("a printable ASCII reason is required")]
    Reason,
    #[error("the node identifier does not match")]
    Confirmation,
    #[error("another command is open for this host")]
    Busy,
    #[error("the command cannot be withdrawn")]
    NotWithdrawable,
    #[error("an earlier start, stop or restart has no known outcome")]
    Unresolved,
    #[error("the game has not provided a drain receipt")]
    DrainReceipt,
    #[error("the preview is no longer current")]
    PreviewStale,
    #[error("another administrator must approve this preview first")]
    ApprovalMissing,
    #[error("a requester cannot approve their own command")]
    OwnApproval,
    #[error("the document is malformed or not authentic")]
    Malformed,
    #[error("the receipt does not match a signed command")]
    Mismatch,
    #[error("a different receipt is already recorded")]
    Conflict,
    #[error("host lifecycle unavailable")]
    Unavailable,
    #[error("host lifecycle storage unavailable")]
    Storage(#[from] sqlx::Error),
}
impl Error {
    pub fn status(&self) -> StatusCode {
        match self {
            Self::Denied | Self::StepUp | Self::OwnApproval => StatusCode::FORBIDDEN,
            Self::Reason | Self::Confirmation | Self::Malformed => StatusCode::BAD_REQUEST,
            Self::Busy
            | Self::NotWithdrawable
            | Self::Unresolved
            | Self::DrainReceipt
            | Self::PreviewStale
            | Self::ApprovalMissing
            | Self::Conflict => StatusCode::CONFLICT,
            Self::Mismatch => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Unavailable | Self::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}
impl From<crate::rbac::Error> for Error {
    fn from(error: crate::rbac::Error) -> Self {
        match error {
            crate::rbac::Error::Storage(error) => Self::Storage(error),
            _ => Self::Denied,
        }
    }
}

/// Off by default. Staff page and relay routes exist only when enabled.
pub fn configured_router(pool: PgPool) -> Result<Router, Box<dyn std::error::Error>> {
    configured_router_from(pool, &|key| std::env::var(key).ok())
}

/// [`configured_router`] reading its configuration through `lookup`.
pub fn configured_router_from(
    pool: PgPool,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Router, Box<dyn std::error::Error>> {
    let config = config::Config::from_lookup(lookup);
    if matches!(config, config::Config::Disabled) {
        return Ok(Router::new());
    }
    let relay = relay::routes(pool.clone(), config.clone())?;
    Ok(relay.merge(crate::console::host_lifecycle::router(
        pool, config, lookup,
    )?))
}
