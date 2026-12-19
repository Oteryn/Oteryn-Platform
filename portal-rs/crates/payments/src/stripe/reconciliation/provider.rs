use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{
    DENSE_PAGE_SIZE, Fact, Key, PageCursor, PageSource, PayoutStatement, Remote, ScanError,
    StripeProvider, Window, evidence_digest,
};
use crate::{
    Error,
    stripe::webhook::{dispute_id, stripe_id},
};

const PAGE_SIZE: usize = 50;
const MAX_REFUND_PAGES: usize = 20;
const MAX_PAGES: usize = 32;
pub(super) const MAX_LOOKUPS: usize = 64;
const REFUND_REVISITS: i64 = 8;

#[derive(Default)]
pub(super) struct RefundActivity {
    pub(super) pending: BTreeMap<String, String>,
    pub(super) terminal: BTreeMap<String, Option<String>>,
    charges: BTreeSet<String>,
    refreshed: BTreeSet<String>,
}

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
    status: String,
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

pub(super) struct Scan<'a> {
    provider: &'a StripeProvider,
    merchant: &'a str,
    window: Window,
}

impl<'a> Scan<'a> {
    pub(super) fn new(provider: &'a StripeProvider, merchant: &'a str, window: Window) -> Self {
        Self {
            provider,
            merchant,
            window,
        }
    }

    async fn read<T: DeserializeOwned + Serialize>(
        &self,
        resource: &str,
        validate: impl FnOnce(&Option<T>) -> Result<(), Error> + Send,
    ) -> Result<Option<T>, Error> {
        let provider = self.provider;
        let saved: Option<serde_json::Value> = sqlx::query_scalar(
            "SELECT evidence FROM stripe_reconciliation_readbacks
             WHERE environment=$1 AND merchant=$2 AND window_end=$3 AND resource=$4
             UNION ALL
             SELECT page FROM stripe_reconciliation_pages
             WHERE environment=$1 AND merchant=$2 AND window_start=$5 AND resource=$4
               AND observed_at > clock_timestamp()-interval '6 hours' LIMIT 1",
        )
        .bind(&provider.environment)
        .bind(self.merchant)
        .bind(self.window.end)
        .bind(resource)
        .bind(self.window.start)
        .fetch_optional(&provider.pool)
        .await?;
        if let Some(saved) = saved {
            let result = serde_json::from_value(saved).map_err(|_| Error::Unavailable)?;
            validate(&result)?;
            return Ok(result);
        }
        let result = match provider
            .request_with_status("GET", resource, None, String::new())
            .await
        {
            Ok(record) => Some(record),
            Err(Error::NotFound) => None,
            Err(error) => return Err(error),
        };
        validate(&result)?;
        let evidence = serde_json::to_value(&result).map_err(|_| Error::Unavailable)?;
        sqlx::query(
            "INSERT INTO stripe_reconciliation_readbacks(environment,merchant,window_end,resource,evidence)
             VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
        )
        .bind(&provider.environment).bind(self.merchant).bind(self.window.end).bind(resource)
        .bind(&evidence).execute(&provider.pool).await?;
        Ok(result)
    }

    async fn paged<T: DeserializeOwned + Serialize>(
        &self,
        endpoint: &str,
        params: &[(&str, &str)],
        id: impl Fn(&T) -> &str + Sync,
        prefix: &str,
    ) -> Result<Vec<T>, ScanError> {
        let mut rows = Vec::new();
        let mut seen = BTreeSet::new();
        let mut cursor: Option<String> = None;
        let mut limit = PAGE_SIZE;
        let page_budget = if endpoint == "refunds" {
            MAX_REFUND_PAGES
        } else {
            MAX_PAGES
        };
        for _ in 0..page_budget {
            let after = cursor.as_deref();
            let page = loop {
                match self
                    .list_page(endpoint, params, after, limit, |page: &List<T>| {
                        page.validate_ids(after, &id, prefix, &mut seen)
                    })
                    .await
                {
                    Err(Error::ProviderResponseTooLarge) if limit > 1 => limit /= 2,
                    Err(Error::ProviderResponseTooLarge) => return Err(Error::Unavailable.into()),
                    result => break result?,
                }
            };
            cursor = page.data.last().map(|item| id(item).to_owned());
            rows.extend(page.data);
            if !page.has_more {
                return Ok(rows);
            }
        }
        Err(ScanError::Capacity)
    }

