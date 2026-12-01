use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use time::OffsetDateTime;

use super::{
    Fact, Key, PayoutStatement, ProviderFacts, Remote, StripeProvider, Window,
    checkpoint::Checkpoint, evidence_digest,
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
    async fn paged<T: DeserializeOwned + Serialize + Send + Sync>(
        &self,
        endpoint: &str,
        params: &[(&str, &str)],
        identify: impl Fn(&T) -> Result<&str, Error>,
        prefix: &str,
        checkpoint: Option<Checkpoint<'_>>,
    ) -> Result<Vec<T>, Error> {
        let mut rows = Vec::new();
        let mut seen = BTreeSet::new();
        let mut cursor: Option<String> = None;
        let mut limit = PAGE_SIZE;
        let base = {
            let mut form = form_urlencoded::Serializer::new(String::new());
            form.extend_pairs(params.iter().copied());
            format!("{endpoint}?{}&limit=", form.finish())
        };
        let (mut pages, mut reductions) = if let Some(checkpoint) = checkpoint {
            let pages = checkpoint.pages(&base);
            let reductions = format!("limit:{base}");
            let reductions = checkpoint.pages(&reductions);
            tokio::try_join!(pages, reductions)?
        } else {
            Default::default()
        };
        loop {
            let mut resource = format!("{base}{limit}");
            if let Some(cursor) = &cursor {
                // Validated Stripe IDs need no percent encoding.
                resource.push_str("&starting_after=");
                resource.push_str(cursor);
            }
            let reduction = format!("limit:{resource}");
            if reductions.remove(&reduction).is_some() {
                if limit == 1 {
                    return Err(Error::Unavailable);
                }
                limit /= 2;
                continue;
            }
            let (page, persist): (List<T>, _) = match pages.remove(&resource) {
                Some(page) => match serde_json::from_value(page) {
                    Ok(page) => (page, false),
                    Err(_) => {
                        if let Some(checkpoint) = checkpoint {
                            checkpoint.discard(&resource).await?;
                        }
                        return Err(Error::Unavailable);
                    }
                },
                None => match self
                    .request_with_status("GET", &resource, None, String::new())
                    .await
                {
                    Ok(page) => (page, true),
                    Err(Error::ProviderResponseTooLarge) if limit > 1 => {
                        if let Some(checkpoint) = checkpoint {
                            checkpoint.record(&reduction, &true).await?;
                        }
                        limit /= 2;
                        continue;
                    }
                    Err(Error::ProviderResponseTooLarge | Error::NotFound) => {
                        return Err(Error::Unavailable);
                    }
                    Err(error) => return Err(error),
                },
            };
            let valid = page.data.len() <= limit
                && (!page.has_more || !page.data.is_empty())
                && page.data.iter().all(|item| {
                    identify(item).is_ok_and(|reference| {
                        stripe_id(reference, prefix) && seen.insert(reference.to_owned())
                    })
                });
            if !valid {
                if !persist && let Some(checkpoint) = checkpoint {
                    // Older workers staged pages before validating monetary
                    // fields. Discard just the invalid page and retry it.
                    checkpoint.discard(&resource).await?;
                }
                return Err(Error::Unavailable);
            }
            if persist && let Some(checkpoint) = checkpoint {
                // Advance the durable observation only after checking the page,
                // including continuation and uniqueness against earlier pages.
                checkpoint.record(&resource, &page).await?;
            }
            cursor = page
                .data
                .last()
                .map(&identify)
                .transpose()?
                .map(str::to_owned);
            rows.extend(page.data);
            if !page.has_more {
                return Ok(rows);
            }
        }
    }

    pub(super) async fn list_facts(
        &self,
        window: Window,
        checkpoint: Option<OffsetDateTime>,
    ) -> Result<ProviderFacts, Error> {
        let checkpoint = checkpoint
            .map(|start| Checkpoint::new(self, start))
            .transpose()?;
        let start = window.start.unix_timestamp().to_string();
        let end = window.end.unix_timestamp().to_string();
        let created = [
            ("created[gte]", start.as_str()),
            ("created[lt]", end.as_str()),
        ];
        let charges = self.paged(
            "charges",
            &created,
            |row: &Charge| {
                self.charge_fact(row, "charge")?;
                self.charge_fact(row, "refund")?;
                Ok(&row.id)
            },
            "ch_",
            checkpoint,
        );
        let refunds = self.paged(
            "refunds",
            &created,
            |row: &Refund| {
                if matches!(
                    row.status,
                    RefundStatus::Succeeded | RefundStatus::Pending | RefundStatus::RequiresAction
                ) && !row.charge.as_deref().is_some_and(|id| stripe_id(id, "ch_"))
                {
                    return Err(Error::Unavailable);
                }
                Ok(&row.id)
            },
            "re_",
            checkpoint,
        );
        let disputes = self.paged(
            "disputes",
            &created,
            |row: &Dispute| {
                self.dispute_fact(row)?;
                Ok(&row.id)
            },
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
            |row: &Payout| {
                self.paid_payout_fact(row)?;
                Ok(&row.id)
            },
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
        let mut refreshed_charges = BTreeSet::new();
        if let Some(checkpoint) = checkpoint {
            let outstanding: Vec<(String, String)> = sqlx::query_as(
                "SELECT refund_id,capture_id FROM stripe_reconciliation_pending_refunds
                 WHERE environment=$1 AND merchant=$2 ORDER BY refund_id",
            )
            .bind(&self.environment)
            .bind(self.merchant().ok_or(Error::Disabled)?)
            .fetch_all(&self.pool)
            .await?;
            let resources: Vec<_> = outstanding
                .iter()
                .map(|(id, capture)| format!("refresh:pending_refund:{id}:{capture}"))
                .collect();
            let mut cached = checkpoint.records::<Refund>(&resources).await?;
            for ((id, capture), resource) in outstanding.into_iter().zip(resources) {
                if !stripe_id(&id, "re_") || !stripe_id(&capture, "ch_") {
                    return Err(Error::Unavailable);
                }
                let refund = match cached.remove(&resource) {
                    Some(refund) => refund,
                    None => {
                        let refund = self
                            .lookup::<Refund>("refunds", &id)
                            .await?
                            .ok_or(Error::Unavailable)?;
                        if refund.id != id || refund.charge.as_deref() != Some(&capture) {
                            return Err(Error::Unavailable);
                        }
                        checkpoint.record(&resource, &refund).await?;
                        refund
                    }
                };
                if matches!(refund.status, RefundStatus::Succeeded) {
                    refreshed_charges.insert(capture);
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
            if !refreshed_charges.contains(&charge.id)
                && refund_charges.contains(&charge.id)
                && let Some(fact) = self.charge_fact(charge, "refund")?
            {
                refund_charges.remove(&charge.id);
                facts.insert(("refund", charge.id.clone()), fact);
            }
        }
        // These charge totals are read after taking the local evidence cut.
        // That also covers successful pending refunds on an already listed charge.
        if checkpoint.is_none() {
            for charge in &refund_charges {
                let key = ("refund", charge.clone());
                let fact = self.lookup_fact(&key).await?.ok_or(Error::Unavailable)?;
                facts.insert(key, fact);
            }
        }
        for dispute in disputes {
            facts.insert(
                ("dispute", dispute.id.clone()),
                self.dispute_fact(&dispute)?,
            );
        }
        let resources: Vec<_> = payouts
            .iter()
            .map(|payout| format!("payout-fact:{}", payout.id))
            .collect();
        let mut cached = if let Some(checkpoint) = checkpoint {
            checkpoint.records::<Option<Remote>>(&resources).await?
        } else {
            BTreeMap::new()
        };
        for (payout, resource) in payouts.into_iter().zip(resources) {
            let id = payout.id.clone();
            let fact = match cached.remove(&resource) {
                Some(fact) => fact,
                None => {
                    let fact = self.reconcile_payout(payout, checkpoint).await?;
                    if let Some(checkpoint) = checkpoint {
                        checkpoint.record(&resource, &fact).await?;
                    }
                    fact
                }
            };
            if let Some(fact) = fact {
                facts.insert(("payout", id), fact);
            }
        }
        Ok(ProviderFacts {
            facts,
            refund_charges,
            pending_refunds,
            terminal_refunds,
        })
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
                Ok(Some(self.dispute_fact(&dispute)?))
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

    fn dispute_fact(&self, dispute: &Dispute) -> Result<Remote, Error> {
        if dispute.livemode != self.live || !stripe_id(&dispute.charge, "ch_") {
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

    async fn reconcile_payout(
        &self,
        payout: Payout,
        checkpoint: Option<Checkpoint<'_>>,
    ) -> Result<Option<Remote>, Error> {
        let id = payout.id.clone();
        let fact = self.payout_fact(payout, checkpoint).await?;
        if checkpoint.is_none()
            || fact
                .statement
                .as_ref()
                .is_some_and(|statement| statement.net == Some(fact.fact.amount))
        {
            return Ok(Some(fact));
        }

        // Stripe can finish an automatic statement, or fail a paid payout,
        // after the list page was staged. Confirm the payout before reporting it.
        let payout = self
            .lookup::<Payout>("payouts", &id)
            .await?
            .ok_or(Error::Unavailable)?;
        if payout.id != id || payout.livemode != self.live {
            return Err(Error::Unavailable);
        }
        match payout.status.as_str() {
            "paid" => Ok(Some(self.payout_fact(payout, checkpoint).await?)),
            "failed" | "canceled" => Ok(None),
            _ => Err(Error::Unavailable),
        }
    }

    fn paid_payout_fact(&self, payout: &Payout) -> Result<Fact, Error> {
        if payout.livemode != self.live || payout.status != "paid" {
            return Err(Error::Unavailable);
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
        Ok(fact)
    }

    async fn payout_fact(
        &self,
        payout: Payout,
        checkpoint: Option<Checkpoint<'_>>,
    ) -> Result<Remote, Error> {
        let fact = self.paid_payout_fact(&payout)?;
        let statement = if fact.status.as_deref() == Some("completed") {
            let mut entries = self
                .paged(
                    "balance_transactions",
                    &[("payout", &payout.id)],
                    |row: &BalanceTransaction| Ok(&row.id),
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
