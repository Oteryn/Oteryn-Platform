use std::collections::BTreeSet;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{
    Batch, Cursor, Fact, Key, PayoutStatement, Progress, Remote, StripeProvider, Window,
    evidence_digest, parallel,
};
use crate::{Error, stripe::webhook::stripe_id};

const PAGE_SIZE: usize = 50;
pub(super) const LOOKUP_BATCH: usize = 8;
const LEGACY_STATEMENT_LIMIT: usize = 1_000;

#[derive(Deserialize)]
struct List<T> {
    data: Vec<T>,
    has_more: bool,
}

#[derive(Deserialize)]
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

#[derive(Deserialize)]
struct Refund {
    id: String,
    charge: Option<String>,
    status: String,
}

#[derive(Deserialize)]
struct Dispute {
    id: String,
    livemode: bool,
    charge: String,
    amount: i64,
    currency: String,
    status: String,
}

#[derive(Debug, Deserialize, Serialize)]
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

#[derive(Debug, Deserialize, Serialize)]
struct BalanceTransaction {
    id: String,
    amount: i64,
    fee: i64,
    net: i64,
    currency: String,
    source: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct PayoutWork {
    payout: Payout,
    cursor: Cursor,
    count: usize,
    total: String,
    valid: bool,
    // Keep the established evidence digest for statements that fit the old cap.
    entries: Option<Vec<BalanceTransaction>>,
    digest: String,
}

impl PayoutWork {
    fn new(payout: Payout) -> Self {
        Self {
            payout,
            cursor: Cursor::Start,
            count: 0,
            total: "0".into(),
            valid: true,
            entries: Some(Vec::new()),
            digest: String::new(),
        }
    }
}

impl StripeProvider {
    async fn page<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        params: &[(&str, &str)],
        cursor: &mut Cursor,
        limit: usize,
        id: impl Fn(&T) -> &str,
        prefix: &str,
    ) -> Result<Vec<T>, Error> {
        if *cursor == Cursor::Done {
            return Ok(Vec::new());
        }
        let query = {
            let mut form = form_urlencoded::Serializer::new(String::new());
            form.extend_pairs(params.iter().copied());
            form.append_pair("limit", &limit.to_string());
            if let Cursor::After(reference) = cursor {
                form.append_pair("starting_after", reference);
            }
            form.finish()
        };
        let page: List<T> = self.get(&format!("{endpoint}?{query}")).await?;
        if page.data.len() > limit || (page.has_more && page.data.is_empty()) {
            return Err(Error::Unavailable);
        }
        let mut seen = BTreeSet::new();
        if let Cursor::After(reference) = cursor {
            seen.insert(reference.as_str());
        }
        for item in &page.data {
            let reference = id(item);
            if !stripe_id(reference, prefix) || !seen.insert(reference) {
                return Err(Error::Unavailable);
            }
        }
        *cursor = if page.has_more {
            Cursor::After(
                page.data
                    .last()
                    .map(id)
                    .ok_or(Error::Unavailable)?
                    .to_owned(),
            )
        } else {
            Cursor::Done
        };
        Ok(page.data)
    }