    async fn list_page<T: DeserializeOwned + Serialize>(
        &self,
        endpoint: &str,
        params: &[(&str, &str)],
        after: Option<&str>,
        limit: usize,
        validate_ids: impl FnOnce(&List<T>) -> Result<(), Error> + Send,
    ) -> Result<List<T>, Error> {
        let query = {
            let mut form = form_urlencoded::Serializer::new(String::new());
            form.extend_pairs(params.iter().copied());
            form.append_pair("limit", &limit.to_string());
            if let Some(after) = after {
                form.append_pair("starting_after", after);
            }
            form.finish()
        };
        self.read(&format!("{endpoint}?{query}"), |page: &Option<List<T>>| {
            let page = page.as_ref().ok_or(Error::Unavailable)?;
            if page.data.len() > limit || (page.has_more && page.data.is_empty()) {
                return Err(Error::Unavailable);
            }
            validate_ids(page)
        })
        .await?
        .ok_or(Error::Unavailable)
    }

    async fn dense_page<T: DeserializeOwned + Serialize>(
        &self,
        endpoint: &str,
        params: &[(&str, &str)],
        after: Option<&str>,
        mut limit: usize,
        (id, prefix): (impl Fn(&T) -> &str + Sync, &str),
    ) -> Result<(List<T>, Option<String>), Error> {
        let page = loop {
            match self
                .list_page(endpoint, params, after, limit, |page: &List<T>| {
                    page.validate_ids(after, &id, prefix, &mut BTreeSet::new())
                })
                .await
            {
                Err(Error::ProviderResponseTooLarge) if limit > 1 => limit /= 2,
                Err(Error::ProviderResponseTooLarge) => return Err(Error::Unavailable),
                result => break result?,
            }
        };
        let next = if page.has_more {
            page.data.last().map(|row| id(row).to_owned())
        } else {
            None
        };
        Ok((page, next))
    }

    pub(super) async fn list_fact_page(
        &self,
        window: Window,
        cursor: &PageCursor,
    ) -> Result<(BTreeMap<Key, Remote>, RefundActivity, Option<String>), Error> {
        let start = window.start.unix_timestamp().to_string();
        let end = window.end.unix_timestamp().to_string();
        let created = [
            ("created[gte]", start.as_str()),
            ("created[lt]", end.as_str()),
        ];
        let arrival = [
            ("arrival_date[gte]", start.as_str()),
            ("arrival_date[lt]", end.as_str()),
            ("status", "paid"),
        ];
        let after = cursor.after.as_deref();
        let mut facts = BTreeMap::new();
        let mut refunds = RefundActivity::default();
        let next = match cursor.source {
            PageSource::Charges => {
                let (page, next) = self
                    .dense_page(
                        "charges",
                        &created,
                        after,
                        DENSE_PAGE_SIZE,
                        (|row: &Charge| &row.id, "ch_"),
                    )
                    .await?;
                for charge in page.data {
                    if let Some(fact) = self.charge_fact(&charge, "charge")? {
                        facts.insert(("charge", charge.id), fact);
                    }
                }
                next
            }
            PageSource::Refunds => {
                let (page, next) = self
                    .dense_page(
                        "refunds",
                        &created,
                        after,
                        DENSE_PAGE_SIZE,
                        (|row: &Refund| &row.id, "re_"),
                    )
                    .await?;
                refunds = self
                    .refund_activity(
                        page.data,
                        window.start == self.window.start && after.is_none(),
                    )
                    .await?;
                for charge in std::mem::take(&mut refunds.charges) {
                    let key = ("refund", charge);
                    let fact = self.lookup_fact(&key).await?.ok_or(Error::Unavailable)?;
                    facts.insert(key, fact);
                }
                next
            }
            PageSource::Disputes => {
                let (page, next) = self
                    .dense_page(
                        "disputes",
                        &created,
                        after,
                        DENSE_PAGE_SIZE,
                        (|row: &Dispute| &row.id, "dp_"),
                    )
                    .await?;
                for dispute in page.data {
                    facts.insert(
                        ("dispute", dispute.id.clone()),
                        self.dispute_fact(&dispute)?,
                    );
                }
                next
            }
            PageSource::Payouts => {
                // Each completed payout can require its own statement reads.
                let (page, next) = self
                    .dense_page(
                        "payouts",
                        &arrival,
                        after,
                        1,
                        (|row: &Payout| &row.id, "po_"),
                    )
                    .await?;
                for payout in page.data {
                    facts.insert(
                        ("payout", payout.id.clone()),
                        self.payout_fact(payout).await?,
                    );
                }
                next
            }
            PageSource::Local => return Err(Error::InvalidInput),
        };
        Ok((facts, refunds, next))
    }

