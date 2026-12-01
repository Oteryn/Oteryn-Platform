//! Read-only Stripe reconciliation. The only writes are observations and audit rows.
mod provider;
#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, HashMap},
    sync::Mutex,
};

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::StripeProvider;
use crate::{Error, coin::CoinSettings, coin_store::audit_order};

const LOOKBACK: Duration = Duration::days(3);
type Key = (&'static str, String);

#[derive(Clone, Copy, sqlx::FromRow)]
struct Window {
    start: OffsetDateTime,
    end: OffsetDateTime,
}

#[derive(sqlx::FromRow)]
struct Pending {
    id: Uuid,
    #[sqlx(flatten)]
    window: Window,
}

struct Readbacks<'a> {
    pool: &'a PgPool,
    scan: Uuid,
    responses: Mutex<HashMap<String, Value>>,
}

#[derive(Debug, Serialize)]
struct Fact {
    amount: i64,
    currency: String,
    binding: Option<String>,
    status: Option<String>,
}

#[derive(Debug, Serialize)]
struct PayoutStatement {
    count: usize,
    net: Option<i64>,
    digest: String,
}

#[derive(Debug, Serialize)]
struct Remote {
    fact: Fact,
    statement: Option<PayoutStatement>,
}

#[derive(Debug, Serialize)]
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

