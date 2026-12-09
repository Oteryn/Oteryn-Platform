//! Scoped entry point for account-target administrative grants.

use std::{error::Error, fmt};

use sqlx::{AssertSqlSafe, FromRow, PgPool};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::entitlement_config::EntitlementLedgerFlags;

#[derive(Clone, Copy, Debug)]
pub struct AdminAccountGrant<'a> {
    pub operation_id: Uuid,
    pub source_record_id: Uuid,
    pub source_unit: u32,
    pub account_id: Uuid,
    pub product_id: &'a str,
    pub product_version: u64,
    pub duration_seconds: i32,
    pub starts_at_epoch_second: Option<i64>,
}

#[derive(Debug, Eq, FromRow, PartialEq)]
pub struct IssuedEntitlement {
    pub entitlement_id: Uuid,
    pub revision: i64,
    pub effective_from: OffsetDateTime,
    pub effective_until: OffsetDateTime,
}

#[derive(Debug)]
pub enum IssuanceError {
    Disabled,
    Database(sqlx::Error),
}

impl fmt::Display for IssuanceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disabled => formatter.write_str("generic entitlement issuance is disabled"),
            Self::Database(_) => formatter.write_str("entitlement issuance failed"),
        }
    }
}

impl Error for IssuanceError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Disabled => None,
            Self::Database(error) => Some(error),
        }
    }
}

impl From<sqlx::Error> for IssuanceError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

/// Call from an enrolled administrative issuer after validating the source record
/// and its beneficiary. Use the same operation ID and request after an uncertain commit.
pub async fn issue_admin_account_grant(
    issuer_pool: &PgPool,
    flags: EntitlementLedgerFlags,
    grant: AdminAccountGrant<'_>,
) -> Result<IssuedEntitlement, IssuanceError> {
    if !flags.enabled() {
        return Err(IssuanceError::Disabled);
    }

    let mut tx = issuer_pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    let ledger_schema: String = sqlx::query_scalar(
        "SELECT pg_catalog.format('%I', CASE WHEN platform_schema = 'public' THEN 'entitlement'
             ELSE 'entitlement_' || pg_catalog.md5(platform_schema::text) END)
         FROM (SELECT pg_catalog.current_schema() AS platform_schema) AS platform",
    )
    .fetch_one(&mut *tx)
    .await?;
    let sql =
        format!("SELECT * FROM {ledger_schema}.issue_admin_account_grant($1,$2,$3,$4,$5,$6,$7,$8)");
    let result = sqlx::query_as(AssertSqlSafe(sql))
        .bind(grant.operation_id)
        .bind(grant.source_record_id)
        .bind(i64::from(grant.source_unit))
        .bind(grant.account_id)
        .bind(grant.product_id)
        .bind(grant.product_version.to_string())
        .bind(grant.duration_seconds)
        .bind(grant.starts_at_epoch_second)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(result)
}
