//! Read-only Stripe reconciliation. The only writes are observations and audit rows.
mod provider;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::StripeProvider;
use crate::{Error, coin_store::audit_order};

struct ProviderFacts {
    facts: BTreeMap<Key, Remote>,
    pending_refunds: BTreeMap<String, String>,
    terminal_refunds: Vec<String>,
}

type Key = (&'static str, String);

#[derive(Clone, Copy)]
struct Window {
    start: OffsetDateTime,
    end: OffsetDateTime,
}

#[derive(Debug, Deserialize, Serialize)]
struct Fact {
    amount: i64,
    currency: String,
    binding: Option<String>,
    status: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
struct PayoutStatement {
    count: usize,
    net: Option<i64>,
    digest: String,
}

#[derive(Debug, Deserialize, Serialize)]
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
        if !StripeProvider::selected(&lookup) {
            return None;
        }
        let (_, provider) = StripeProvider::configured_settlement(pool, lookup)?;
        Some(Self(provider))
    }

    async fn run(&self) -> Result<(), Error> {
        let merchant = self.0.merchant().ok_or(Error::Disabled)?;
        // Finish a checkpointed window first. During steady operation keep
        // the rolling overlap. After an outage start at the last covered end.
        let start: OffsetDateTime = sqlx::query_scalar(
            "SELECT COALESCE(
                 (SELECT min(window_start) FROM stripe_reconciliation_pages p
                  WHERE p.environment=$1 AND p.merchant=$2 AND NOT EXISTS (
                      SELECT FROM payment_reconciliation_runs r
                      WHERE r.environment=p.environment AND r.merchant=p.merchant
                        AND r.window_start=p.window_start
                  )),
                 LEAST(
                     date_trunc('hour', clock_timestamp(), 'UTC') - interval '73 hours',
                     (SELECT max(window_end) FROM payment_reconciliation_runs
                      WHERE environment=$1 AND merchant=$2)
                 )
             )",
        )
        .bind(&self.0.environment)
        .bind(merchant)
        .fetch_one(&self.0.pool)
        .await?;
        self.scan(Window {
            start,
            end: start + Duration::days(3),
        })
        .await
    }

    async fn scan(&self, window: Window) -> Result<(), Error> {
        let provider = &self.0;
        let pool = &provider.pool;
        let merchant = provider.merchant().ok_or(Error::Disabled)?;
        if sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT FROM payment_reconciliation_runs
             WHERE environment=$1 AND merchant=$2 AND window_end=$3)",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .bind(window.end)
        .fetch_one(pool)
        .await?
        {
            return Ok(());
        }

        // Save the window even if merchant verification or the first page fails.
        sqlx::query(
            "INSERT INTO stripe_reconciliation_pages(environment,merchant,window_start,resource,page)
             VALUES ($1,$2,$3,'window','null'::jsonb) ON CONFLICT DO NOTHING",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .bind(window.start)
        .execute(pool)
        .await?;
        provider.verify_merchant(merchant).await?;
        let ProviderFacts {
            facts: mut remote,
            pending_refunds,
            terminal_refunds,
        } = provider.list_facts(window, Some(window.start)).await?;
        // A late win can change a dispute created before the listing window.
        // Rotate through applied losses until a local reinstatement exists.
        let revisits: Vec<String> = sqlx::query_scalar(
            "WITH cursor AS (
                 SELECT COALESCE((
                     SELECT dispute_cursor FROM payment_reconciliation_runs
                     WHERE environment=$1 AND merchant=$2 AND window_end<$3
                     ORDER BY window_end DESC LIMIT 1
                 ), '') AS after_id
             ), latest AS (
                 SELECT DISTINCT ON (dispute_id) dispute_id,order_id,status
                 FROM stripe_dispute_revisions
                 WHERE environment=$1 AND merchant=$2
                 ORDER BY dispute_id,provider_time DESC,
                          (status IN ('won','lost','withdrawn','prevented')) DESC,event_id
             )
             SELECT d.dispute_id FROM latest d CROSS JOIN cursor
             WHERE d.status IN ('open','inquiry')
                OR (d.status='lost'
                    AND EXISTS (
                        SELECT FROM coin_capture_reversals loss
                        WHERE loss.order_id=d.order_id AND loss.dispute_id=d.dispute_id AND loss.phase='lost'
                    )
                    AND NOT EXISTS (
                        SELECT FROM stripe_dispute_reinstatements win
                        WHERE win.order_id=d.order_id AND win.dispute_id=d.dispute_id
                    ))
             ORDER BY (d.dispute_id<=after_id),d.dispute_id LIMIT 100",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .bind(window.end)
        .fetch_all(pool)
        .await?;
        let local = local_facts(
            pool,
            &provider.environment,
            merchant,
            window,
            &remote,
            &revisits,
        )
        .await?;
        // An object can predate the window even though its local effect falls
        // inside it. Check its ID before asserting absence. Only a 404 (or an
        // object that has no applicable money movement) counts as missing.
        let absent: Vec<_> = local
            .keys()
            .filter(|key| !remote.contains_key(*key))
            .collect();
        for batch in absent.chunks(provider::LOOKUP_BATCH) {
            let mut lookups = tokio::task::JoinSet::new();
            let start = window.start;
            for &key in batch {
                let key = key.clone();
                let provider = provider.clone();
                lookups.spawn(async move {
                    let result = provider.lookup_fact_in_window(&key, Some(start)).await;
                    (key, result)
                });
            }
            while let Some(result) = lookups.join_next().await {
                let (key, fact) = result.map_err(|_| Error::Unavailable)?;
                if let Some(fact) = fact? {
                    remote.insert(key, fact);
                }
            }
        }
        let discrepancies = compare(&local, &remote)?;
        let digest = evidence_digest(&(
            &local.iter().collect::<Vec<_>>(),
            &remote.iter().collect::<Vec<_>>(),
        ))?;

        let mut tx = pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let run: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO payment_reconciliation_runs
                 (environment, merchant, window_start, window_end, dispute_cursor)
             VALUES ($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING RETURNING id",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .bind(window.start)
        .bind(window.end)
        .bind(revisits.last())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(run) = run else { return Ok(()) };

        sqlx::query(
            "INSERT INTO stripe_reconciliation_pending_refunds(environment,merchant,refund_id,capture_id)
             SELECT $1,$2,refund_id,capture_id FROM unnest($3::text[],$4::text[]) AS keys(refund_id,capture_id)
             ON CONFLICT DO NOTHING",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .bind(pending_refunds.keys().collect::<Vec<_>>())
        .bind(pending_refunds.values().collect::<Vec<_>>())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM stripe_reconciliation_pending_refunds
             WHERE environment=$1 AND merchant=$2 AND refund_id=ANY($3)",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .bind(&terminal_refunds)
        .execute(&mut *tx)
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
        sqlx::query(
            "DELETE FROM stripe_reconciliation_pages p
             WHERE p.environment=$1 AND p.merchant=$2 AND p.window_start<=$3
               AND EXISTS (
                   SELECT FROM payment_reconciliation_runs r
                   WHERE r.environment=p.environment AND r.merchant=p.merchant
                     AND r.window_start=p.window_start
               )",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .bind(window.start)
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
    revisits: &[String],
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
        .bind(
            references("dispute")
                .into_iter()
                .chain(revisits.iter().map(String::as_str))
                .collect::<Vec<_>>(),
        )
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
