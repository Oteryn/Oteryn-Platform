//! Default-off restore reconciliation. Mount `router` instead of the bare command
//! router: it composes the public command API with the restore serialization lock.
//! Use a pool with at least two connections. No account or Game outcome is inferred.
mod http;
pub mod operator;
mod storage;
pub(crate) use storage::enforcement_outstanding;
mod wire;
pub use http::router;
pub(crate) use http::router_with_services;
use sqlx::{PgPool, Postgres, Transaction};
use std::sync::Arc;
use uuid::Uuid;

pub const GROUP: &str = "OTERYN_GAME_RESTORE_NOTICE";
pub const PATH: &str = "/internal/v1/game-auth/game-restore/notice";

#[derive(Debug, Clone)]
pub struct Settings {
    pub enabled: bool,
    pub source_authority: String,
    pub requests_per_minute: u32,
    /// Set only after validating the command exchange environment and identities.
    /// No issuance flag is changed by enabling the exchange during recovery.
    pub exchange_available: bool,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            source_authority: String::new(),
            requests_per_minute: 60,
            exchange_available: false,
        }
    }
}
impl Settings {
    pub fn available(&self) -> bool {
        self.enabled
            && wire::authority(&self.source_authority)
            && (1..=600).contains(&self.requests_per_minute)
    }
}
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid restore notice")]
    BadInput,
    #[error("restore source is not authorized")]
    Unauthorized,
    #[error("restore conflict requires reconciliation")]
    Conflict,
    #[error("restore reconciliation unavailable")]
    Unavailable,
}
impl From<sqlx::Error> for Error {
    fn from(_: sqlx::Error) -> Self {
        Self::Unavailable
    }
}
#[derive(Debug, Clone)]
pub struct Restore {
    pool: PgPool,
    settings: Arc<Settings>,
    services_exchange_available: bool,
    store: Option<Arc<dyn StoreReconciliation>>,
    enforcement: Option<EnforcementExchange>,
}
pub type ReconciliationCountFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<u64, Error>> + Send + 'a>>;
pub type CountFuture<'a> = ReconciliationCountFuture<'a>;
pub type ReopenFuture<'a> = ReconciliationCountFuture<'a>;

pub type ReconciliationAvailabilityFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, Error>> + Send + 'a>>;

/// Store supplies this adapter only when its receipt exchange is available.
pub trait StoreReconciliation: std::fmt::Debug + Send + Sync {
    fn outstanding_reachable<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        event: Uuid,
    ) -> ReconciliationAvailabilityFuture<'a>;

    fn reopen<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        event: Uuid,
        restored: u64,
        generation: u64,
    ) -> ReopenFuture<'a>;
}

/// Enforcement owns the result history, the generation fence and per-notice
/// reopen state. It reconciles through the supplied notice transaction, which
/// already holds the exclusive restore fence; A3 must take the shared restore
/// lock before locking a command. The participant must also keep the notice
/// unacknowledged in storage while enforcement work is open, including when a
/// character receipt settles.
pub trait EnforcementReconciliation: std::fmt::Debug + Send + Sync {
    /// Reopen affected results and carry unresolved work from prior restores.
    /// Called only for a new notice. Returns the number of operations linked to it.
    fn reopen<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        event: Uuid,
        restored: u64,
        generation: u64,
    ) -> ReconciliationCountFuture<'a>;

    /// Count operations for this event that still need replacement evidence.
    fn outstanding<'a>(
        &'a self,
        tx: &'a mut Transaction<'_, Postgres>,
        event: Uuid,
    ) -> ReconciliationCountFuture<'a>;
}

#[derive(Debug, Clone)]
pub struct EnforcementExchange {
    pub participant: Arc<dyn EnforcementReconciliation>,
    /// Whether the v1 enforcement routes can settle reopened work.
    pub available: bool,
    /// Whether the IP ban routes can settle reopened IP ban work.
    pub ip_bans_available: bool,
}

impl Restore {
    pub fn new(pool: PgPool, settings: Settings) -> Self {
        Self {
            pool,
            services_exchange_available: settings.exchange_available,
            settings: Arc::new(settings),
            store: None,
            enforcement: None,
        }
    }
    pub(crate) fn with_services_exchange(mut self, available: bool) -> Self {
        self.services_exchange_available = available;
        self
    }

    pub fn with_store_reconciliation(
        mut self,
        store: Option<Arc<dyn StoreReconciliation>>,
    ) -> Self {
        self.store = store;
        self
    }
    /// Installs a participant whose exchange is available.
    pub fn with_enforcement_reconciliation(
        self,
        enforcement: Option<Arc<dyn EnforcementReconciliation>>,
    ) -> Self {
        self.with_enforcement_exchange(enforcement.map(|participant| EnforcementExchange {
            participant,
            available: true,
            ip_bans_available: true,
        }))
    }
    pub fn with_enforcement_exchange(mut self, enforcement: Option<EnforcementExchange>) -> Self {
        self.enforcement = enforcement;
        self
    }
    /// Accept a trusted notice. Network callers must use the dedicated guarded router.
    pub async fn notice(&self, raw: &[u8]) -> Result<String, Error> {
        if !self.settings.available() {
            return Err(Error::Unavailable);
        }
        let notice = wire::decode(raw)?;
        use subtle::ConstantTimeEq;
        if !bool::from(
            notice
                .source
                .as_bytes()
                .ct_eq(self.settings.source_authority.as_bytes()),
        ) {
            return Err(Error::Unauthorized);
        }
        self.record(notice, raw).await
    }
    /// Staff service API: unresolved alarms only. This is deliberately not an HTTP surface.
    pub async fn queue(&self) -> Result<Vec<QueueItem>, Error> {
        storage::queue(&self.pool).await
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueItem {
    pub id: i64,
    pub event_id: Option<Uuid>,
    pub operation_id: Option<Uuid>,
    pub account_id: Option<Uuid>,
    pub reason: String,
}
#[cfg(test)]
mod enforcement_tests;
#[cfg(test)]
mod operator_tests;
#[cfg(test)]
mod tests;