    pub(super) async fn list_facts(
        &self,
        window: Window,
        progress: &mut Progress,
    ) -> Result<Batch, Error> {
        let start = window.start.unix_timestamp().to_string();
        let end = window.end.unix_timestamp().to_string();
        let created = [
            ("created[gte]", start.as_str()),
            ("created[lt]", end.as_str()),
        ];
        let arrival = [
            ("arrival_date[gte]", start.as_str()),
            ("arrival_date[lt]", end.as_str()),
        ];
        let charges = async {
            let mut rows = self
                .page(
                    "charges",
                    &created,
                    &mut progress.charges,
                    PAGE_SIZE,
                    |row: &Charge| &row.id,
                    "ch_",
                )
                .await?;
            // Sparse pages can be finished in the same batch while full pages
            // leave the cursor for the next worker invocation.
            if !rows.is_empty() && rows.len() < PAGE_SIZE {
                let next = self.page(
                    "charges",
                    &created,
                    &mut progress.charges,
                    PAGE_SIZE,
                    |row: &Charge| &row.id,
                    "ch_",
                );
                if let Ok(next) =
                    tokio::time::timeout(std::time::Duration::from_secs(1), next).await
                {
                    let mut next = next?;
                    let mut seen = BTreeSet::new();
                    if rows.iter().chain(&next).any(|row| !seen.insert(&row.id)) {
                        return Err(Error::Unavailable);
                    }
                    rows.append(&mut next);
                }
            }
            Ok(rows)
        };
        let refunds = self.page(
            "refunds",
            &created,
            &mut progress.refunds,
            LOOKUP_BATCH,
            |row: &Refund| &row.id,
            "re_",
        );
        let disputes = self.page(
            "disputes",
            &created,
            &mut progress.disputes,
            PAGE_SIZE,
            |row: &Dispute| &row.id,
            "dp_",
        );
        let payouts = async {
            let mut seen_payouts = Vec::new();
            if progress.payout_work.is_empty() {
                let rows = self
                    .page(
                        "payouts",
                        &arrival,
                        &mut progress.payouts,
                        LOOKUP_BATCH,
                        |row: &Payout| &row.id,
                        "po_",
                    )
                    .await?;
                seen_payouts.extend(
                    rows.iter()
                        .map(|payout| ("payouts".to_owned(), payout.id.clone())),
                );
                progress.payout_work = rows.into_iter().map(PayoutWork::new).collect();
            }
            Ok(seen_payouts)
        };
        let (charges, refunds, disputes, seen_payouts) =
            tokio::try_join!(charges, refunds, disputes, payouts)?;

        let mut batch = Batch {
            seen: seen_payouts,
            ..Batch::default()
        };
        let mut refund_charges = BTreeSet::new();
        for refund in refunds {
            batch.seen.push(("refunds".into(), refund.id.clone()));
            batch
                .followups
                .insert(("refund", refund.id.clone()), refund_pending(&refund));
            if let Some(charge) = refund_charge(&refund)? {
                refund_charges.insert(charge.to_owned());
            }
        }
        for charge in charges {
            batch.seen.push(("charges".into(), charge.id.clone()));
            self.observe_charge(&charge, &mut batch)?;
            if refund_charges.remove(&charge.id) {
                let fact = self
                    .charge_fact(&charge, "refund")?
                    .ok_or(Error::Unavailable)?;
                batch.remote.insert(("refund", charge.id), fact);
            }
        }
        for dispute in disputes {
            batch.seen.push(("disputes".into(), dispute.id.clone()));
            self.observe_dispute(dispute, &mut batch)?;
        }

        batch.refund_charges = refund_charges;
        batch.payouts = std::mem::take(&mut progress.payout_work);
        Ok(batch)
    }

    pub(super) async fn enrich(
        &self,
        refund_charges: BTreeSet<String>,
        payout_work: Vec<PayoutWork>,
    ) -> Result<Batch, Error> {
        let refunds = parallel(refund_charges, |id| {
            let provider = self.clone();
            async move {
                let key = ("refund", id);
                let fact = provider
                    .lookup_fact(&key)
                    .await?
                    .ok_or(Error::Unavailable)?;
                Ok((key, fact))
            }
        });
        let payouts = parallel(payout_work, |mut work| {
            let provider = self.clone();
            async move {
                let mut batch = Batch::default();
                if !provider.advance_payout(&mut work, &mut batch).await? {
                    batch.payouts.push(work);
                }
                Ok(batch)
            }
        });
        let (refunds, payouts) = tokio::try_join!(refunds, payouts)?;
        let mut batch = Batch::default();
        batch.remote.extend(refunds);
        for payout in payouts {
            batch.merge(payout);
        }
        Ok(batch)
    }

    pub(super) async fn followup(&self, key: Key) -> Result<Batch, Error> {
        let (kind, id) = &key;
        let mut batch = Batch::default();
        // A temporary absence should not evict an unresolved object.
        batch.followups.insert(key.clone(), true);
        match *kind {
            "charge" if stripe_id(id, "ch_") => {
                if let Some(charge) = self.lookup::<Charge>("charges", id).await? {
                    if &charge.id != id {
                        return Err(Error::Unavailable);
                    }
                    self.observe_charge(&charge, &mut batch)?;
                }
            }
            "refund" if stripe_id(id, "re_") => {
                if let Some(refund) = self.lookup::<Refund>("refunds", id).await? {
                    if &refund.id != id {
                        return Err(Error::Unavailable);
                    }
                    if let Some(charge) = refund_charge(&refund)? {
                        batch.refund_charges.insert(charge.to_owned());
                    }
                    batch.followups.insert(key, refund_pending(&refund));
                }
            }
            "dispute" if stripe_id(id, "dp_") => {
                if let Some(dispute) = self.lookup::<Dispute>("disputes", id).await? {
                    if &dispute.id != id {
                        return Err(Error::Unavailable);
                    }
                    self.observe_dispute(dispute, &mut batch)?;
                }
            }
            "payout" if stripe_id(id, "po_") => {
                if let Some(payout) = self.lookup::<Payout>("payouts", id).await? {
                    if &payout.id != id {
                        return Err(Error::Unavailable);
                    }
                    batch.payouts.push(PayoutWork::new(payout));
                }
            }
            _ => return Err(Error::InvalidInput),
        }
        Ok(batch)
    }

