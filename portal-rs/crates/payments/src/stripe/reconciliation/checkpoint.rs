use std::collections::BTreeMap;

use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use time::OffsetDateTime;

use super::StripeProvider;
use crate::Error;

const KEY_BATCH: usize = 512;
const PAGE_BATCH: i64 = 128;

#[derive(Clone, Copy)]
pub(super) struct Checkpoint<'a> {
    provider: &'a StripeProvider,
    merchant: &'a str,
    start: OffsetDateTime,
}

impl<'a> Checkpoint<'a> {
    pub(super) fn new(provider: &'a StripeProvider, start: OffsetDateTime) -> Result<Self, Error> {
        Ok(Self {
            provider,
            merchant: provider.merchant().ok_or(Error::Disabled)?,
            start,
        })
    }

    pub(super) async fn record<T: Serialize + Sync>(
        self,
        resource: &str,
        data: &T,
    ) -> Result<(), Error> {
        // Collection is scoped to an unfinished window. Its observations are
        // deleted with the completed run, in the same transaction.
        sqlx::query(
            "INSERT INTO stripe_reconciliation_pages(environment,merchant,window_start,resource,page)
             VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
        )
        .bind(&self.provider.environment)
        .bind(self.merchant)
        .bind(self.start)
        .bind(resource)
        .bind(sqlx::types::Json(data))
        .execute(&self.provider.pool)
        .await?;
        Ok(())
    }

    pub(super) async fn discard(self, resource: &str) -> Result<(), Error> {
        sqlx::query(
            "DELETE FROM stripe_reconciliation_pages
             WHERE environment=$1 AND merchant=$2 AND window_start=$3 AND resource=$4",
        )
        .bind(&self.provider.environment)
        .bind(self.merchant)
        .bind(self.start)
        .bind(resource)
        .execute(&self.provider.pool)
        .await?;
        Ok(())
    }

    pub(super) async fn records<T: DeserializeOwned>(
        self,
        keys: &[String],
    ) -> Result<BTreeMap<String, T>, Error> {
        let mut records = BTreeMap::new();
        for batch in keys.chunks(KEY_BATCH) {
            let rows: Vec<(String, Value)> = sqlx::query_as(
                "SELECT resource,page FROM stripe_reconciliation_pages
                 WHERE environment=$1 AND merchant=$2 AND window_start=$3 AND resource=ANY($4)",
            )
            .bind(&self.provider.environment)
            .bind(self.merchant)
            .bind(self.start)
            .bind(batch)
            .fetch_all(&self.provider.pool)
            .await?;
            for (key, value) in rows {
                match serde_json::from_value(value) {
                    Ok(record) => records.insert(key, record),
                    Err(_) => {
                        self.discard(&key).await?;
                        return Err(Error::Unavailable);
                    }
                };
            }
        }
        Ok(records)
    }

    pub(super) async fn pages(self, prefix: &str) -> Result<BTreeMap<String, Value>, Error> {
        let mut pages = BTreeMap::new();
        let mut after = prefix.to_owned();
        loop {
            let rows: Vec<(String, Value)> = sqlx::query_as(
                "SELECT resource,page FROM stripe_reconciliation_pages
                 WHERE environment=$1 AND merchant=$2 AND window_start=$3
                   AND resource>$4 AND starts_with(resource,$5)
                 ORDER BY resource LIMIT $6",
            )
            .bind(&self.provider.environment)
            .bind(self.merchant)
            .bind(self.start)
            .bind(&after)
            .bind(prefix)
            .bind(PAGE_BATCH)
            .fetch_all(&self.provider.pool)
            .await?;
            let more = rows.len() as i64 == PAGE_BATCH;
            if let Some((key, _)) = rows.last() {
                after.clone_from(key);
            }
            pages.extend(rows);
            if !more {
                return Ok(pages);
            }
        }
    }
}
