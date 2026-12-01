//! Read-only Stripe reconciliation. The only writes are observations and audit rows.
mod provider;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, types::Json};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::StripeProvider;
use crate::{Error, coin::CoinSettings, coin_store::audit_order};

type Key = (&'static str, String);

#[derive(Clone, Copy)]
struct Window {
    start: OffsetDateTime,
    end: OffsetDateTime,
}

#[derive(Debug, Default, Deserialize, PartialEq, Serialize)]
enum Cursor {
    #[default]
    Start,
    After(String),
    Done,
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct Progress {
    charges: Cursor,
    refunds: Cursor,
    disputes: Cursor,
    payouts: Cursor,
    payout_work: Vec<provider::PayoutWork>,
    refund_charges: BTreeSet<String>,
    local: Option<(String, String)>,
    local_done: bool,
}

impl Progress {
    fn done(&self) -> bool {
        self.charges == Cursor::Done
            && self.refunds == Cursor::Done
            && self.disputes == Cursor::Done
            && self.payouts == Cursor::Done
            && self.payout_work.is_empty()
            && self.refund_charges.is_empty()
            && self.local_done
    }
}

#[derive(Default)]
struct Batch {
    remote: BTreeMap<Key, Remote>,
    followups: BTreeMap<Key, bool>,
    payouts: Vec<provider::PayoutWork>,
    refund_charges: BTreeSet<String>,
    seen: Vec<(String, String)>,
}

impl Batch {
    fn merge(&mut self, other: Self) {
        self.remote.extend(other.remote);
        self.followups.extend(other.followups);
        self.payouts.extend(other.payouts);
        self.refund_charges.extend(other.refund_charges);
        self.seen.extend(other.seen);
    }
}

#[derive(sqlx::FromRow)]
struct Coverage {
    window_start: OffsetDateTime,
    window_end: OffsetDateTime,
    covered_through: Option<OffsetDateTime>,
    progress: Option<Json<Progress>>,
    revision: i64,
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
    pub const POLL_SECONDS: i32 = 60;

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
        let provider = &self.0;
        let merchant = provider.merchant().ok_or(Error::Disabled)?;
        let (end, previous): (OffsetDateTime, Option<OffsetDateTime>) = sqlx::query_as(
            "SELECT date_trunc('hour', clock_timestamp(), 'UTC') - interval '1 hour',
                COALESCE(
                    (SELECT covered_through FROM payment_reconciliation_coverage
                     WHERE environment=$1 AND merchant=$2),
                    (SELECT min(window_start) FROM payment_reconciliation_runs
                     WHERE environment=$1 AND merchant=$2)
                )",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .fetch_one(&provider.pool)
        .await?;
        sqlx::query(
            "DELETE FROM payment_reconciliation_seen WHERE ctid = ANY(ARRAY(
                SELECT s.ctid FROM payment_reconciliation_seen s
                JOIN payment_reconciliation_coverage c USING (environment, merchant)
                WHERE s.environment=$1 AND s.merchant=$2 AND s.window_end <= c.covered_through
                ORDER BY s.window_end, s.stream, s.reference LIMIT 2000
            ))",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .execute(&provider.pool)
        .await?;
        let recent = end - Duration::days(3);
        let start = previous.unwrap_or(recent);
        if start >= end {
            return Ok(());
        }
        self.scan(Window {
            start,
            end: end.min(start + Duration::days(3)),
        })
        .await
    }

    async fn scan(&self, requested: Window) -> Result<(), Error> {
        let provider = &self.0;
        let pool = &provider.pool;
        let environment = &provider.environment;
        let merchant = provider.merchant().ok_or(Error::Disabled)?;
        sqlx::query(
            "INSERT INTO payment_reconciliation_coverage
                (environment, merchant, window_start, window_end, progress)
             VALUES ($1,$2,$3,$4,$5) ON CONFLICT (environment, merchant) DO UPDATE
             SET window_start=EXCLUDED.window_start, window_end=EXCLUDED.window_end,
                 progress=EXCLUDED.progress, revision=payment_reconciliation_coverage.revision+1
             WHERE payment_reconciliation_coverage.progress IS NULL
               AND payment_reconciliation_coverage.window_end < EXCLUDED.window_end",
        )
        .bind(environment)
        .bind(merchant)
        .bind(requested.start)
        .bind(requested.end)
        .bind(Json(Progress::default()))
        .execute(pool)
        .await?;
        let Coverage {
            window_start,
            window_end,
            covered_through,
            progress,
            revision,
        } = sqlx::query_as(
            "SELECT window_start, window_end, covered_through, progress, revision
             FROM payment_reconciliation_coverage WHERE environment=$1 AND merchant=$2",
        )
        .bind(environment)
        .bind(merchant)
        .fetch_one(pool)
        .await?;
        let Some(Json(mut progress)) = progress else {
            return Ok(());
        };
        let window = Window {
            start: window_start,
            end: window_end,
        };
        provider.verify_merchant(merchant).await?;

        let due = async {
            let rows: Vec<(String, String)> = sqlx::query_as(
                "SELECT kind, reference FROM payment_reconciliation_followups
                 WHERE environment=$1 AND merchant=$2 AND checked_through < $3
                 ORDER BY checked_through, kind, reference LIMIT $4",
            )
            .bind(environment)
            .bind(merchant)
            .bind(window.end)
            .bind(provider::LOOKUP_BATCH as i64 + 1)
            .fetch_all(pool)
            .await?;
            Ok::<_, Error>(rows)
        };

        let local_done = progress.local_done;
        let local_after = progress.local.clone();
        let activity = async {
            if local_done {
                return Ok(BTreeMap::new());
            }
            local_facts(
                provider,
                window,
                &BTreeMap::new(),
                local_after.as_ref(),
                provider::LOOKUP_BATCH as i64 + 1,
                covered_through.is_none(),
            )
            .await
        };

        let (mut batch, mut local, due) =
            tokio::try_join!(provider.list_facts(window, &mut progress), activity, due)?;
        progress.local_done = local.len() <= provider::LOOKUP_BATCH;
        if !progress.local_done {
            local.pop_last();
            progress.local = local
                .last_key_value()
                .map(|((kind, id), _)| (kind.to_string(), id.clone()));
        }
        let mut watch_done = due.len() <= provider::LOOKUP_BATCH;
        let watched = due
            .into_iter()
            .take(provider::LOOKUP_BATCH)
            .map(|(kind, id)| Ok((fact_kind(&kind)?, id)))
            .collect::<Result<Vec<_>, Error>>()?;
        let watched = watched
            .into_iter()
            .filter(|key| !batch.followups.contains_key(key))
            .filter(|(kind, _)| {
                if *kind == "payout" && !batch.payouts.is_empty() {
                    watch_done = false;
                    return false;
                }
                true
            })
            .collect::<Vec<_>>();
        batch.refund_charges.append(&mut progress.refund_charges);
        let absent = local
            .keys()
            .filter(|key| {
                !batch.remote.contains_key(*key)
                    && !(key.0 == "refund" && batch.refund_charges.contains(&key.1))
                    && !watched.contains(key)
            })
            .cloned()
            .collect::<Vec<_>>();
        let enrich = provider.enrich(
            std::mem::take(&mut batch.refund_charges),
            std::mem::take(&mut batch.payouts),
        );
        let (enriched, followups, lookups) = tokio::try_join!(
            enrich,
            parallel(watched, |key| {
                let provider = provider.clone();
                async move { provider.followup(key).await }
            }),
            parallel(absent, |key| {
                let provider = provider.clone();
                async move {
                    if key.0 == "dispute" {
                        let mut observed = provider.followup(key).await?;
                        if observed.remote.is_empty() {
                            observed.followups.clear();
                        }
                        return Ok(observed);
                    }
                    let mut batch = Batch::default();
                    batch
                        .remote
                        .extend(provider.lookup_fact(&key).await?.map(|fact| (key, fact)));
                    Ok(batch)
                }
            }),
        )?;
        batch.merge(enriched);
        for followup in followups.into_iter().chain(lookups) {
            batch.merge(followup);
        }
        // Payout statements are paged separately from their enclosing list, so
        // an unfinished statement can never be compared as though it were complete.
        progress.payout_work.append(&mut batch.payouts);
        progress.refund_charges.append(&mut batch.refund_charges);
        local.extend(
            local_facts(
                provider,
                Window {
                    start: window.start,
                    end: window.start,
                },
                &batch.remote,
                None,
                i64::MAX,
                false,
            )
            .await?,
        );
        let remote = batch.remote;
        let complete = progress.done() && watch_done;
        let discrepancies = compare(&local, &remote)?;
        let digest = evidence_digest(&(
            &local.iter().collect::<Vec<_>>(),
            &remote.iter().collect::<Vec<_>>(),
        ))?;

        let mut tx = pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        // Provider reads happen outside the transaction. Only the writer still
        // holding the observed revision may publish evidence or move the cursor.
        let won = sqlx::query(
            "UPDATE payment_reconciliation_coverage SET revision=revision+1, progress=$4,
                covered_through=CASE WHEN $4 IS NULL THEN window_end ELSE covered_through END
             WHERE environment=$1 AND merchant=$2 AND revision=$3",
        )
        .bind(environment)
        .bind(merchant)
        .bind(revision)
        .bind((!complete).then_some(Json(progress)))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if won == 0 {
            return Ok(());
        }
        let (streams, seen): (Vec<_>, Vec<_>) = batch.seen.into_iter().unzip();
        let fresh = sqlx::query(
            "INSERT INTO payment_reconciliation_seen
                   (environment,merchant,window_end,stream,reference)
             SELECT $1,$2,$3,stream,reference FROM unnest($4::text[], $5::text[]) AS page(stream, reference)
             ON CONFLICT DO NOTHING",
        )
        .bind(environment).bind(merchant).bind(window.end).bind(&streams).bind(&seen)
        .execute(&mut *tx).await?.rows_affected();
        if fresh != seen.len() as u64 {
            return Err(Error::Unavailable);
        }

        let (mut kinds, mut references, mut keep) = (Vec::new(), Vec::new(), Vec::new());
        for ((kind, reference), pending) in batch.followups {
            kinds.push(kind);
            references.push(reference);
            keep.push(pending);
        }
        sqlx::query(
            "DELETE FROM payment_reconciliation_followups f
             USING unnest($3::text[], $4::text[], $5::bool[]) AS seen(kind, reference, pending)
             WHERE f.environment=$1 AND f.merchant=$2 AND f.kind=seen.kind
               AND f.reference=seen.reference AND NOT seen.pending",
        )
        .bind(environment)
        .bind(merchant)
        .bind(&kinds)
        .bind(&references)
        .bind(&keep)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO payment_reconciliation_followups (environment,merchant,kind,reference,checked_through)
             SELECT $1,$2,kind,reference,$6
             FROM unnest($3::text[], $4::text[], $5::bool[]) AS seen(kind, reference, pending)
             WHERE pending ON CONFLICT (environment,merchant,kind,reference) DO UPDATE
             SET checked_through=EXCLUDED.checked_through",
        )
        .bind(environment).bind(merchant).bind(&kinds).bind(&references).bind(&keep)
        .bind(window.end).execute(&mut *tx).await?;

        sqlx::query(
            "INSERT INTO payment_reconciliation_runs (environment, merchant, window_start, window_end)
             VALUES ($1,$2,$3,$4) ON CONFLICT DO NOTHING",
        )
        .bind(environment).bind(merchant).bind(window.start).bind(window.end)
        .execute(&mut *tx).await?;
        let run: Uuid = sqlx::query_scalar(
            "SELECT id FROM payment_reconciliation_runs WHERE environment=$1 AND merchant=$2 AND window_end=$3",
        )
        .bind(environment).bind(merchant).bind(window.end)
        .fetch_one(&mut *tx).await?;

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
            if complete { "stripe.payment_reconciliation.completed" } else { "stripe.payment_reconciliation.progressed" },
            &run.to_string(),
            run,
            Value::Null,
            json!({
                "environment": provider.environment, "merchant": merchant,
                "window_start": window.start.unix_timestamp(), "window_end": window.end.unix_timestamp(),
                "revision": revision + 1, "coverage_complete": complete,
                "local_records": local.len(), "provider_records": remote.len(),
                "discrepancies": discrepancies.len(), "new_discrepancies": inserted, "sha256": digest
            }),
        )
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

fn fact_kind(kind: &str) -> Result<&'static str, Error> {
    match kind {
        "charge" => Ok("charge"),
        "refund" => Ok("refund"),
        "dispute" => Ok("dispute"),
        "payout" => Ok("payout"),
        _ => Err(Error::InvalidInput),
    }
}

