//! Read-only Stripe reconciliation. The only writes are observations and audit rows.
mod provider;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, types::Json};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::StripeProvider;
use crate::{Error, coin_store::audit_order};

const MAX_FACTS: usize = 4_000;
const DISPUTE_REVISITS: i64 = 8;
const DENSE_PAGE_SIZE: usize = 16;
const LOOKBACK: Duration = Duration::days(3);

#[derive(Debug, thiserror::Error)]
enum ScanError {
    #[error("Stripe reconciliation slice exceeds its capacity")]
    Capacity,
    #[error(transparent)]
    Payment(#[from] Error),
}

impl From<sqlx::Error> for ScanError {
    fn from(error: sqlx::Error) -> Self {
        Self::Payment(error.into())
    }
}
type Key = (&'static str, String);

#[derive(Clone, Copy)]
struct Window {
    start: OffsetDateTime,
    end: OffsetDateTime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum PageSource {
    Charges,
    Refunds,
    Disputes,
    Payouts,
    Local,
}

#[derive(Debug, Serialize, Deserialize)]
struct PageCursor {
    source: PageSource,
    after: Option<String>,
}

impl PageCursor {
    fn next(&self, after: Option<String>) -> Option<Self> {
        if let Some(after) = after {
            return Some(Self {
                source: self.source,
                after: Some(after),
            });
        }
        let source = match self.source {
            PageSource::Charges => PageSource::Refunds,
            PageSource::Refunds => PageSource::Disputes,
            PageSource::Disputes => PageSource::Payouts,
            PageSource::Payouts => PageSource::Local,
            PageSource::Local => return None,
        };
        Some(Self {
            source,
            after: None,
        })
    }
}

struct Slice {
    window: Window,
    range: Window,
    page: Option<PageCursor>,
}

struct Observation {
    local: BTreeMap<Key, Local>,
    remote: BTreeMap<Key, Remote>,
    dispute_after: Option<String>,
    refunds: provider::RefundActivity,
}

struct Checkpoint {
    covered_until: OffsetDateTime,
    slice_end: Option<OffsetDateTime>,
    page: Option<PageCursor>,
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
pub struct Reconciliation(pub(super) StripeProvider);

impl Reconciliation {
    pub const JOB: &str = "stripe.payment-reconciliation";

    pub fn configured(pool: PgPool, lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        if !StripeProvider::selected(&lookup) {
            return None;
        }
        let (_, provider) = StripeProvider::configured_settlement(pool, lookup)?;
        Some(Self(provider))
    }

    async fn run(&self) -> Result<(), ScanError> {
        let provider = &self.0;
        let merchant = provider.merchant().ok_or(Error::Disabled)?;
        let end: OffsetDateTime = sqlx::query_scalar(
            "SELECT COALESCE(
                 (SELECT min(window_end) FROM stripe_reconciliation_windows
                  WHERE environment=$1 AND merchant=$2),
                 (SELECT min(window_start) + interval '3 days' FROM stripe_reconciliation_pages p
                  WHERE environment=$1 AND merchant=$2 AND NOT EXISTS (
                     SELECT FROM payment_reconciliation_runs r WHERE r.environment=p.environment
                       AND r.merchant=p.merchant AND r.window_start=p.window_start)),
                 date_trunc('hour', clock_timestamp(), 'UTC') - interval '1 hour'
             )",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .fetch_one(&provider.pool)
        .await?;
        let previous = sqlx::query_as::<_, Progress>(
            "SELECT window_start,window_end,covered_until,slice_end,dispute_after,page_cursor
             FROM payment_reconciliation_runs WHERE environment=$1 AND merchant=$2
             ORDER BY window_end DESC LIMIT 1",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .fetch_optional(&provider.pool)
        .await?;
        let (slice, dispute_after) = match previous {
            Some(Progress {
                window_start,
                window_end,
                covered_until: Some(start),
                slice_end: Some(slice_end),
                dispute_after,
                page_cursor,
            }) => (
                Slice {
                    window: Window {
                        start: window_start,
                        end: window_end,
                    },
                    range: Window {
                        start,
                        end: slice_end,
                    },
                    page: page_cursor.map(|page| page.0),
                },
                dispute_after,
            ),
            Some(previous) if previous.window_end >= end => return Ok(()),
            previous => {
                let mut start = end - LOOKBACK;
                let mut dispute_after = None;
                if let Some(previous) = previous {
                    // Retain the rolling lookback for newly settled objects,
                    // and fill any longer gap from the last completed coverage.
                    start = start.min(previous.window_end);
                    dispute_after = previous.dispute_after;
                }
                let window = Window { start, end };
                let range = Window {
                    start,
                    end: end.min(start + LOOKBACK),
                };
                (
                    Slice {
                        window,
                        range,
                        page: None,
                    },
                    dispute_after,
                )
            }
        };
        match sqlx::__rt::timeout(
            std::time::Duration::from_secs(25),
            self.scan_slice(slice, dispute_after.as_deref()),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Ok(()),
        }
    }

    #[cfg(test)]
    async fn scan(&self, window: Window) -> Result<(), Error> {
        self.scan_slice(
            Slice {
                window,
                range: window,
                page: None,
            },
            None,
        )
        .await
        .map_err(|error| match error {
            ScanError::Capacity => Error::Unavailable,
            ScanError::Payment(error) => error,
        })
    }

    async fn scan_slice(&self, slice: Slice, dispute_after: Option<&str>) -> Result<(), ScanError> {
        let provider = &self.0;
        let merchant = provider.merchant().ok_or(Error::Disabled)?;
        let mut guard = provider.pool.begin().await?;
        let locked: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 64602))")
                .bind(format!("{}:{merchant}", provider.environment))
                .fetch_one(&mut *guard)
                .await?;
        if !locked {
            return Ok(());
        }

        let result = self.scan_locked_slice(slice, dispute_after, merchant).await;
        // SQLx queues rollback on drop. Wait for PostgreSQL to release the
        // advisory lock before returning, including on provider errors.
        let released = guard.rollback().await;
        result?;
        released?;
        Ok(())
    }

    async fn scan_locked_slice(
        &self,
        slice: Slice,
        dispute_after: Option<&str>,
        merchant: &str,
    ) -> Result<(), ScanError> {
        let provider = &self.0;
        if sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT FROM payment_reconciliation_runs
             WHERE environment=$1 AND merchant=$2 AND window_end=$3
               AND (COALESCE(covered_until,window_end)>$4
                    OR (slice_end IS NOT NULL AND $5 IS DISTINCT FROM slice_end)
                    OR page_cursor IS DISTINCT FROM $6))",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .bind(slice.window.end)
        .bind(slice.range.start)
        .bind(slice.range.end)
        .bind(slice.page.as_ref().map(Json))
        .fetch_one(&provider.pool)
        .await?
        {
            return Ok(());
        }

        sqlx::query(
            "INSERT INTO stripe_reconciliation_windows(environment,merchant,window_end)
             VALUES($1,$2,$3) ON CONFLICT DO NOTHING",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .bind(slice.window.end)
        .execute(&provider.pool)
        .await?;
        provider.verify_merchant(merchant).await?;
        let scan = provider::Scan::new(provider, merchant, slice.window);

        let width = (slice.range.end - slice.range.start).whole_seconds();
        let mut next_page = None;
        let evidence = if let Some(page) = &slice.page {
            let (evidence, next) = self
                .observe_page(&scan, merchant, slice.range, page, dispute_after)
                .await?;
            next_page = next;
            evidence
        } else {
            // Leave time to persist a smaller retry before the worker's
            // execution deadline cancels this attempt.
            let observed = sqlx::__rt::timeout(
                std::time::Duration::from_secs(20),
                self.observe(&scan, merchant, slice.range, dispute_after),
            )
            .await
            .unwrap_or(Err(ScanError::Capacity));
            match observed {
                Ok(evidence) => evidence,
                Err(ScanError::Capacity) => {
                    let checkpoint = if width > 1 {
                        Checkpoint {
                            covered_until: slice.range.start,
                            slice_end: Some(slice.range.start + Duration::seconds(width / 2)),
                            page: None,
                        }
                    } else {
                        // Stripe's time filters use whole seconds. A burst
                        // at one timestamp needs a provider or local cursor.
                        Checkpoint {
                            covered_until: slice.range.start,
                            slice_end: Some(slice.range.end),
                            page: Some(PageCursor {
                                source: PageSource::Charges,
                                after: None,
                            }),
                        }
                    };
                    return self
                        .save_slice(&slice, checkpoint, dispute_after, None)
                        .await;
                }
                Err(error) => return Err(error),
            }
        };
        let checkpoint = if let Some(page) = next_page {
            Checkpoint {
                covered_until: slice.range.start,
                slice_end: Some(slice.range.end),
                page: Some(page),
            }
        } else {
            let next_width = LOOKBACK.min(Duration::seconds(width.max(1) * 2));
            Checkpoint {
                covered_until: slice.range.end,
                slice_end: (slice.range.end < slice.window.end)
                    .then(|| slice.window.end.min(slice.range.end + next_width)),
                page: None,
            }
        };
        self.save_slice(
            &slice,
            checkpoint,
            evidence.dispute_after.as_deref(),
            Some(&evidence),
        )
        .await
    }

    async fn observe_page(
        &self,
        scan: &provider::Scan<'_>,
        merchant: &str,
        window: Window,
        cursor: &PageCursor,
        dispute_after: Option<&str>,
    ) -> Result<(Observation, Option<PageCursor>), ScanError> {
        let provider = &self.0;
        let lookup_only = Window {
            start: window.end,
            end: window.end,
        };
        let (local, remote, after, dispute_after, refunds) = if cursor.source == PageSource::Local {
            let position = cursor
                .after
                .as_deref()
                .map(|value| value.split_once(':').ok_or(Error::InvalidInput))
                .transpose()?;
            let activities = local_facts(
                &provider.pool,
                &provider.environment,
                merchant,
                window,
                &BTreeMap::new(),
                &[],
                Some((position, DENSE_PAGE_SIZE)),
            )
            .await?;
            let after = if activities.len() == DENSE_PAGE_SIZE {
                activities
                    .last_key_value()
                    .map(|((kind, reference), _)| format!("{kind}:{reference}"))
            } else {
                None
            };
            let revisits = if after.is_none() {
                revisit_disputes(
                    &provider.pool,
                    &provider.environment,
                    merchant,
                    dispute_after,
                )
                .await?
            } else {
                Vec::new()
            };
            let mut local = activities;
            local.extend(
                local_facts(
                    &provider.pool,
                    &provider.environment,
                    merchant,
                    lookup_only,
                    &BTreeMap::new(),
                    &revisits,
                    None,
                )
                .await?,
            );
            let mut remote = BTreeMap::new();
            for key in local.keys() {
                if let Some(fact) = scan.lookup_fact(key).await? {
                    remote.insert(key.clone(), fact);
                }
            }
            let dispute_after = if after.is_some() {
                dispute_after.map(str::to_owned)
            } else {
                revisit_cursor(&revisits)
            };
            (
                local,
                remote,
                after,
                dispute_after,
                provider::RefundActivity::default(),
            )
        } else {
            let (remote, refunds, after) = scan.list_fact_page(window, cursor).await?;
            let local = local_facts(
                &provider.pool,
                &provider.environment,
                merchant,
                lookup_only,
                &remote,
                &[],
                None,
            )
            .await?;
            (
                local,
                remote,
                after,
                dispute_after.map(str::to_owned),
                refunds,
            )
        };
        Ok((
            Observation {
                local,
                remote,
                dispute_after,
                refunds,
            },
            cursor.next(after),
        ))
    }

    async fn observe(
        &self,
        scan: &provider::Scan<'_>,
        merchant: &str,
        window: Window,
        dispute_after: Option<&str>,
    ) -> Result<Observation, ScanError> {
        let provider = &self.0;
        let pool = &provider.pool;
        let (mut remote, refunds) = scan.list_facts(window).await?;
        let revisits =
            revisit_disputes(pool, &provider.environment, merchant, dispute_after).await?;
        let local = local_facts(
            pool,
            &provider.environment,
            merchant,
            window,
            &remote,
            &revisits,
            None,
        )
        .await?;
        // Before asserting absence, check the provider by ID. Old dispute
        // revisits get a separate bounded allowance from the window.
        let absent: Vec<_> = local
            .keys()
            .filter(|key| !remote.contains_key(*key))
            .collect();
        if absent
            .iter()
            .filter(|key| key.0 != "dispute" || !revisits.contains(&key.1))
            .count()
            > provider::MAX_LOOKUPS
        {
            return Err(ScanError::Capacity);
        }
        for key in absent {
            if let Some(fact) = scan.lookup_fact(key).await? {
                remote.insert(key.clone(), fact);
            }
        }
        Ok(Observation {
            local,
            remote,
            dispute_after: revisit_cursor(&revisits),
            refunds,
        })
    }

    async fn save_slice(
        &self,
        slice: &Slice,
        checkpoint: Checkpoint,
        dispute_after: Option<&str>,
        evidence: Option<&Observation>,
    ) -> Result<(), ScanError> {
        let provider = &self.0;
        let merchant = provider.merchant().ok_or(Error::Disabled)?;
        let mut tx = provider.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let run: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO payment_reconciliation_runs AS r
                (environment,merchant,window_start,window_end,covered_until,slice_end,dispute_after,page_cursor)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8)
             ON CONFLICT (environment,merchant,window_end) DO UPDATE
               SET covered_until=EXCLUDED.covered_until,slice_end=EXCLUDED.slice_end,
                   dispute_after=EXCLUDED.dispute_after,page_cursor=EXCLUDED.page_cursor
             WHERE r.window_start=$3 AND r.covered_until=$9 AND r.slice_end=$10
               AND r.page_cursor IS NOT DISTINCT FROM $11
             RETURNING id",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .bind(slice.window.start)
        .bind(slice.window.end)
        .bind(checkpoint.covered_until)
        .bind(checkpoint.slice_end)
        .bind(dispute_after)
        .bind(checkpoint.page.as_ref().map(Json))
        .bind(slice.range.start)
        .bind(slice.range.end)
        .bind(slice.page.as_ref().map(Json))
        .fetch_optional(&mut *tx)
        .await?;
        let Some(run) = run else { return Ok(()) };
        let Some(Observation {
            local,
            remote,
            refunds,
            ..
        }) = evidence
        else {
            tx.commit().await?;
            return Ok(());
        };
        let discrepancies = compare(local, remote)?;
        let written = sqlx::query(
            "INSERT INTO stripe_reconciliation_pending_refunds AS pending
                 (environment,merchant,refund_id,capture_id,last_checked)
             SELECT $1,$2,refund_id,capture_id,clock_timestamp()
             FROM unnest($3::text[],$4::text[]) AS keys(refund_id,capture_id)
             ON CONFLICT (environment,merchant,refund_id) DO UPDATE SET last_checked=EXCLUDED.last_checked
             WHERE pending.capture_id=EXCLUDED.capture_id",
        )
        .bind(&provider.environment).bind(merchant)
        .bind(refunds.pending.keys().collect::<Vec<_>>())
        .bind(refunds.pending.values().collect::<Vec<_>>())
        .execute(&mut *tx).await?.rows_affected();
        if written != refunds.pending.len() as u64 {
            return Err(Error::Unavailable.into());
        }
        let terminal_ids: Vec<_> = refunds.terminal.keys().collect();
        let terminal_captures: Vec<_> = refunds.terminal.values().cloned().collect();
        let conflicting_terminal: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1 FROM stripe_reconciliation_pending_refunds AS pending
                JOIN unnest($3::text[],$4::text[]) AS terminal(refund_id,capture_id)
                  USING (refund_id)
                WHERE pending.environment=$1 AND pending.merchant=$2
                  AND pending.capture_id IS DISTINCT FROM terminal.capture_id
            )",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .bind(&terminal_ids)
        .bind(&terminal_captures)
        .fetch_one(&mut *tx)
        .await?;
        if conflicting_terminal {
            return Err(Error::Unavailable.into());
        }
        sqlx::query(
            "DELETE FROM stripe_reconciliation_pending_refunds
             WHERE environment=$1 AND merchant=$2 AND refund_id=ANY($3)",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .bind(&terminal_ids)
        .execute(&mut *tx)
        .await?;
        let digest = evidence_digest(&(
            &local.iter().collect::<Vec<_>>(),
            &remote.iter().collect::<Vec<_>>(),
        ))?;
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
            if slice.page.is_none() && slice.range.start == slice.window.start && slice.range.end == slice.window.end {
                "stripe.payment_reconciliation.completed"
            } else {
                "stripe.payment_reconciliation.slice_completed"
            },
            &run.to_string(),
            run,
            Value::Null,
            json!({
                "environment": provider.environment, "merchant": merchant,
                "window_start": slice.range.start.unix_timestamp(), "window_end": slice.range.end.unix_timestamp(),
                "page": slice.page,
                "local_records": local.len(), "provider_records": remote.len(),
                "discrepancies": discrepancies.len(), "new_discrepancies": inserted, "sha256": digest
            }),
        )
        .await?;
        if checkpoint.slice_end.is_none() {
            sqlx::query("DELETE FROM stripe_reconciliation_pages WHERE environment=$1 AND merchant=$2 AND window_start=$3")
                .bind(&provider.environment).bind(merchant).bind(slice.window.start)
                .execute(&mut *tx).await?;
            sqlx::query(
                "DELETE FROM stripe_reconciliation_windows
                 WHERE environment=$1 AND merchant=$2 AND window_end=$3",
            )
            .bind(&provider.environment)
            .bind(merchant)
            .bind(slice.window.end)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

impl oteryn_db::outbox::Cleanup for Reconciliation {
    fn clean(&self) -> oteryn_db::outbox::CleanupFuture<'_> {
        Box::pin(async { self.run().await.map_err(|error| error.to_string()) })
    }
}

#[derive(sqlx::FromRow)]
struct Progress {
    window_start: OffsetDateTime,
    window_end: OffsetDateTime,
    covered_until: Option<OffsetDateTime>,
    slice_end: Option<OffsetDateTime>,
    dispute_after: Option<String>,
    page_cursor: Option<Json<PageCursor>>,
}

fn revisit_cursor(revisits: &[String]) -> Option<String> {
    if revisits.len() as i64 == DISPUTE_REVISITS {
        revisits.last().cloned()
    } else {
        None
    }
}

async fn revisit_disputes(
    pool: &PgPool,
    environment: &str,
    merchant: &str,
    after: Option<&str>,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT dispute_id FROM (
            SELECT DISTINCT ON (dispute_id) dispute_id,status FROM stripe_dispute_revisions
            WHERE environment=$1 AND merchant=$2 AND dispute_id>COALESCE($3,'')
            ORDER BY dispute_id,provider_time DESC,
                     (status IN ('won','lost','withdrawn','prevented')) DESC,event_id DESC
         ) latest WHERE status IN ('open','inquiry','lost')
         ORDER BY dispute_id LIMIT $4",
    )
    .bind(environment)
    .bind(merchant)
    .bind(after)
    .bind(DISPUTE_REVISITS)
    .fetch_all(pool)
    .await
}

async fn local_facts(
    pool: &PgPool,
    environment: &str,
    merchant: &str,
    window: Window,
    remote: &BTreeMap<Key, Remote>,
    revisits: &[String],
    page: Option<(Option<(&str, &str)>, usize)>,
) -> Result<BTreeMap<Key, Local>, ScanError> {
    let references = |kind| {
        remote
            .keys()
            .filter(|key| key.0 == kind)
            .map(|key| key.1.as_str())
            .collect::<Vec<_>>()
    };
    let (after, limit) = page.unwrap_or((None, MAX_FACTS + 1));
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
        .bind(limit as i64)
        .bind(after.map(|(kind, _)| kind))
        .bind(after.map(|(_, reference)| reference))
        .fetch_all(pool)
        .await?;
    if rows.len() > MAX_FACTS {
        return Err(ScanError::Capacity);
    }
    let mut local = BTreeMap::new();
    for row in rows {
        let kind = match row.kind.as_str() {
            "charge" => "charge",
            "refund" => "refund",
            "dispute" => "dispute",
            _ => return Err(Error::InvalidInput.into()),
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