    pub(super) async fn list_facts(
        &self,
        window: Window,
    ) -> Result<(BTreeMap<Key, Remote>, RefundActivity), ScanError> {
        let start = window.start.unix_timestamp().to_string();
        let end = window.end.unix_timestamp().to_string();
        let created = [
            ("created[gte]", start.as_str()),
            ("created[lt]", end.as_str()),
        ];
        let charges = self.paged("charges", &created, |row: &Charge| &row.id, "ch_");
        let refunds = self.paged("refunds", &created, |row: &Refund| &row.id, "re_");
        let disputes = self.paged("disputes", &created, |row: &Dispute| &row.id, "dp_");
        // Arrival date keeps slow payouts in scope even if created earlier.
        let arrival = [
            ("arrival_date[gte]", start.as_str()),
            ("arrival_date[lt]", end.as_str()),
            ("status", "paid"),
        ];
        let payouts = self.paged("payouts", &arrival, |row: &Payout| &row.id, "po_");
        let (charges, refunds, disputes, payouts) =
            tokio::try_join!(charges, refunds, disputes, payouts)?;

        let mut facts = BTreeMap::new();
        let mut refunds = self
            .refund_activity(refunds, window.start == self.window.start)
            .await?;
        let mut refund_charges = std::mem::take(&mut refunds.charges);
        for charge in &charges {
            if let Some(fact) = self.charge_fact(charge, "charge")? {
                facts.insert(("charge", charge.id.clone()), fact);
            }
            if !refunds.refreshed.contains(&charge.id) && refund_charges.remove(&charge.id) {
                let fact = self
                    .charge_fact(charge, "refund")?
                    .ok_or(Error::Unavailable)?;
                facts.insert(("refund", charge.id.clone()), fact);
            }
        }
        if refund_charges.len().saturating_sub(refunds.refreshed.len()) > MAX_LOOKUPS
            || payouts.len() > MAX_LOOKUPS
        {
            return Err(ScanError::Capacity);
        }
        // The ledger records cumulative refunded principal per charge. A refund
        // in the window selects its charge even when the capture is older.
        for charge in refund_charges {
            let key = ("refund", charge);
            let fact = self.lookup_fact(&key).await?.ok_or(Error::Unavailable)?;
            facts.insert(key, fact);
        }
        for dispute in disputes {
            facts.insert(
                ("dispute", dispute.id.clone()),
                self.dispute_fact(&dispute)?,
            );
        }
        for payout in payouts {
            let id = payout.id.clone();
            facts.insert(("payout", id), self.payout_fact(payout).await?);
        }
        Ok((facts, refunds))
    }

    async fn refund_activity(
        &self,
        refunds: Vec<Refund>,
        revisit: bool,
    ) -> Result<RefundActivity, Error> {
        let mut activity = RefundActivity::default();
        let mut observed: BTreeMap<_, _> = refunds
            .into_iter()
            .map(|refund| (refund.id.clone(), refund))
            .collect();
        if revisit {
            let outstanding: Vec<(String, String)> = sqlx::query_as(
                "SELECT refund_id,capture_id FROM stripe_reconciliation_pending_refunds
                 WHERE environment=$1 AND merchant=$2 ORDER BY last_checked,refund_id LIMIT $3",
            )
            .bind(&self.provider.environment)
            .bind(self.merchant)
            .bind(REFUND_REVISITS)
            .fetch_all(&self.provider.pool)
            .await?;
            for (id, capture) in outstanding {
                if !stripe_id(&id, "re_") || !stripe_id(&capture, "ch_") {
                    return Err(Error::Unavailable);
                }
                let refund: Refund = self
                    .read(&format!("refunds/{id}"), |record: &Option<Refund>| {
                        if record.as_ref().is_some_and(|refund| {
                            refund.id == id
                                && refund.charge.as_deref() == Some(&capture)
                                && refund_status(&refund.status)
                        }) {
                            Ok(())
                        } else {
                            Err(Error::Unavailable)
                        }
                    })
                    .await?
                    .ok_or(Error::Unavailable)?;
                if refund.status == "succeeded" {
                    activity.refreshed.insert(capture);
                }
                observed.insert(id, refund);
            }
        }
        for (id, refund) in observed {
            match refund.status.as_str() {
                "succeeded" => {
                    let capture = refund
                        .charge
                        .filter(|id| stripe_id(id, "ch_"))
                        .ok_or(Error::Unavailable)?;
                    activity.charges.insert(capture.clone());
                    activity.terminal.insert(id, Some(capture));
                }
                "pending" | "requires_action" => {
                    activity.pending.insert(
                        id,
                        refund
                            .charge
                            .filter(|id| stripe_id(id, "ch_"))
                            .ok_or(Error::Unavailable)?,
                    );
                }
                "failed" | "canceled" => {
                    activity.terminal.insert(id, refund.charge);
                }
                _ => return Err(Error::Unavailable),
            }
        }
        Ok(activity)
    }

