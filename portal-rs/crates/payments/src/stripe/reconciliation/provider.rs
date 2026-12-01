use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use time::OffsetDateTime;

use super::{
    Fact, Key, PayoutStatement, ProviderFacts, Remote, StripeProvider, Window, evidence_digest,
};
use crate::{Error, stripe::webhook::stripe_id};

const PAGE_SIZE: usize = 50;
pub(super) const LOOKUP_BATCH: usize = 8;

#[derive(Deserialize, Serialize)]
struct List<T> {
    data: Vec<T>,
    has_more: bool,
}

#[derive(Deserialize, Serialize)]
struct Charge {
    id: String,
    livemode: bool,
    captured: bool,
    status: String,
    payment_intent: Option<String>,
    amount_captured: i64,
    amount_refunded: i64,
    currency: String,
}

#[derive(Deserialize, Serialize)]
struct Refund {
    id: String,
    charge: Option<String>,
    status: RefundStatus,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum RefundStatus {
    Succeeded,
    Pending,
    RequiresAction,
    Failed,
    Canceled,
}

#[derive(Deserialize, Serialize)]
struct Dispute {
    id: String,
    livemode: bool,
    charge: String,
    amount: i64,
    currency: String,
    status: String,
}

#[derive(Deserialize, Serialize)]
struct Payout {
    id: String,
    livemode: bool,
    amount: i64,
    currency: String,
    status: String,
    automatic: bool,
    reconciliation_status: String,
    balance_transaction: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct BalanceTransaction {
    id: String,
    amount: i64,
    fee: i64,
    net: i64,
    currency: String,
    source: Option<String>,
}

impl StripeProvider {
    async fn paged<T: DeserializeOwned + Serialize + Send + Unpin + 'static>(
        &self,
        endpoint: &str,
        params: &[(&str, &str)],
        id: impl Fn(&T) -> &str,
        prefix: &str,
        checkpoint: Option<OffsetDateTime>,
    ) -> Result<Vec<T>, Error> {
        let mut rows = Vec::new();
        let mut seen = BTreeSet::new();
        let mut cursor: Option<String> = None;
        let mut limit = PAGE_SIZE;
        // The caller fixes the observation window (or payout ID). Keep
        // advancing through bounded responses until Stripe proves exhaustion.
        loop {
            let query = {
                let mut form = form_urlencoded::Serializer::new(String::new());
                form.extend_pairs(params.iter().copied());
                form.append_pair("limit", &limit.to_string());
                if let Some(cursor) = &cursor {
                    form.append_pair("starting_after", cursor);
                }
                form.finish()
            };
            let resource = format!("{endpoint}?{query}");
            let cached = if let Some(start) = checkpoint {
                self.reconciliation_observation(&resource, start).await?
            } else {
                None
            };
            let (page, persist): (List<T>, _) = match cached {
                Some(page) => (page, false),
                None => match self
                    .request_with_status("GET", &resource, None, String::new())
                    .await
                {
                    Ok(page) => (page, true),
                    Err(Error::ProviderResponseTooLarge) if limit > 1 => {
                        limit /= 2;
                        continue;
                    }
                    Err(Error::ProviderResponseTooLarge | Error::NotFound) => {
                        return Err(Error::Unavailable);
                    }
                    Err(error) => return Err(error),
                },
            };
            if page.data.len() > limit || (page.has_more && page.data.is_empty()) {
                return Err(Error::Unavailable);
            }
            for item in &page.data {
                let reference = id(item);
                if !stripe_id(reference, prefix) || !seen.insert(reference.to_owned()) {
                    return Err(Error::Unavailable);
                }
            }
            if persist && let Some(start) = checkpoint {
                // Advance the durable observation only after checking the page,
                // including continuation and uniqueness against earlier pages.
                self.record_reconciliation_observation(&resource, start, &page)
                    .await?;
            }
            cursor = page.data.last().map(|item| id(item).to_owned());
            rows.extend(page.data);
            if !page.has_more {
                return Ok(rows);
            }
        }
    }

    async fn record_reconciliation_observation<T: Serialize>(
        &self,
        resource: &str,
        start: OffsetDateTime,
        data: &T,
    ) -> Result<(), Error> {
        sqlx::query(
                    "INSERT INTO stripe_reconciliation_pages(environment,merchant,window_start,resource,page)
                     VALUES($1,$2,$3,$4,$5)
                     ON CONFLICT (environment,merchant,window_start,resource)
                     DO UPDATE SET page=EXCLUDED.page,observed_at=EXCLUDED.observed_at
                     WHERE stripe_reconciliation_pages.observed_at
                           <= clock_timestamp()-interval '6 hours'",
                )
                .bind(&self.environment)
                .bind(self.merchant().ok_or(Error::Disabled)?)
                .bind(start)
                .bind(resource)
                .bind(sqlx::types::Json(data))
                .execute(&self.pool)
                .await?;
        Ok(())
    }

