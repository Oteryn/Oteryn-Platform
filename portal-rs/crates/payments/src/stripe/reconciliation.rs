//! Read-only Stripe reconciliation. The only writes are observations and audit rows.
mod checkpoint;
mod provider;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, pool::PoolConnection};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::StripeProvider;
use crate::{Error, coin_store::audit_order};
use checkpoint::Checkpoint;

struct ProviderFacts {
    facts: BTreeMap<Key, Remote>,
    refund_charges: BTreeSet<String>,
    pending_refunds: BTreeMap<String, String>,
    terminal_refunds: Vec<String>,
}

type Key = (&'static str, String);

#[derive(Clone, Copy)]
struct Window {
    start: OffsetDateTime,
    end: OffsetDateTime,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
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

#[derive(Debug, PartialEq, Serialize)]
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

    async fn lock(&self) -> Result<Option<PoolConnection<Postgres>>, Error> {
        let mut connection = self.0.pool.acquire().await?;
        // This lock spans checkpoint writes and is released even when the
        // worker deadline cancels the future or a separate worker takes over.
        connection.close_on_drop();
        let identity = format!(
            "stripe.payment-reconciliation:{}:{}",
            self.0.environment,
            self.0.merchant().ok_or(Error::Disabled)?
        );
        let acquired: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_lock(hashtextextended($1,0))")
                .bind(identity)
                .fetch_one(&mut *connection)
                .await?;
        Ok(acquired.then_some(connection))
    }

    async fn run(&self) -> Result<(), Error> {
        let Some(_lock) = self.lock().await? else {
            return Ok(());
        };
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
        self.scan_locked(Window {
            start,
            end: start + Duration::days(3),
        })
        .await
    }

    #[cfg(test)]
    async fn scan(&self, window: Window) -> Result<(), Error> {
        let Some(_lock) = self.lock().await? else {
            return Ok(());
        };
        self.scan_locked(window).await
    }

    async fn scan_locked(&self, window: Window) -> Result<(), Error> {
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
            refund_charges,
            pending_refunds,
            terminal_refunds,
        } = provider.list_facts(window, Some(window.start)).await?;
        let revisits: Vec<String> = sqlx::query_scalar(
            "WITH cursor AS (
                 SELECT COALESCE((
                     SELECT dispute_cursor FROM payment_reconciliation_runs
                     WHERE environment=$1 AND merchant=$2 AND window_end<$3
                     ORDER BY window_end DESC LIMIT 1
                 ), '') AS after_id
             ), latest AS (
                 SELECT DISTINCT ON (dispute_id) dispute_id,status
                 FROM stripe_dispute_revisions
                 WHERE environment=$1 AND merchant=$2
                 ORDER BY dispute_id,provider_time DESC,
                          (status IN ('won','lost','withdrawn','prevented')) DESC,event_id
             )
             SELECT dispute_id FROM latest,cursor WHERE status IN ('open','inquiry')
             ORDER BY (dispute_id<=after_id),dispute_id LIMIT 100",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .bind(window.end)
        .fetch_all(pool)
        .await?;
        // Use the same scope before and after lookups, including old captures
        // selected by refunds even when their charge was outside the list window.
        let scope = LocalScope {
            charges: remote
                .keys()
                .filter(|key| key.0 == "charge")
                .map(|key| key.1.clone())
                .collect(),
            refunds: remote
                .keys()
                .filter(|key| key.0 == "refund")
                .map(|key| key.1.clone())
                .chain(refund_charges.iter().cloned())
                .collect(),
            disputes: remote
                .keys()
                .filter(|key| key.0 == "dispute")
                .map(|key| key.1.clone())
                .chain(revisits.iter().cloned())
                .collect(),
        };
        let local = local_facts(pool, &provider.environment, merchant, window, &scope).await?;
        let mut lookups = BTreeSet::new();
        lookups.extend(
            local
                .keys()
                .filter(|key| !remote.contains_key(*key))
                .cloned(),
        );
        lookups.extend(refund_charges.iter().map(|id| ("refund", id.clone())));
        for (key, observation) in &remote {
            // Reconfirm disagreements with the current ledger. A captured
            // charge, cumulative refund or dispute status in a list page may
            // have been observed before the corresponding local activity.
            if key.0 != "payout"
                && local.get(key).map(|value| &value.fact) != Some(&observation.fact)
            {
                lookups.insert(key.clone());
            }
        }
        self.confirm(
            Checkpoint::new(provider, window.start)?,
            &local,
            &mut remote,
            lookups,
            &refund_charges,
        )
        .await?;

        let discrepancies = compare(&local, &remote)?;
        let digest = evidence_digest(&(
            &local.iter().collect::<Vec<_>>(),
            &remote.iter().collect::<Vec<_>>(),
        ))?;

        let mut tx = pool.begin().await?;
        // A concurrent webhook can advance the ledger during the provider
        // reads. If the cut moved, only observations for the new cut can
        // confirm a discrepancy on retry.
        if local_facts(&mut *tx, &provider.environment, merchant, window, &scope).await? != local {
            return Err(Error::Unavailable);
        }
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

    async fn confirm(
        &self,
        checkpoint: Checkpoint<'_>,
        local: &BTreeMap<Key, Local>,
        remote: &mut BTreeMap<Key, Remote>,
        lookups: BTreeSet<Key>,
        refund_charges: &BTreeSet<String>,
    ) -> Result<(), Error> {
        let resources = lookups
            .iter()
            .map(|key| {
                // Only reuse results read against this exact local observation.
                // Older list pages and pre-upgrade point reads remain collection
                // evidence, but cannot prove a disagreement with a newer ledger.
                let cut = evidence_digest(&local.get(key))?;
                Ok(format!("confirm:{}:{}:{cut}", key.0, key.1))
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let mut cached = checkpoint.records::<Option<Remote>>(&resources).await?;
        let mut pending = Vec::new();
        let mut legacy_keys = Vec::new();
        for (key, resource) in lookups.into_iter().zip(resources) {
            let required_refund = key.0 == "refund" && refund_charges.contains(&key.1);
            match cached.remove(&resource) {
                Some(fact) if !required_refund || fact.is_some() => {
                    replace_observation(remote, key, fact);
                    continue;
                }
                Some(_) => checkpoint.discard(&resource).await?,
                None => {}
            }
            if !required_refund && !remote.contains_key(&key) {
                legacy_keys.push(format!("lookup:{}:{}", key.0, key.1));
            }
            pending.push((key, resource));
        }
        let mut legacy = checkpoint.records::<Option<Remote>>(&legacy_keys).await?;
        pending.retain(|(key, _)| {
            // An older point read can resolve a matching record, but it has no
            // local cut and cannot confirm a discrepancy.
            if let Some(Some(fact)) = legacy.remove(&format!("lookup:{}:{}", key.0, key.1))
                && local.get(key).is_some_and(|value| value.fact == fact.fact)
            {
                remote.insert(key.clone(), fact);
                return false;
            }
            true
        });
        for batch in pending.chunks(provider::LOOKUP_BATCH) {
            let mut tasks = tokio::task::JoinSet::new();
            for (key, resource) in batch {
                let key = key.clone();
                let resource = resource.clone();
                let provider = self.0.clone();
                tasks.spawn(async move {
                    let fact = provider.lookup_fact(&key).await;
                    (key, resource, fact)
                });
            }
            while let Some(result) = tasks.join_next().await {
                let (key, resource, fact) = result.map_err(|_| Error::Unavailable)?;
                let fact = fact?;
                if key.0 == "refund" && refund_charges.contains(&key.1) && fact.is_none() {
                    return Err(Error::Unavailable);
                }
                checkpoint.record(&resource, &fact).await?;
                replace_observation(remote, key, fact);
            }
        }
        Ok(())
    }
}

impl oteryn_db::outbox::Cleanup for Reconciliation {
    fn clean(&self) -> oteryn_db::outbox::CleanupFuture<'_> {
        Box::pin(async { self.run().await.map_err(|error| error.to_string()) })
    }
}

fn replace_observation(remote: &mut BTreeMap<Key, Remote>, key: Key, fact: Option<Remote>) {
    if let Some(fact) = fact {
        remote.insert(key, fact);
    } else {
        remote.remove(&key);
    }
}

struct LocalScope {
    charges: Vec<String>,
    refunds: Vec<String>,
    disputes: Vec<String>,
}

async fn local_facts<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    environment: &str,
    merchant: &str,
    window: Window,
    scope: &LocalScope,
) -> Result<BTreeMap<Key, Local>, Error> {
    let rows: Vec<LocalRow> = sqlx::query_as(include_str!("reconciliation/local.sql"))
        .bind(environment)
        .bind(merchant)
        .bind(window.start)
        .bind(window.end)
        .bind(&scope.charges)
        .bind(&scope.refunds)
        .bind(&scope.disputes)
        .fetch_all(executor)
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
