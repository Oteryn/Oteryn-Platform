use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{Fact, Key, PayoutStatement, Remote, StripeProvider, Window, evidence_digest};
use crate::{Error, stripe::webhook::stripe_id};

const PAGE_SIZE: usize = 50;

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
    readbacks: Mutex<BTreeMap<String, serde_json::Value>>,
}

impl<'a> Scan<'a> {
    pub(super) async fn load(
        provider: &'a StripeProvider,
        merchant: &'a str,
        window: Window,
    ) -> Result<Self, Error> {
        let saved: Vec<(String, serde_json::Value)> = sqlx::query_as(
            "SELECT resource,evidence FROM stripe_reconciliation_readbacks
             WHERE environment=$1 AND merchant=$2 AND window_end=$3",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .bind(window.end)
        .fetch_all(&provider.pool)
        .await?;
        Ok(Self {
            provider,
            merchant,
            window,
            readbacks: Mutex::new(saved.into_iter().collect()),
        })
    }

    async fn read<T: DeserializeOwned + Serialize>(
        &self,
        resource: &str,
        validate: impl FnOnce(&Option<T>) -> Result<(), Error> + Send,
    ) -> Result<Option<T>, Error> {
        let provider = self.provider;
        let saved = self
            .readbacks
            .lock()
            .map_err(|_| Error::Unavailable)?
            .get(resource)
            .cloned();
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
        self.readbacks
            .lock()
            .map_err(|_| Error::Unavailable)?
            .insert(resource.to_owned(), evidence);
        Ok(result)
    }

    async fn paged<T: DeserializeOwned + Serialize>(
        &self,
        endpoint: &str,
        params: &[(&str, &str)],
        id: impl Fn(&T) -> &str + Sync,
        prefix: &str,
    ) -> Result<Vec<T>, Error> {
        let mut rows = Vec::new();
        let mut seen = BTreeSet::new();
        let mut cursor: Option<String> = None;
        loop {
            let query = {
                let mut form = form_urlencoded::Serializer::new(String::new());
                form.extend_pairs(params.iter().copied());
                form.append_pair("limit", "50");
                if let Some(cursor) = &cursor {
                    form.append_pair("starting_after", cursor);
                }
                form.finish()
            };
            let page: List<T> = self
                .read(&format!("{endpoint}?{query}"), |page: &Option<List<T>>| {
                    let page = page.as_ref().ok_or(Error::Unavailable)?;
                    if page.data.len() > PAGE_SIZE || (page.has_more && page.data.is_empty()) {
                        return Err(Error::Unavailable);
                    }
                    for item in &page.data {
                        let reference = id(item);
                        if !stripe_id(reference, prefix) || !seen.insert(reference.to_owned()) {
                            return Err(Error::Unavailable);
                        }
                    }
                    Ok(())
                })
                .await?
                .ok_or(Error::Unavailable)?;
            cursor = page.data.last().map(|item| id(item).to_owned());
            rows.extend(page.data);
            if !page.has_more {
                return Ok(rows);
            }
        }
    }

    pub(super) async fn list_facts(&self) -> Result<BTreeMap<Key, Remote>, Error> {
        let start = self.window.start.unix_timestamp().to_string();
        let end = self.window.end.unix_timestamp().to_string();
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
        let mut refund_charges = BTreeSet::new();
        for refund in refunds.into_iter().filter(|row| row.status == "succeeded") {
            let charge = refund
                .charge
                .filter(|id| stripe_id(id, "ch_"))
                .ok_or(Error::Unavailable)?;
            refund_charges.insert(charge);
        }
        for charge in &charges {
            if let Some(fact) = self.charge_fact(charge, "charge")? {
                facts.insert(("charge", charge.id.clone()), fact);
            }
            if refund_charges.remove(&charge.id) {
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
            let fact = self.lookup_fact(&key).await?.ok_or(Error::Unavailable)?;
            facts.insert(key, fact);
        }
        for dispute in disputes {
            facts.insert(("dispute", dispute.id.clone()), self.dispute_fact(dispute)?);
        }
        for payout in payouts {
            let id = payout.id.clone();
            facts.insert(("payout", id), self.payout_fact(payout).await?);
        }
        Ok(facts)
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
            "dispute" if stripe_id(id, "dp_") => {
                let Some(dispute) = self
                    .read(&format!("disputes/{id}"), |dispute: &Option<Dispute>| {
                        if dispute.as_ref().is_some_and(|dispute| &dispute.id != id) {
                            return Err(Error::Unavailable);
                        }
                        Ok(())
                    })
                    .await?
                else {
                    return Ok(None);
                };
                Ok(Some(self.dispute_fact(dispute)?))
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

    fn dispute_fact(&self, dispute: Dispute) -> Result<Remote, Error> {
        if dispute.livemode != self.provider.live || !stripe_id(&dispute.charge, "ch_") {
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

    async fn payout_fact(&self, payout: Payout) -> Result<Remote, Error> {
        if payout.livemode != self.provider.live || payout.status != "paid" {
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
