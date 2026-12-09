//! Account-scoped read projections over the generic entitlement ledger.

use std::{error::Error, fmt};

use sqlx::{AssertSqlSafe, FromRow, PgConnection, postgres::PgRow};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::entitlement_config::EntitlementLedgerFlags;

pub const MAX_PAGE_SIZE: u32 = 100;

#[derive(Debug)]
pub enum ReadError {
    Unavailable,
    Database(sqlx::Error),
}

impl fmt::Display for ReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => formatter.write_str("generic entitlement reads are unavailable"),
            Self::Database(error) => write!(formatter, "entitlement read failed: {error}"),
        }
    }
}

impl Error for ReadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Unavailable => None,
            Self::Database(error) => Some(error),
        }
    }
}

#[derive(Debug, FromRow)]
pub struct RightSnapshot {
    pub entitlement_id: Uuid,
    pub product_id: String,
    /// Exact decimal representation of the unsigned 64-bit product version.
    pub product_version: String,
    pub entitlement_type: String,
    pub state: String,
    pub effective_from: OffsetDateTime,
    pub effective_until: Option<OffsetDateTime>,
    pub decision_at: OffsetDateTime,
}

#[derive(Debug, FromRow)]
pub struct AccountHistoryEntry {
    #[sqlx(flatten)]
    pub snapshot: RightSnapshot,
    pub revision: i64,
    pub event_kind: String,
}

#[derive(Debug, FromRow)]
pub struct ReservationHistoryEntry {
    pub reservation_id: Uuid,
    pub entitlement_id: Uuid,
    pub reserve_revision: i64,
    pub settlement_revision: Option<i64>,
    pub settlement_kind: Option<String>,
}

#[derive(Debug, FromRow)]
pub struct CurrentRight {
    #[sqlx(flatten)]
    pub snapshot: RightSnapshot,
    pub head: i64,
    pub revocation_decided_at: Option<OffsetDateTime>,
}

/// Pass an authenticated account ID. For a consistent multi-page export,
/// run the reads on the same repeatable-read transaction.
/// Page limits are capped at [`MAX_PAGE_SIZE`]. A zero limit yields an empty page.
#[derive(Debug)]
pub struct EntitlementRead {
    flags: EntitlementLedgerFlags,
}

impl EntitlementRead {
    pub fn new(flags: EntitlementLedgerFlags) -> Self {
        Self { flags }
    }

    /// Account-held lifecycle events, ordered by entitlement ID then revision, ascending.
    pub async fn account_history(
        &self,
        connection: &mut PgConnection,
        account_id: Uuid,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<AccountHistoryEntry>, ReadError> {
        self.page(
            connection,
            account_id,
            offset,
            limit,
            "SELECT entitlement_id, product_id, product_version::text, entitlement_type, state,
                    effective_from::timestamptz, effective_until::timestamptz, decision_at,
                    revision, event_kind
             FROM {ledger_schema}.account_history WHERE account_id = $1
             ORDER BY entitlement_id, revision LIMIT $2 OFFSET $3",
        )
        .await
    }

    /// Original issuance to the historical beneficiary, ordered by entitlement ID ascending.
    pub async fn historical_character_issuance(
        &self,
        connection: &mut PgConnection,
        account_id: Uuid,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<RightSnapshot>, ReadError> {
        self.page(
            connection,
            account_id,
            offset,
            limit,
            "SELECT entitlement_id, product_id, product_version::text, entitlement_type, state,
                    effective_from::timestamptz, effective_until::timestamptz, decision_at
             FROM {ledger_schema}.historical_character_issuance WHERE account_id = $1
             ORDER BY entitlement_id LIMIT $2 OFFSET $3",
        )
        .await
    }

    /// Reservations by the requesting account, ordered by reservation ID then settlement
    /// revision, ascending with unsettled revisions last.
    pub async fn account_reservation_history(
        &self,
        connection: &mut PgConnection,
        account_id: Uuid,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<ReservationHistoryEntry>, ReadError> {
        self.page(
            connection,
            account_id,
            offset,
            limit,
            "SELECT reservation_id, entitlement_id, reserve_revision, settlement_revision, settlement_kind
             FROM {ledger_schema}.account_reservation_history WHERE account_id = $1
             ORDER BY reservation_id, settlement_revision NULLS LAST LIMIT $2 OFFSET $3",
        )
        .await
    }

    /// Latest ledger state of account-held rights, ordered by entitlement ID ascending.
    /// The effective interval is returned as recorded, including expired rights.
    pub async fn current_rights(
        &self,
        connection: &mut PgConnection,
        account_id: Uuid,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<CurrentRight>, ReadError> {
        self.page(
            connection,
            account_id,
            offset,
            limit,
            "SELECT entitlement_id, product_id, product_version::text, entitlement_type, state,
                    effective_from::timestamptz, effective_until::timestamptz, decision_at,
                    head, revocation_decided_at
             FROM {ledger_schema}.current_rights WHERE account_id = $1
             ORDER BY entitlement_id LIMIT $2 OFFSET $3",
        )
        .await
    }

    async fn page<T>(
        &self,
        connection: &mut PgConnection,
        account_id: Uuid,
        offset: u32,
        limit: u32,
        sql: &'static str,
    ) -> Result<Vec<T>, ReadError>
    where
        T: for<'row> FromRow<'row, PgRow> + Send + Unpin,
    {
        if !self.flags.enabled() {
            return Err(ReadError::Unavailable);
        }

        let ledger_schema: String = sqlx::query_scalar(
            "SELECT pg_catalog.format('%I', CASE WHEN platform_schema = 'public' THEN 'entitlement'
                 ELSE 'entitlement_' || pg_catalog.md5(platform_schema::text) END)
             FROM (SELECT pg_catalog.current_schema() AS platform_schema) AS platform",
        )
        .fetch_one(&mut *connection)
        .await
        .map_err(ReadError::Database)?;
        // PostgreSQL quoted the namespace as an identifier. The query template is static.
        let sql = sql.replace("{ledger_schema}", &ledger_schema);
        sqlx::query_as(AssertSqlSafe(sql))
            .bind(account_id)
            .bind(i64::from(limit.min(MAX_PAGE_SIZE)))
            .bind(i64::from(offset))
            .fetch_all(connection)
            .await
            .map_err(ReadError::Database)
    }
}

#[cfg(test)]
#[path = "entitlement_read_tests.rs"]
mod tests;