    fn observe_charge(&self, charge: &Charge, batch: &mut Batch) -> Result<(), Error> {
        let key = ("charge", charge.id.clone());
        let fact = self.charge_fact(charge, "charge")?;
        batch.followups.insert(
            key.clone(),
            fact.is_none() && matches!(charge.status.as_str(), "succeeded" | "pending"),
        );
        batch.remote.extend(fact.map(|fact| (key, fact)));
        Ok(())
    }

    fn observe_dispute(&self, dispute: Dispute, batch: &mut Batch) -> Result<(), Error> {
        let key = ("dispute", dispute.id.clone());
        let fact = self.dispute_fact(dispute)?;
        batch.followups.insert(
            key.clone(),
            matches!(fact.fact.status.as_deref(), Some("open" | "inquiry")),
        );
        batch.remote.insert(key, fact);
        Ok(())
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

    pub(super) async fn lookup_fact(&self, key: &Key) -> Result<Option<Remote>, Error> {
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

    async fn advance_payout(
        &self,
        work: &mut PayoutWork,
        batch: &mut Batch,
    ) -> Result<bool, Error> {
        let payout = &work.payout;
        if payout.livemode != self.live {
            return Err(Error::Unavailable);
        }
        let key = ("payout", payout.id.clone());
        match payout.status.as_str() {
            "paid" => {}
            "pending" | "in_transit" => {
                batch.followups.insert(key, true);
                return Ok(true);
            }
            "failed" | "canceled" => {
                batch.followups.insert(key, false);
                return Ok(true);
            }
            _ => return Err(Error::Unavailable),
        }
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
            payout.balance_transaction.clone(),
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
            let entries = self
                .page(
                    "balance_transactions",
                    &[("payout", &payout.id)],
                    &mut work.cursor,
                    PAGE_SIZE,
                    |row: &BalanceTransaction| &row.id,
                    "txn_",
                )
                .await?;
            let mut total: i128 = work.total.parse().map_err(|_| Error::Unavailable)?;
            for row in &entries {
                batch.seen.push((payout.id.clone(), row.id.clone()));
                let transfer = Some(&row.id) == fact.binding.as_ref();
                work.valid &= row.currency.eq_ignore_ascii_case(&fact.currency)
                    && row.amount.checked_sub(row.fee) == Some(row.net)
                    && (!transfer || row.net == -fact.amount);
                if !transfer {
                    work.count = work.count.checked_add(1).ok_or(Error::Unavailable)?;
                    total = total
                        .checked_add(i128::from(row.net))
                        .ok_or(Error::Unavailable)?;
                }
                work.digest = evidence_digest(&(&work.digest, row))?;
            }
            if let Some(previous) = &mut work.entries {
                if previous.len() + entries.len() <= LEGACY_STATEMENT_LIMIT {
                    previous.extend(entries);
                } else {
                    work.entries = None;
                }
            }
            work.total = total.to_string();
            if work.cursor != Cursor::Done {
                batch.followups.insert(key, true);
                return Ok(false);
            }
            let digest = if let Some(entries) = &mut work.entries {
                entries.sort_unstable_by(|left, right| left.id.cmp(&right.id));
                evidence_digest(entries)?
            } else {
                std::mem::take(&mut work.digest)
            };
            Some(PayoutStatement {
                count: work.count,
                net: if work.valid && work.count > 0 && fact.binding.is_some() {
                    i64::try_from(total).ok()
                } else {
                    None
                },
                digest,
            })
        } else {
            None
        };
        batch.followups.insert(key.clone(), status == "in_progress");
        batch.remote.insert(key, Remote { fact, statement });
        Ok(true)
    }
}

fn refund_pending(refund: &Refund) -> bool {
    matches!(refund.status.as_str(), "pending" | "requires_action")
}

fn refund_charge(refund: &Refund) -> Result<Option<&str>, Error> {
    match refund.status.as_str() {
        "succeeded" => refund
            .charge
            .as_deref()
            .filter(|id| stripe_id(id, "ch_"))
            .map(Some)
            .ok_or(Error::Unavailable),
        "pending" | "requires_action" | "failed" | "canceled" => Ok(None),
        _ => Err(Error::Unavailable),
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