    async fn reconciliation_observation<T: DeserializeOwned + Send + Unpin + 'static>(
        &self,
        resource: &str,
        start: OffsetDateTime,
    ) -> Result<Option<T>, Error> {
        let page: Option<sqlx::types::Json<T>> = sqlx::query_scalar(
            "SELECT page FROM stripe_reconciliation_pages
             WHERE environment=$1 AND merchant=$2 AND window_start=$3 AND resource=$4
               AND observed_at>clock_timestamp()-interval '6 hours'",
        )
        .bind(&self.environment)
        .bind(self.merchant().ok_or(Error::Disabled)?)
        .bind(start)
        .bind(resource)
        .fetch_optional(&self.pool)
        .await?;
        Ok(page.map(|page| page.0))
    }

    pub(super) async fn list_facts(
        &self,
        window: Window,
        checkpoint: Option<OffsetDateTime>,
    ) -> Result<ProviderFacts, Error> {
        let start = window.start.unix_timestamp().to_string();
        let end = window.end.unix_timestamp().to_string();
        let created = [
            ("created[gte]", start.as_str()),
            ("created[lt]", end.as_str()),
        ];
        let charges = self.paged(
            "charges",
            &created,
            |row: &Charge| &row.id,
            "ch_",
            checkpoint,
        );
        let refunds = self.paged(
            "refunds",
            &created,
            |row: &Refund| &row.id,
            "re_",
            checkpoint,
        );
        let disputes = self.paged(
            "disputes",
            &created,
            |row: &Dispute| &row.id,
            "dp_",
            checkpoint,
        );
        // Arrival date keeps slow payouts in scope even if created earlier.
        let arrival = [
            ("arrival_date[gte]", start.as_str()),
            ("arrival_date[lt]", end.as_str()),
            ("status", "paid"),
        ];
        let payouts = self.paged(
            "payouts",
            &arrival,
            |row: &Payout| &row.id,
            "po_",
            checkpoint,
        );
        let (charges, refunds, disputes, payouts) =
            tokio::try_join!(charges, refunds, disputes, payouts)?;

        let mut facts = BTreeMap::new();
        let mut refund_charges = BTreeSet::new();
        let mut pending_refunds = BTreeMap::new();
        let mut terminal_refunds = Vec::new();
        let mut observed: BTreeMap<_, _> = refunds
            .into_iter()
            .map(|refund| (refund.id.clone(), refund))
            .collect();
        let mut refreshed_charges: BTreeMap<String, Vec<String>> = BTreeMap::new();
        if let Some(start) = checkpoint {
            let outstanding: Vec<(String, String)> = sqlx::query_as(
                "SELECT refund_id,capture_id FROM stripe_reconciliation_pending_refunds
                 WHERE environment=$1 AND merchant=$2 ORDER BY refund_id",
            )
            .bind(&self.environment)
            .bind(self.merchant().ok_or(Error::Disabled)?)
            .fetch_all(&self.pool)
            .await?;
            // Save each validated refresh before the worker can hit its deadline.
            for (id, capture) in outstanding {
                let refund = self.refresh_pending_refund(&id, &capture, start).await?;
                if matches!(refund.status, RefundStatus::Succeeded) {
                    refreshed_charges
                        .entry(capture)
                        .or_default()
                        .push(id.clone());
                }
                observed.insert(id, refund);
            }
        }
        for (id, refund) in observed {
            match refund.status {
                RefundStatus::Succeeded => {
                    refund_charges.insert(
                        refund
                            .charge
                            .filter(|id| stripe_id(id, "ch_"))
                            .ok_or(Error::Unavailable)?,
                    );
                    terminal_refunds.push(id);
                }
                RefundStatus::Pending | RefundStatus::RequiresAction => {
                    let charge = refund
                        .charge
                        .filter(|id| stripe_id(id, "ch_"))
                        .ok_or(Error::Unavailable)?;
                    pending_refunds.insert(id, charge);
                }
                RefundStatus::Failed | RefundStatus::Canceled => terminal_refunds.push(id),
            }
        }
        for charge in &charges {
            if let Some(fact) = self.charge_fact(charge, "charge")? {
                facts.insert(("charge", charge.id.clone()), fact);
            }
            if !refreshed_charges.contains_key(&charge.id) && refund_charges.remove(&charge.id) {
                let fact = self
                    .charge_fact(charge, "refund")?
                    .ok_or(Error::Unavailable)?;
                facts.insert(("refund", charge.id.clone()), fact);
            }
        }
        // The ledger records cumulative refunded principal per charge. A refund
        // in the window selects its charge even when the capture is older.
        for charge in refund_charges {
            let key = ("refund", charge);
            let fact = if let Some(start) = checkpoint
                && let Some(refunds) = refreshed_charges.get(&key.1)
            {
                self.refresh_refund_charge(&key, refunds, start).await?
            } else {
                self.lookup_fact_in_window(&key, checkpoint)
                    .await?
                    .ok_or(Error::Unavailable)?
            };
            facts.insert(key, fact);
        }
        for dispute in disputes {
            facts.insert(("dispute", dispute.id.clone()), self.dispute_fact(dispute)?);
        }
        for payout in payouts {
            let id = payout.id.clone();
            facts.insert(("payout", id), self.payout_fact(payout, checkpoint).await?);
        }
        Ok(ProviderFacts {
            facts,
            pending_refunds,
            terminal_refunds,
        })
    }

