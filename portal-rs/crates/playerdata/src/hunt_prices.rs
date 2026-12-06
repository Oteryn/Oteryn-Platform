//! Request-local estimates. Prices and preferences are never persisted by hunt views.
use super::{Pricing, Quote, journal::Hunt};
use crate::pricing::{
    Purpose,
    view::{Selections, ViewPrices},
};
use sqlx::PgPool;
use std::collections::BTreeMap;
use uuid::Uuid;

pub(super) struct Prices<'a> {
    chosen: BTreeMap<(bool, String), Option<Quote>>,
    fallback: &'a dyn Pricing,
}

impl<'a> Prices<'a> {
    pub async fn for_hunt(
        pool: &PgPool,
        hunt: &Hunt,
        choices: &Selections,
        fallback: &'a dyn Pricing,
        sources: &ViewPrices,
    ) -> Self {
        let mut chosen = BTreeMap::new();
        for ((supplies, item), selection) in choices {
            let present = if *supplies {
                hunt.session.supplies.contains_key(item)
            } else {
                hunt.session.loot.contains_key(item)
                    || hunt.parties.iter().any(|segment| {
                        segment
                            .ledger
                            .members
                            .values()
                            .any(|loot| loot.contains_key(item))
                    })
            };
            if present {
                let purpose = if *supplies {
                    Purpose::Supplies
                } else {
                    Purpose::Loot
                };
                let quote = sources
                    .hunt(pool, hunt.catalogue.as_ref(), item, purpose, selection)
                    .await;
                chosen.insert((*supplies, item.clone()), quote);
            }
        }
        Self { chosen, fallback }
    }
}

impl Pricing for Prices<'_> {
    fn quote(&self, item: &str, character: Uuid) -> Option<Quote> {
        self.quote_for(item, character, false)
    }

    fn quote_for(&self, item: &str, character: Uuid, supplies: bool) -> Option<Quote> {
        self.chosen
            .get(&(supplies, item.to_owned()))
            .cloned()
            .unwrap_or_else(|| self.fallback.quote_for(item, character, supplies))
    }
}