    pub(super) async fn lookup_fact(&self, key: &Key) -> Result<Option<Remote>, Error> {
        let (kind, id) = key;
        match *kind {
            "charge" | "refund" if stripe_id(id, "ch_") => {
                let Some(charge) = self
                    .read(&format!("charges/{id}"), |charge: &Option<Charge>| {
                        if let Some(charge) = charge {
                            if &charge.id != id {
                                return Err(Error::Unavailable);
                            }
                            self.charge_fact(charge, kind)?;
                        }
                        Ok(())
                    })
                    .await?
                else {
                    return Ok(None);
                };
                self.charge_fact(&charge, kind)
            }
            "dispute" if dispute_id(id) => {
                let Some(dispute) = self
                    .read(&format!("disputes/{id}"), |dispute: &Option<Dispute>| {
                        if let Some(dispute) = dispute {
                            if &dispute.id != id {
                                return Err(Error::Unavailable);
                            }
                            self.dispute_fact(dispute)?;
                        }
                        Ok(())
                    })
                    .await?
                else {
                    return Ok(None);
                };
                Ok(Some(self.dispute_fact(&dispute)?))
            }
            _ => Err(Error::InvalidInput),
        }
    }

    fn charge_fact(&self, charge: &Charge, kind: &str) -> Result<Option<Remote>, Error> {
        if charge.livemode != self.provider.live || charge.amount_refunded < 0 {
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

    fn dispute_fact(&self, dispute: &Dispute) -> Result<Remote, Error> {
        if dispute.livemode != self.provider.live || !stripe_id(&dispute.charge, "ch_") {
            return Err(Error::Unavailable);
        }
        let status =
            super::super::inbox::dispute_status(&dispute.status).ok_or(Error::Unavailable)?;
        Ok(Remote {
            fact: fact(
                dispute.amount,
                &dispute.currency,
                Some(dispute.charge.clone()),
                Some(status),
            )?,
            statement: None,
        })
    }

    async fn payout_fact(&self, payout: Payout) -> Result<Remote, Error> {
        if payout.livemode != self.provider.live || payout.status != "paid" {
            return Err(Error::Unavailable);
        }
        let payout = if payout.automatic && payout.reconciliation_status == "in_progress" {
            // A saved page preserves pagination, but Stripe can finish the
            // statement before the scan uses this payout. Recheck on every attempt.
            let refreshed: Payout = match self
                .provider
                .request_with_status(
                    "GET",
                    &format!("payouts/{}", payout.id),
                    None,
                    String::new(),
                )
                .await
            {
                Ok(refreshed) => refreshed,
                Err(Error::NotFound) => return Err(Error::Unavailable),
                Err(error) => return Err(error),
            };
            if refreshed.id != payout.id
                || refreshed.livemode != self.provider.live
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
            let mut entries = match self
                .paged(
                    "balance_transactions",
                    &[("payout", &payout.id)],
                    |row: &BalanceTransaction| &row.id,
                    "txn_",
                )
                .await
            {
                Ok(entries) => entries,
                Err(ScanError::Payment(error)) => return Err(error),
                // Keep other coverage and flag this payout for review when its
                // individual statement cannot be verified within the read budget.
                Err(ScanError::Capacity) => {
                    return Ok(Remote {
                        fact,
                        statement: None,
                    });
                }
            };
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

impl<T> List<T> {
    fn validate_ids(
        &self,
        after: Option<&str>,
        id: impl Fn(&T) -> &str,
        prefix: &str,
        seen: &mut BTreeSet<String>,
    ) -> Result<(), Error> {
        for item in &self.data {
            let reference = id(item);
            let valid = match prefix {
                "dp_" => dispute_id(reference),
                _ => stripe_id(reference, prefix),
            };
            if !valid || after == Some(reference) || !seen.insert(reference.to_owned()) {
                return Err(Error::Unavailable);
            }
        }
        Ok(())
    }
}

fn refund_status(status: &str) -> bool {
    matches!(
        status,
        "succeeded" | "pending" | "requires_action" | "failed" | "canceled"
    )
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