    async fn refresh_pending_refund(
        &self,
        id: &str,
        capture: &str,
        start: OffsetDateTime,
    ) -> Result<Refund, Error> {
        if !stripe_id(id, "re_") || !stripe_id(capture, "ch_") {
            return Err(Error::Unavailable);
        }
        // An earlier list page can still show this refund as pending.
        let resource = format!("refresh:pending_refund:{id}:{capture}");
        if let Some(refund) = self.reconciliation_observation(&resource, start).await? {
            return Ok(refund);
        }
        let refund = self
            .lookup::<Refund>("refunds", id)
            .await?
            .ok_or(Error::Unavailable)?;
        if refund.id != id || refund.charge.as_deref() != Some(capture) {
            return Err(Error::Unavailable);
        }
        self.record_reconciliation_observation(&resource, start, &refund)
            .await?;
        Ok(refund)
    }

    async fn refresh_refund_charge(
        &self,
        key: &Key,
        refunds: &[String],
        start: OffsetDateTime,
    ) -> Result<Remote, Error> {
        // The charge must have been read after observing these refunds succeed.
        // A later retry can discover another success after a checkpoint expires.
        let resource = format!(
            "refresh:refund_charge:{}:{}",
            key.1,
            evidence_digest(&refunds)?
        );
        if let Some(fact) = self.reconciliation_observation(&resource, start).await? {
            return Ok(fact);
        }
        let fact = self.lookup_fact(key).await?.ok_or(Error::Unavailable)?;
        self.record_reconciliation_observation(&resource, start, &fact)
            .await?;
        Ok(fact)
    }