async fn parallel<I, T: Send + 'static, F>(
    items: impl IntoIterator<Item = I>,
    mut request: impl FnMut(I) -> F,
) -> Result<Vec<T>, Error>
where
    F: Future<Output = Result<T, Error>> + Send + 'static,
{
    let mut tasks = tokio::task::JoinSet::new();
    for item in items {
        tasks.spawn(request(item));
    }
    let mut output = Vec::new();
    while let Some(result) = tasks.join_next().await {
        output.push(result.map_err(|_| Error::Unavailable)??);
    }
    Ok(output)
}

async fn local_facts(
    provider: &StripeProvider,
    window: Window,
    remote: &BTreeMap<Key, Remote>,
    after: Option<&(String, String)>,
    limit: i64,
    seed_open_disputes: bool,
) -> Result<BTreeMap<Key, Local>, Error> {
    let references = |kind| {
        remote
            .keys()
            .filter(|key| key.0 == kind)
            .map(|key| key.1.as_str())
            .collect::<Vec<_>>()
    };
    let rows: Vec<LocalRow> = sqlx::query_as(include_str!("reconciliation/local.sql"))
        .bind(&provider.environment)
        .bind(provider.merchant().ok_or(Error::Disabled)?)
        .bind(window.start)
        .bind(window.end)
        .bind(references("charge"))
        .bind(references("refund"))
        .bind(references("dispute"))
        .bind(limit)
        .bind(after.map_or("", |key| key.0.as_str()))
        .bind(after.map_or("", |key| key.1.as_str()))
        .bind(seed_open_disputes)
        .fetch_all(&provider.pool)
        .await?;
    let mut local = BTreeMap::new();
    for row in rows {
        let kind = fact_kind(&row.kind)?;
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
