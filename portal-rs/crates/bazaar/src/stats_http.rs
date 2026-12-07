use super::*;
use askama::Template;
use axum::{
    Router,
    extract::{Path, Query, State, rejection::QueryRejection},
    http::{StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use serde::Deserialize;
use std::sync::Arc;
use time::format_description::well_known::Rfc3339;

pub(crate) fn router<S: StatsSource + 'static>(source: S, flags: StatsFlags) -> Router {
    if !flags.enabled {
        return Router::new();
    }
    Router::new()
        .route("/{lang}/bazaar/stats", get(market::<S>))
        .route("/{lang}/bazaar/stats/estimate", get(estimate::<S>))
        .route("/{lang}/bazaar/stats/compare", get(compare::<S>))
        .with_state(Arc::new(source))
}

#[derive(Clone, Copy, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
enum Unit {
    #[default]
    Gold,
    Coins,
}

impl Unit {
    fn currency(self) -> Currency {
        match self {
            Self::Gold => Currency::Gold,
            Self::Coins => Currency::Coins,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct MarketQuery {
    world: Option<Uuid>,
    currency: Option<Unit>,
    definition: Option<String>,
    revision: Option<String>,
    attributes: Option<String>,
}

impl MarketQuery {
    fn asset(&self) -> Result<Option<StatsAsset>, Error> {
        let definition = self.definition.as_deref().unwrap_or_default();
        let revision = self.revision.as_deref().unwrap_or_default();
        let attributes = self.attributes.as_deref().unwrap_or_default();
        if definition.is_empty() && revision.is_empty() && attributes.is_empty() {
            return Ok(None);
        }
        if attributes.len() != 64 || !attributes.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(Error::InvalidInput);
        }
        let mut attributes_hash = [0; 32];
        for (i, byte) in attributes_hash.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&attributes[i * 2..i * 2 + 2], 16)
                .map_err(|_| Error::InvalidInput)?;
        }
        let asset = StatsAsset::Item {
            definition: definition.into(),
            revision: revision.into(),
            attributes_hash,
        };
        asset.validate()?;
        Ok(Some(asset))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EstimateQuery {
    listing: Option<Uuid>,
    currency: Option<Unit>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompareQuery {
    left: Option<Uuid>,
    right: Option<Uuid>,
}

#[derive(Template)]
#[template(path = "bazaar/stats.html", config = "src/characters/askama.toml")]
struct Page<'a> {
    lang: &'a str,
    view: &'static str,
    invalid: bool,
    updated: Option<String>,
    summary: Option<StatsSummary>,
    vocations: BTreeMap<u8, StatsSummary>,
    comparison: Option<CharacterComparison>,
    currency: Unit,
}

impl<'a> Page<'a> {
    fn new(lang: &'a str, view: &'static str) -> Self {
        Self {
            lang,
            view,
            invalid: false,
            updated: None,
            summary: None,
            vocations: BTreeMap::new(),
            comparison: None,
            currency: Unit::default(),
        }
    }

    fn text(&self, key: &str) -> String {
        crate::history::text(self.lang, key)
    }

    fn price(&self, price: &MarketPrice) -> String {
        let units = price.twice_units / 2;
        if price.twice_units % 2 == 0 {
            units.to_string()
        } else if self.lang == "pl" {
            format!("{units},5")
        } else {
            format!("{units}.5")
        }
    }

    fn currency_label(&self) -> &'static str {
        match self.currency {
            Unit::Gold => "gold",
            Unit::Coins => "stats-coin-units",
        }
    }

    fn skill(&self, skill: &StatsSkill) -> String {
        self.text(match skill {
            StatsSkill::Fist => "stats-fist",
            StatsSkill::Club => "stats-club",
            StatsSkill::Sword => "stats-sword",
            StatsSkill::Axe => "stats-axe",
            StatsSkill::Distance => "stats-distance",
            StatsSkill::Shielding => "stats-shielding",
            StatsSkill::Fishing => "stats-fishing",
            StatsSkill::Magic => "stats-magic",
        })
    }

    fn projection(
        &mut self,
        result: Result<Option<StatsProjection>, Error>,
        now: OffsetDateTime,
    ) -> Option<StatsProjection> {
        let projection = result.ok().flatten()?;
        if projection.observed_at <= now {
            self.updated = projection
                .observed_at
                .to_offset(time::UtcOffset::UTC)
                .format(&Rfc3339)
                .ok();
        }
        projection.validate(now).ok()?;
        Some(projection)
    }

    fn answer(self) -> Response {
        let status = if self.invalid {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::OK
        };
        let rendered = match self.render() {
            Ok(body) => (status, Html(body)).into_response(),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
        ([(header::CACHE_CONTROL, "private, no-store")], rendered).into_response()
    }

    fn bad_input(mut self) -> Response {
        self.invalid = true;
        self.answer()
    }
}

async fn market<S: StatsSource>(
    Path(lang): Path<String>,
    State(source): State<Arc<S>>,
    input: Result<Query<MarketQuery>, QueryRejection>,
) -> Response {
    if !matches!(lang.as_str(), "en" | "pl") {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut page = Page::new(&lang, "stats-market");
    let Ok(Query(input)) = input else {
        return page.bad_input();
    };
    let Ok(asset) = input.asset() else {
        return page.bad_input();
    };
    let Some(world) = input.world else {
        return if asset.is_some() || input.currency.is_some() {
            page.bad_input()
        } else {
            page.answer()
        };
    };
    if world.is_nil() {
        return page.bad_input();
    }
    page.currency = input.currency.unwrap_or_default();
    let result = source.read().await;
    if let Some(projection) = page.projection(result, OffsetDateTime::now_utc()) {
        let until = projection.observed_at;
        let from = until.saturating_sub(Duration::days(30));
        let currency = page.currency.currency();
        if let Some(asset) = asset {
            page.summary = projection
                .summary(&StatsQuery {
                    world,
                    currency,
                    asset,
                    from,
                    until,
                })
                .ok()
                .flatten();
        } else {
            page.vocations = projection
                .vocation_breakdown(world, currency, from, until)
                .unwrap_or_default();
        }
    }
    page.answer()
}

async fn estimate<S: StatsSource>(
    Path(lang): Path<String>,
    State(source): State<Arc<S>>,
    input: Result<Query<EstimateQuery>, QueryRejection>,
) -> Response {
    if !matches!(lang.as_str(), "en" | "pl") {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut page = Page::new(&lang, "stats-estimate");
    let Ok(Query(input)) = input else {
        return page.bad_input();
    };
    let Some(listing) = input.listing else {
        return if input.currency.is_some() {
            page.bad_input()
        } else {
            page.answer()
        };
    };
    if listing.is_nil() {
        return page.bad_input();
    }
    page.currency = input.currency.unwrap_or_default();
    let result = source.read().await;
    let now = OffsetDateTime::now_utc();
    if let Some(projection) = page.projection(result, now) {
        let until = projection.observed_at;
        let from = until.saturating_sub(Duration::days(30));
        page.summary = projection
            .estimate_character(listing, page.currency.currency(), from, until, now)
            .ok()
            .flatten();
    }
    page.answer()
}

async fn compare<S: StatsSource>(
    Path(lang): Path<String>,
    State(source): State<Arc<S>>,
    input: Result<Query<CompareQuery>, QueryRejection>,
) -> Response {
    if !matches!(lang.as_str(), "en" | "pl") {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut page = Page::new(&lang, "stats-compare");
    let Ok(Query(input)) = input else {
        return page.bad_input();
    };
    match (input.left, input.right) {
        (None, None) => {}
        (Some(left), Some(right)) if !left.is_nil() && !right.is_nil() && left != right => {
            let result = source.read_characters(left, right).await;
            if let Some(projection) = page.projection(result, OffsetDateTime::now_utc()) {
                page.comparison = projection.compare_characters(left, right).ok();
            }
        }
        _ => return page.bad_input(),
    }
    page.answer()
}

#[cfg(test)]
#[path = "stats_http_tests.rs"]
mod http_tests;