    async fn lookup<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        id: &str,
    ) -> Result<Option<T>, Error> {
        match self
            .request_with_status("GET", &format!("{endpoint}/{id}"), None, String::new())
            .await
        {
            Ok(record) => Ok(Some(record)),
            Err(Error::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) async fn lookup_fact_in_window(
        &self,
        key: &Key,
        checkpoint: Option<OffsetDateTime>,
    ) -> Result<Option<Remote>, Error> {
        let Some(start) = checkpoint else {
            return self.lookup_fact(key).await;
        };
        let resource = format!("lookup:{}:{}", key.0, key.1);
        if let Some(cached) = self.reconciliation_observation(&resource, start).await? {
            return Ok(cached);
        }
        let fact = self.lookup_fact(key).await?;
        self.record_reconciliation_observation(&resource, start, &fact)
            .await?;
        Ok(fact)
    }

    async fn lookup_fact(&self, key: &Key) -> Result<Option<Remote>, Error> {
        let (kind, id) = key;
        match *kind {
            "charge" | "refund" if stripe_id(id, "ch_") => {
                let Some(charge) = self.lookup::<Charge>("charges", id).await? else {
                    return Ok(None);
                };
                if &charge.id != id {
                    return Err(Error::Unavailable);
                }
                self.charge_fact(&charge, kind)
            }
            "dispute" if stripe_id(id, "dp_") => {
                let Some(dispute) = self.lookup::<Dispute>("disputes", id).await? else {
                    return Ok(None);
                };
                if &dispute.id != id {
                    return Err(Error::Unavailable);
                }
                Ok(Some(self.dispute_fact(dispute)?))
            }
            _ => Err(Error::InvalidInput),
        }
    }

    fn charge_fact(&self, charge: &Charge, kind: &str) -> Result<Option<Remote>, Error> {
        if charge.livemode != self.live || charge.amount_refunded < 0 {
            return Err(Error::Unavailable);
        }
        let fact = if kind == "charge" {
            if !charge.captured || charge.status != "succeeded" {
                return Ok(None);
            }
            let intent = charge.payment_intent.clone();
            if intent.as_deref().is_some_and(|id| !stripe_id(id, "pi_")) {
                return Err(Error::Unavailable);
            }
            fact(charge.amount_captured, &charge.currency, intent, None)?
        } else {
            if charge.amount_refunded == 0 {
                return Ok(None);
            }
            fact(charge.amount_refunded, &charge.currency, None, None)?
        };
        Ok(Some(Remote {
            fact,
            statement: None,
        }))
    }

    fn dispute_fact(&self, dispute: Dispute) -> Result<Remote, Error> {
        if dispute.livemode != self.live || !stripe_id(&dispute.charge, "ch_") {
            return Err(Error::Unavailable);
        }
        let status =
            super::super::inbox::dispute_status(&dispute.status).ok_or(Error::Unavailable)?;
        Ok(Remote {
            fact: fact(
                dispute.amount,
                &dispute.currency,
                Some(dispute.charge),
                Some(status),
            )?,
            statement: None,
        })
    }

    async fn payout_fact(
        &self,
        payout: Payout,
        checkpoint: Option<OffsetDateTime>,
    ) -> Result<Remote, Error> {
        if payout.livemode != self.live || payout.status != "paid" {
            return Err(Error::Unavailable);
        }
        let payout = if payout.automatic && payout.reconciliation_status == "in_progress" {
            // A checkpoint preserves pagination, but Stripe can finish the
            // statement before the scan uses this payout. Recheck on every attempt.
            let refreshed = self
                .lookup::<Payout>("payouts", &payout.id)
                .await?
                .ok_or(Error::Unavailable)?;
            if refreshed.id != payout.id
                || refreshed.livemode != self.live
                || refreshed.status != "paid"
                || !refreshed.automatic
            {
                return Err(Error::Unavailable);
            }
            refreshed
        } else {
            payout
        };
        let status = match (payout.automatic, payout.reconciliation_status.as_str()) {
            (false, _) => "manual",
            (true, "completed") => "completed",
            (true, "in_progress") => "in_progress",
            (true, "not_applicable") => "not_applicable",
            _ => return Err(Error::Unavailable),
        };
        let fact = fact(
            payout.amount,
            &payout.currency,
            payout.balance_transaction,
            Some(status),
        )?;
        if fact
            .binding
            .as_deref()
            .is_some_and(|id| !stripe_id(id, "txn_"))
        {
            return Err(Error::Unavailable);
        }
        let statement = if status == "completed" {
            let mut entries = self
                .paged(
                    "balance_transactions",
                    &[("payout", &payout.id)],
                    |row: &BalanceTransaction| &row.id,
                    "txn_",
                    checkpoint,
                )
                .await?;
            // Exclude the payout transfer itself from the component total if
            // Stripe includes it, and verify its direction and amount.
            entries.sort_unstable_by(|left, right| left.id.cmp(&right.id));
            let components = entries
                .iter()
                .filter(|row| Some(&row.id) != fact.binding.as_ref());
            let count = components.clone().count();
            let valid = count > 0
                && fact.binding.is_some()
                && entries.iter().all(|row| {
                    row.currency.eq_ignore_ascii_case(&fact.currency)
                        && row.amount.checked_sub(row.fee) == Some(row.net)
                        && (Some(&row.id) != fact.binding.as_ref() || row.net == -fact.amount)
                });
            let net = valid
                .then(|| components.map(|row| i128::from(row.net)).sum::<i128>())
                .and_then(|sum| i64::try_from(sum).ok());
            Some(PayoutStatement {
                count,
                net,
                digest: evidence_digest(&entries)?,
            })
        } else {
            None
        };
        Ok(Remote { fact, statement })
    }
}

fn fact(
    amount: i64,
    currency: &str,
    binding: Option<String>,
    status: Option<&str>,
) -> Result<Fact, Error> {
    if amount <= 0
        || currency.len() != 3
        || !currency.bytes().all(|byte| byte.is_ascii_alphabetic())
    {
        return Err(Error::Unavailable);
    }
    Ok(Fact {
        amount,
        currency: currency.to_ascii_uppercase(),
        binding,
        status: status.map(str::to_owned),
    })
}
