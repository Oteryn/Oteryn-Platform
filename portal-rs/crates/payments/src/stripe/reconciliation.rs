//! Read-only Stripe reconciliation with durable scan progress and observations.
mod progress;
mod provider;
#[cfg(test)]
mod tests;
use progress::Phase;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

use super::StripeProvider;
use crate::{Error, coin::CoinSettings};

type Key = (&'static str, String);

#[derive(Clone, Copy)]
struct Window {
    start: OffsetDateTime,
    end: OffsetDateTime,
}

#[derive(Debug, Serialize, Deserialize)]
struct Fact {
    amount: i64,
    currency: String,
    binding: Option<String>,
    status: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PayoutStatement {
    count: usize,
    net: Option<i64>,
    digest: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct Remote {
    fact: Fact,
    statement: Option<PayoutStatement>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Local {
    fact: Fact,
    order_id: Uuid,
    reversal_amount: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct LocalRow {
    kind: String,
    reference: String,
    amount: i64,
    currency: String,
    binding: Option<String>,
    status: Option<String>,
    order_id: Uuid,
    reversal_amount: Option<i64>,
}

#[derive(Debug)]
pub struct Reconciliation(StripeProvider);

impl Reconciliation {
    pub const JOB: &str = "stripe.payment-reconciliation";

    pub fn configured(pool: PgPool, lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        if lookup("OTERYN_PAYMENTS_ENABLED").as_deref() != Some("true")
            || CoinSettings::from_lookup(&lookup).enabled
        {
            return None;
        }
        let (_, provider) = StripeProvider::configured(pool, lookup)?;
        Some(Self(provider))
    }
}

impl oteryn_db::outbox::Cleanup for Reconciliation {
    fn clean(&self) -> oteryn_db::outbox::CleanupFuture<'_> {
        Box::pin(async { self.run().await.map_err(|error| error.to_string()) })
    }
}

async fn local_facts(
    pool: &PgPool,
    environment: &str,
    merchant: &str,
    window: Window,
    remote: &BTreeMap<Key, Remote>,
    scan_id: Option<Uuid>,
) -> Result<BTreeMap<Key, Local>, Error> {
    let references = |kind| {
        remote
            .keys()
            .filter(|key| key.0 == kind)
            .map(|key| key.1.as_str())
            .collect::<Vec<_>>()
    };
    let rows: Vec<LocalRow> = sqlx::query_as(include_str!("reconciliation/local.sql"))
        .bind(environment)
        .bind(merchant)
        .bind(window.start)
        .bind(window.end)
        .bind(references("charge"))
        .bind(references("refund"))
        .bind(references("dispute"))
        .bind(if scan_id.is_some() {
            provider::MAX_LOOKUPS
        } else {
            i64::MAX
        })
        .bind(scan_id)
        .fetch_all(pool)
        .await?;
    let mut local = BTreeMap::new();
    for row in rows {
        let kind = match row.kind.as_str() {
            "charge" => "charge",
            "refund" => "refund",
            "dispute" => "dispute",
            _ => return Err(Error::InvalidInput),
        };
        let value = Local {
            fact: Fact {
                amount: row.amount,
                currency: row.currency,
                binding: row.binding,
                status: row.status,
            },
            order_id: row.order_id,
            reversal_amount: row.reversal_amount,
        };
        local.insert((kind, row.reference), value);
    }
    Ok(local)
}

fn discrepancy_reason(
    kind: &str,
    left: Option<&Local>,
    right: Option<&Remote>,
) -> Option<&'static str> {
    Some(match (left, right) {
        (None, Some(payout)) if kind == "payout" => match &payout.statement {
            Some(statement) if statement.net == Some(payout.fact.amount) => return None,
            Some(statement) if statement.net.is_some() => "amount_mismatch",
            _ => "payout_unverifiable",
        },
        (None, Some(_)) => "missing_local",
        (Some(_), None) => "missing_provider",
        (Some(left), Some(right)) if left.fact.binding != right.fact.binding => "binding_mismatch",
        (Some(left), Some(right))
            if left.fact.amount != right.fact.amount
                || left.fact.currency != right.fact.currency =>
        {
            "amount_mismatch"
        }
        (Some(left), Some(right)) if left.fact.status != right.fact.status => "status_mismatch",
        (Some(left), Some(right)) if left.fact.status.as_deref() == Some("lost") => {
            match left.reversal_amount {
                None => "missing_local_reversal",
                Some(amount) if amount != right.fact.amount => "amount_mismatch",
                _ => return None,
            }
        }
        _ => return None,
    })
}

fn evidence_digest(value: &impl Serialize) -> Result<String, Error> {
    let bytes = serde_json::to_vec(value).map_err(|_| Error::InvalidInput)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}
