use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{Fact, Key, Phase, Remote, StripeProvider, Window};
use crate::{Error, stripe::webhook::stripe_id};

const PAGE_SIZE: usize = 50;
pub(super) const MAX_LOOKUPS: i64 = 8;

#[derive(Deserialize)]
pub(super) struct List<T> {
    pub data: Vec<T>,
    pub has_more: bool,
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

#[derive(Deserialize)]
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
pub(super) struct BalanceTransaction {
    pub id: String,
    amount: i64,
    fee: i64,
    pub net: i64,
    currency: String,
    source: Option<String>,
}

pub(super) struct FactPage {
    pub references: Vec<String>,
    pub has_more: bool,
    pub facts: BTreeMap<Key, Remote>,
}

impl BalanceTransaction {
    pub(super) fn is_component(&self, payout: &Fact) -> bool {
        Some(&self.id) != payout.binding.as_ref()
    }

    pub(super) fn valid(&self, payout: &Fact) -> bool {
        self.currency.eq_ignore_ascii_case(&payout.currency)
            && self.amount.checked_sub(self.fee) == Some(self.net)
            && (self.is_component(payout) || self.net == -payout.amount)
    }
}

impl StripeProvider {
    async fn page<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        params: &[(&str, &str)],
        id: impl Fn(&T) -> &str,
        prefix: &str,
        after: Option<&str>,
    ) -> Result<List<T>, Error> {
        // Each listed refund can require another request for its capture.
        let limit = if endpoint == "refunds" {
            MAX_LOOKUPS as usize
        } else {
            PAGE_SIZE
        };
        let query = {
            let mut form = form_urlencoded::Serializer::new(String::new());
            form.extend_pairs(params.iter().copied());
            form.append_pair("limit", &limit.to_string());
            if let Some(cursor) = after {
                form.append_pair("starting_after", cursor);
            }
            form.finish()
        };
        let page: List<T> = self.get(&format!("{endpoint}?{query}")).await?;
        let mut seen = BTreeSet::new();
        if page.data.len() > limit
            || (page.has_more && page.data.is_empty())
            || page.data.iter().any(|item| {
                let reference = id(item);
                !stripe_id(reference, prefix) || Some(reference) == after || !seen.insert(reference)
            })
        {
            return Err(Error::Unavailable);
        }
        Ok(page)
    }

    pub(super) async fn list_facts(
        &self,
        window: Window,
        phase: Phase,
        after: Option<&str>,
    ) -> Result<FactPage, Error> {
        let start = window.start.unix_timestamp().to_string();
        let end = window.end.unix_timestamp().to_string();
        let created = [
            ("created[gte]", start.as_str()),
            ("created[lt]", end.as_str()),
        ];
        let mut facts = BTreeMap::new();
        let (references, has_more) = match phase {
            Phase::Charges => {
                let page = self
                    .page("charges", &created, |row: &Charge| &row.id, "ch_", after)
                    .await?;
                let mut references = Vec::new();
                for charge in page.data {
                    if let Some(fact) = self.charge_fact(&charge, "charge")? {
                        facts.insert(("charge", charge.id.clone()), fact);
                    }
                    references.push(charge.id);
                }
                (references, page.has_more)
            }
            Phase::Refunds => {
                let page = self
                    .page("refunds", &created, |row: &Refund| &row.id, "re_", after)
                    .await?;
                let mut keys = BTreeSet::new();
                let mut references = Vec::new();
                for refund in page.data {
                    if refund.status == "succeeded" {
                        let charge = refund.charge.ok_or(Error::Unavailable)?;
                        keys.insert(("refund", charge));
                    }
                    references.push(refund.id);
                }
                // The ledger compares cumulative principal, including refunds on older charges.
                let count = keys.len();
                facts = self.lookup_facts(keys).await?;
                if facts.len() != count {
                    return Err(Error::Unavailable);
                }
                (references, page.has_more)
            }
            Phase::Disputes => {
                let page = self
                    .page("disputes", &created, |row: &Dispute| &row.id, "dp_", after)
                    .await?;
                let mut references = Vec::new();
                for dispute in page.data {
                    let id = dispute.id.clone();
                    facts.insert(("dispute", id.clone()), self.dispute_fact(dispute)?);
                    references.push(id);
                }
                (references, page.has_more)
            }
            Phase::Payouts => {
                // Arrival date keeps slow payouts in scope even if created earlier.
                let arrival = [
                    ("arrival_date[gte]", start.as_str()),
                    ("arrival_date[lt]", end.as_str()),
                    ("status", "paid"),
                ];
                let page = self
                    .page("payouts", &arrival, |row: &Payout| &row.id, "po_", after)
                    .await?;
                let mut references = Vec::new();
                for payout in page.data {
                    let id = payout.id.clone();
                    facts.insert(("payout", id.clone()), self.payout_fact(payout)?);
                    references.push(id);
                }
                (references, page.has_more)
            }
            Phase::Statements | Phase::Local => return Err(Error::InvalidInput),
        };
        Ok(FactPage {
            references,
            has_more,
            facts,
        })
    }

    pub(super) async fn lookup_facts(
        &self,
        keys: impl IntoIterator<Item = Key>,
    ) -> Result<BTreeMap<Key, Remote>, Error> {
        let mut lookups = tokio::task::JoinSet::new();
        for key in keys {
            let provider = self.clone();
            lookups.spawn(async move {
                let fact = provider.lookup_fact(&key).await?;
                Ok::<_, Error>((key, fact))
            });
        }
        let mut facts = BTreeMap::new();
        while let Some(lookup) = lookups.join_next().await {
            let (key, fact) = lookup.map_err(|_| Error::Unavailable)??;
            if let Some(fact) = fact {
                facts.insert(key, fact);
            }
        }
        Ok(facts)
    }

    pub(super) async fn statement_page(
        &self,
        payout: &str,
        after: Option<&str>,
    ) -> Result<List<BalanceTransaction>, Error> {
        self.page(
            "balance_transactions",
            &[("payout", payout)],
            |row: &BalanceTransaction| &row.id,
            "txn_",
            after,
        )
        .await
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

    fn payout_fact(&self, payout: Payout) -> Result<Remote, Error> {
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
        Ok(Remote {
            fact,
            statement: None,
        })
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
