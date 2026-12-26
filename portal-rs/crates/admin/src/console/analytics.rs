//! Named economy queries and their bounded presentation columns.
use super::Error;
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Analytics {
    GoldSupply,
    GoldSourcesSinks,
    ItemSupply,
    MarketPrice,
    MarketVolume,
    NpcTrade,
    TopWealth,
}

impl Analytics {
    pub(super) const ALL: [Self; 7] = [
        Self::GoldSupply,
        Self::GoldSourcesSinks,
        Self::ItemSupply,
        Self::MarketPrice,
        Self::MarketVolume,
        Self::NpcTrade,
        Self::TopWealth,
    ];

    pub(super) const fn id(self) -> &'static str {
        match self {
            Self::GoldSupply => "gold_supply",
            Self::GoldSourcesSinks => "gold_sources_sinks",
            Self::ItemSupply => "item_supply_by_type",
            Self::MarketPrice => "market_price_series",
            Self::MarketVolume => "market_volume",
            Self::NpcTrade => "npc_trade_flow",
            Self::TopWealth => "top_wealth",
        }
    }

    pub(super) const fn filters(self) -> &'static [&'static str] {
        match self {
            Self::GoldSupply => &[],
            Self::GoldSourcesSinks => &["source"],
            Self::ItemSupply | Self::MarketPrice | Self::MarketVolume => &["item_type_id"],
            Self::NpcTrade => &["npc_type_id", "item_type_id"],
            Self::TopWealth => &["limit"],
        }
    }

    pub(super) fn params(
        self,
        form: &super::monitoring::QueryForm,
        from: &str,
        to: &str,
        grain: &str,
    ) -> Result<Value, Error> {
        let mut filters = serde_json::Map::new();
        for &key in self.filters() {
            let value = match key {
                "source" => form.source_value()?,
                "npc_type_id" => form.npc_type()?,
                "item_type_id" => form.item_type(self == Self::MarketPrice)?,
                "limit" => json!(form.limit.unwrap_or(25)),
                _ => return Err(Error::Invalid),
            };
            if !value.is_null() {
                filters.insert(key.to_owned(), value);
            }
        }
        Ok(json!({
            "query_id": self.id(), "params": filters,
            "from": from, "to": to, "grain": grain,
        }))
    }

    pub(super) const fn columns(self) -> &'static [&'static str] {
        match self {
            Self::GoldSupply => &["bucket_start", "gold"],
            Self::GoldSourcesSinks => &["bucket_start", "source", "minted_gold", "burned_gold"],
            Self::ItemSupply => &["bucket_start", "item_type_id", "quantity"],
            Self::MarketPrice => &[
                "bucket_start",
                "item_type_id",
                "min_unit_price_gold",
                "median_unit_price_gold",
                "max_unit_price_gold",
            ],
            Self::MarketVolume => &[
                "bucket_start",
                "item_type_id",
                "gold_volume",
                "quantity",
                "trade_count",
            ],
            Self::NpcTrade => &[
                "bucket_start",
                "npc_type_id",
                "item_type_id",
                "gold_paid_to_npc",
                "gold_received_from_npc",
                "items_bought_from_npc",
                "items_sold_to_npc",
            ],
            Self::TopWealth => &["rank", "analytics_actor_id", "gold"],
        }
    }
}
