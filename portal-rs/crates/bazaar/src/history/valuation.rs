use super::Search;
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    Currency, Error,
    stats::{LEVEL_BANDS, band_bounds, character_valuation},
};
use time::{Date, Duration, OffsetDateTime};

impl Search {
    pub(super) fn cohort(&self) -> Result<Option<Cohort>, Error> {
        match (
            self.valuation_world,
            self.valuation_vocation,
            self.valuation_band,
            self.valuation_currency.as_deref(),
        ) {
            (None, None, None, None) => Ok(None),
            (Some(world), Some(vocation @ 1..=6), Some(band), Some(currency))
                if !world.is_nil() =>
            {
                let currency = match currency {
                    "coins" => Currency::Coins,
                    "gold" => Currency::Gold,
                    _ => return Err(Error::InvalidInput),
                };
                Ok(Some(Cohort {
                    world,
                    vocation,
                    band,
                    bounds: band_bounds(band)?,
                    currency,
                }))
            }
            _ => Err(Error::InvalidInput),
        }
    }
}

pub(super) struct Cohort {
    pub world: Uuid,
    vocation: i16,
    band: i32,
    bounds: (i32, i32),
    currency: Currency,
}

impl Cohort {
    pub(super) fn query(&self) -> String {
        format!(
            "&valuation_world={}&valuation_vocation={}&valuation_band={}&valuation_currency={}",
            self.world,
            self.vocation,
            self.band,
            self.currency()
        )
    }

    pub(super) fn currency(&self) -> &'static str {
        match self.currency {
            Currency::Coins => "coins",
            Currency::Gold => "gold",
        }
    }
}

#[derive(sqlx::FromRow)]
pub(super) struct World {
    pub id: Uuid,
    pub name: String,
}

pub(super) async fn worlds(pool: &PgPool) -> Result<Vec<World>, Error> {
    Ok(
        sqlx::query_as("SELECT id, name FROM world_status ORDER BY name, id")
            .fetch_all(pool)
            .await?,
    )
}

pub(super) fn bands() -> impl Iterator<Item = (i32, i32, i32)> {
    LEVEL_BANDS.iter().filter_map(|&centre| {
        band_bounds(centre)
            .ok()
            .map(|(low, high)| (centre, low, high))
    })
}

pub(super) async fn daily(
    pool: &PgPool,
    cohort: &Cohort,
    day: Date,
) -> Result<Option<Vec<String>>, Error> {
    let mut tx = pool.begin().await?;
    let lookup = || {
        sqlx::query_scalar::<_, Option<Vec<String>>>(
            "SELECT prices FROM bazaar_character_valuation_cache
             WHERE day = $1 AND world_id = $2 AND vocation = $3 AND band = $4 AND currency = $5",
        )
        .bind(day)
        .bind(cohort.world)
        .bind(cohort.vocation)
        .bind(cohort.band)
        .bind(cohort.currency)
    };
    let prices = if let Some(prices) = lookup().fetch_optional(&mut *tx).await? {
        prices
    } else {
        let cutoff: OffsetDateTime = day.midnight().assume_utc();
        let prices = sqlx::query_scalar(include_str!("valuation.sql"))
            .bind(cohort.world)
            .bind(cohort.vocation)
            .bind(cohort.bounds.0)
            .bind(cohort.bounds.1)
            .bind(cohort.currency())
            .bind(cutoff - Duration::days(90))
            .bind(cutoff)
            .fetch_all(&mut *tx)
            .await?;
        let prices = character_valuation(prices).map(Vec::from);
        sqlx::query(
            "INSERT INTO bazaar_character_valuation_cache
               (day, world_id, vocation, band, currency, prices)
             VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
        )
        .bind(day)
        .bind(cohort.world)
        .bind(cohort.vocation)
        .bind(cohort.band)
        .bind(cohort.currency)
        .bind(prices)
        .execute(&mut *tx)
        .await?;
        // Concurrent readers use the value that won the insert, including NULL.
        let prices = lookup().fetch_one(&mut *tx).await?;
        sqlx::query("DELETE FROM bazaar_character_valuation_cache WHERE day < $1 - 1")
            .bind(day)
            .execute(&mut *tx)
            .await?;
        prices
    };
    tx.commit().await?;
    Ok(prices)
}