#[derive(Serialize)]
struct Discrepancy<'a> {
    kind: &'a str,
    reference: &'a str,
    reason: &'a str,
    local_evidence: Option<&'a Local>,
    provider_evidence: Option<&'a Remote>,
    evidence_sha256: String,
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

    async fn run(&self) -> Result<(), Error> {
        let end: OffsetDateTime = sqlx::query_scalar(
            "SELECT date_trunc('hour', clock_timestamp(), 'UTC') - interval '1 hour'",
        )
        .fetch_one(&self.0.pool)
        .await?;

        let provider = &self.0;
        let merchant = provider.merchant().ok_or(Error::Disabled)?;
        // Ranges from the previous rolling scanner can overlap or have gaps.
        // Fill the first gap before advancing beyond known coverage.
        let coverage: Option<(OffsetDateTime, Option<OffsetDateTime>)> = sqlx::query_as(
            "WITH spans AS (
                 SELECT unnest(range_agg(tstzrange(window_start,window_end))) AS span
                 FROM payment_reconciliation_runs
                 WHERE environment=$1 AND merchant=$2
             )
             SELECT upper(span),lead(lower(span)) OVER (ORDER BY span)
             FROM spans ORDER BY span LIMIT 1",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .fetch_optional(&provider.pool)
        .await?;
        if coverage.is_some_and(|(covered, _)| covered >= end) {
            return Ok(());
        }
        let recent = end - LOOKBACK;
        let window = match coverage {
            Some((covered, next)) if next.is_some() || covered < recent => Window {
                start: covered,
                end: end.min(covered + LOOKBACK).min(next.unwrap_or(end)),
            },
            _ => Window { start: recent, end },
        };
        self.scan(window).await
    }

    async fn scan(&self, window: Window) -> Result<(), Error> {
        let provider = &self.0;
        let pool = &provider.pool;
        let merchant = provider.merchant().ok_or(Error::Disabled)?;
        // A failed first run must also keep its original bounds. The scan ID
        // fences readbacks and completion against concurrent or expired jobs.
        let pending: Option<Pending> = sqlx::query_as(
            "INSERT INTO payment_reconciliation_pending AS p (environment,merchant,window_start,window_end)
             SELECT $1,$2,$3,$4 WHERE NOT EXISTS (
                 SELECT FROM payment_reconciliation_runs
                 WHERE environment=$1 AND merchant=$2 AND window_end=$4 AND window_start<=$3
             )
             ON CONFLICT (environment,merchant) DO UPDATE SET merchant=p.merchant
             RETURNING id,window_start AS start,window_end AS end",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .bind(window.start)
        .bind(window.end)
        .fetch_optional(pool)
        .await?;
        let Some(Pending { id, window }) = pending else {
            return Ok(());
        };

        provider.verify_merchant(merchant).await?;
        // Load only typed financial readbacks for this pending window.
        let stored: Vec<(String, Value)> = sqlx::query_as(
            "SELECT resource,response FROM payment_reconciliation_readbacks WHERE scan_id=$1",
        )
        .bind(id)
        .fetch_all(pool)
        .await?;
        let readbacks = Readbacks {
            pool,
            scan: id,
            responses: Mutex::new(stored.into_iter().collect()),
        };
        let mut remote = provider.list_facts(window, &readbacks).await?;
        let local = local_facts(pool, &provider.environment, merchant, window, &remote).await?;
        // An object can predate the window even though its local effect falls
        // inside it. Check its ID before asserting absence.
        for key in local
            .keys()
            .filter(|key| !remote.contains_key(*key))
            .cloned()
            .collect::<Vec<_>>()
        {
            if let Some(fact) = provider.lookup_fact(&key, &readbacks, false).await? {
                remote.insert(key, fact);
            }
        }
        let discrepancies = compare(&local, &remote)?;
        let digest = evidence_digest(&(
            &local.iter().collect::<Vec<_>>(),
            &remote.iter().collect::<Vec<_>>(),
        ))?;

        let mut tx = pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let owns_scan: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM payment_reconciliation_pending WHERE id=$1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        if owns_scan.is_none() {
            return Ok(());
        }
        let run: Uuid = sqlx::query_scalar(
            "INSERT INTO payment_reconciliation_runs (environment, merchant, window_start, window_end)
             VALUES ($1,$2,$3,$4)
             ON CONFLICT (environment,merchant,window_end) DO UPDATE
             SET window_start=LEAST(payment_reconciliation_runs.window_start,excluded.window_start)
             RETURNING id",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .bind(window.start)
        .bind(window.end)
        .fetch_one(&mut *tx)
        .await?;

        let inserted = sqlx::query(
            "INSERT INTO payment_reconciliation_discrepancies
                (first_run_id,environment,merchant,kind,reference,reason,
                 local_evidence,provider_evidence,evidence_sha256)
             SELECT $1,$2,$3,kind,reference,reason,local_evidence,provider_evidence,evidence_sha256
             FROM jsonb_to_recordset($4::jsonb) AS d(kind text,reference text,reason text,
                 local_evidence jsonb,provider_evidence jsonb,evidence_sha256 text)
             ON CONFLICT DO NOTHING",
        )
        .bind(run)
        .bind(&provider.environment)
        .bind(merchant)
        .bind(serde_json::to_value(&discrepancies).map_err(|_| Error::InvalidInput)?)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        audit_order(
            &mut tx,
            None,
            "stripe.payment_reconciliation.completed",
            &run.to_string(),
            run,
            Value::Null,
            json!({
                "environment": provider.environment, "merchant": merchant,
                "window_start": window.start.unix_timestamp(), "window_end": window.end.unix_timestamp(),
                "local_records": local.len(), "provider_records": remote.len(),
                "discrepancies": discrepancies.len(), "new_discrepancies": inserted, "sha256": digest
            }),
        )
        .await?;
        sqlx::query("DELETE FROM payment_reconciliation_pending WHERE id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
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

fn compare<'a>(
    local: &'a BTreeMap<Key, Local>,
    remote: &'a BTreeMap<Key, Remote>,
) -> Result<Vec<Discrepancy<'a>>, Error> {
    let keys = local
        .keys()
        .chain(remote.keys().filter(|key| !local.contains_key(*key)));
    let mut discrepancies = Vec::new();
    for key @ (kind, reference) in keys {
        let (left, right) = (local.get(key), remote.get(key));
        let reason = match (left, right) {
            (None, Some(payout)) if *kind == "payout" => match &payout.statement {
                Some(statement) if statement.net == Some(payout.fact.amount) => continue,
                Some(statement) if statement.net.is_some() => "amount_mismatch",
                _ => "payout_unverifiable",
            },
            (None, Some(_)) => "missing_local",
            (Some(_), None) => "missing_provider",
            (Some(left), Some(right)) if left.fact.binding != right.fact.binding => {
                "binding_mismatch"
            }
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
                    _ => continue,
                }
            }
            _ => continue,
        };
        discrepancies.push(Discrepancy {
            kind,
            reference,
            reason,
            local_evidence: left,
            provider_evidence: right,
            evidence_sha256: evidence_digest(&(left, right))?,
        });
    }
    Ok(discrepancies)
}

fn evidence_digest(value: &impl Serialize) -> Result<String, Error> {
    let bytes = serde_json::to_vec(value).map_err(|_| Error::InvalidInput)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}
