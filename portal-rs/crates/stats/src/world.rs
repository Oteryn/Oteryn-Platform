//! World statistics over observed daily snapshots, never an authoritative population.
//! Raw T65 presence counts lack privacy subjects and cannot be published safely.
use crate::store::Visibility;
use oteryn_characters::profile::authority::Authority;
use sqlx::{PgPool, Row};
use std::collections::{BTreeMap, BTreeSet};
use time::{Date, OffsetDateTime};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Default)]
pub struct Config {
    pub enabled: bool,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Disabled,
    BadInput,
    Unavailable,
}
#[derive(Debug, PartialEq, Eq)]
pub struct Day {
    pub date: Date,
    pub levels: BTreeMap<u64, usize>,
    /// None means no eligible snapshot evidence, not zero deaths.
    pub deaths: Option<usize>,
}
#[derive(Debug)]
pub struct Report {
    pub days: Vec<Day>,
    /// Historical samples cannot be privacy-filtered with the current storage contract.
    pub online: Option<Vec<(i64, usize)>>,
}
/// Read a maximum of 31 UTC days. Each census uses only that day's snapshots;
/// deaths require a same-day world observation and current explicit permission.
/// No carry-forward guesses are made across missing days or world transfers.
pub async fn read(
    db: &PgPool,
    config: Config,
    world: Uuid,
    start: Date,
    end: Date,
    visibility: &impl Visibility,
) -> Result<Report, Error> {
    if !config.enabled {
        return Err(Error::Disabled);
    }
    if world.is_nil() || start > end || (end - start).whole_days() > 30 {
        return Err(Error::BadInput);
    }
    let rows = sqlx::query("SELECT d.character_ref,d.day,d.level::text,CASE WHEN NOT public_projection_conflicted('character_deaths') THEN (SELECT count(*) FROM stats_character_events e WHERE e.character_ref=d.character_ref AND e.day=d.day AND e.kind='death') END AS deaths FROM stats_character_daily d WHERE d.world=$1 AND d.day BETWEEN $2 AND $3 ORDER BY d.day,d.character_ref LIMIT 100001")
        .bind(world).bind(start).bind(end).fetch_all(db).await.map_err(|_|Error::Unavailable)?;
    if rows.len() > 100_000 {
        return Err(Error::Unavailable);
    }
    let mut days = days(start, end)?;
    for row in rows {
        let character = row
            .try_get("character_ref")
            .map_err(|_| Error::Unavailable)?;
        let permissions = visibility.current_permissions(character).await;
        if !permissions.visible {
            continue;
        }
        let date = row.try_get("day").map_err(|_| Error::Unavailable)?;
        let day = days.get_mut(&date).ok_or(Error::Unavailable)?;
        let level = crate::store::read_level(&row, "level").map_err(|_| Error::Unavailable)?;
        *day.levels.entry(level).or_default() += 1;
        if permissions.deaths {
            let count: Option<i64> = row.try_get("deaths").map_err(|_| Error::Unavailable)?;
            let Some(count) = count else {
                continue;
            };
            *day.deaths.get_or_insert(0) +=
                usize::try_from(count).map_err(|_| Error::Unavailable)?;
        }
    }
    Ok(Report {
        days: days.into_values().collect(),
        online: None,
    })
}

fn days(start: Date, end: Date) -> Result<BTreeMap<Date, Day>, Error> {
    let mut days = BTreeMap::new();
    let mut date = start;
    loop {
        days.insert(
            date,
            Day {
                date,
                levels: BTreeMap::new(),
                deaths: None,
            },
        );
        if date == end {
            break;
        }
        date = date.next_day().ok_or(Error::BadInput)?;
    }
    Ok(days)
}

struct Cohort {
    pub privacy: Authority,
    pub source: String,
    pub sample: bool,
}

type Observation = (
    Uuid,
    Date,
    String,
    String,
    String,
    Option<i64>,
    String,
    String,
    i64,
);

impl Cohort {
    async fn rows(
        &self,
        db: &PgPool,
        world: Uuid,
        start: Date,
        end: Date,
    ) -> Result<Vec<Observation>, Error> {
        // Read the retained G-4 death body directly. The asynchronous statistics
        // copy can lag a suppression, revision, epoch change or retention sweep.
        sqlx::query_as(
            "WITH clock AS (SELECT floor(extract(epoch FROM statement_timestamp()))::bigint AS at),
                  profile_cut AS (
                      SELECT p.epoch, p.watermark, a.highest_epoch AS ownership_epoch, r.revision
                      FROM public_snapshots p
                      JOIN public_projection_state f ON f.id=1 AND f.highest_epoch=p.epoch
                      JOIN account_character_feed a ON a.id=1 AND a.highest_epoch=a.watermark_epoch
                      JOIN community_privacy_revision r ON r.id=1
                      CROSS JOIN clock
                      WHERE p.family='character_profile' AND p.is_watermark AND p.subject=''
                        AND p.payload->>'source_authority'=$4
                        AND NOT public_projection_conflicted(p.family)
                        AND p.watermark BETWEEN clock.at-29 AND clock.at+1
                  ),
                  death_cut AS (
                      SELECT w.complete_through
                      FROM public_deaths_v2_watermark w CROSS JOIN clock CROSS JOIN profile_cut p
                      WHERE w.id=1 AND w.epoch=p.epoch AND w.authority=$4
                        AND w.complete_through BETWEEN clock.at-29 AND clock.at+1
                        AND NOT public_projection_conflicted('character_deaths')
                  )
             SELECT d.character_ref, d.day, d.level::text,
                    p.payload->'profile'->0->>'world_id', p.payload->'profile'->0->>'name',
                    counts.deaths, p_cut.epoch::text, p_cut.ownership_epoch, p_cut.revision
             FROM stats_character_daily d
             CROSS JOIN profile_cut p_cut
             JOIN public_snapshots p ON p.family='character_profile' AND NOT p.is_watermark
                  AND p.subject=d.character_ref::text AND p.epoch=p_cut.epoch
             CROSS JOIN clock
             CROSS JOIN LATERAL (SELECT extract(epoch FROM d.day::timestamp)::bigint AS start) utc
             LEFT JOIN death_cut w ON true
             LEFT JOIN public_deaths_v2 v ON v.subject=p.subject AND v.authority=$4
                  AND v.epoch=p.epoch
                  AND COALESCE(v.observed, CASE WHEN $5 THEN w.complete_through END) <= w.complete_through
             LEFT JOIN LATERAL (
                 SELECT CASE WHEN count(*) FILTER (WHERE in_day)>0
                                  OR jsonb_array_length(v.deaths)<20
                                  OR min(occurred)<utc.start
                             THEN count(*) FILTER (WHERE in_day) END AS deaths
                 FROM (
                     SELECT occurred, occurred>=utc.start AND occurred<utc.start+86400
                                      AND occurred<=LEAST(clock.at,w.complete_through) AS in_day
                     FROM jsonb_array_elements(v.deaths) body(event)
                     CROSS JOIN LATERAL (SELECT (event->>'occurred_at')::bigint AS occurred) t
                 ) events
             ) counts ON utc.start>=clock.at-30*86400
                      AND w.complete_through>=LEAST(clock.at-clock.at%86400,utc.start+86399)
             WHERE d.world=$1 AND d.day BETWEEN $2 AND $3
               AND d.observed_at BETWEEN utc.start AND LEAST(utc.start+86399,p.watermark)
               AND p.watermark<=p_cut.watermark
               AND jsonb_array_length(p.payload->'profile')=1
               AND (p.payload->>'source_authority'=$4 OR
                    ($5 AND p.payload->>'source_authority' IS NULL
                        AND p.subject LIKE '019a0000-0000-7002-8000-%'))
               AND NOT EXISTS (
                   SELECT 1 FROM account_characters c
                   JOIN account_character_snapshots a ON a.account_id=c.account_id
                   JOIN accounts owner ON owner.id=c.account_id AND owner.status='active'
                   WHERE c.character_id=d.character_ref AND a.invalid
               )
             ORDER BY d.character_ref,d.day LIMIT 100001",
        )
        .bind(world)
        .bind(start)
        .bind(end)
        .bind(&self.source)
        .bind(self.sample)
        .fetch_all(db)
        .await
        .map_err(|_| Error::Unavailable)
    }

    pub async fn read(
        &self,
        db: &PgPool,
        world: Uuid,
        start: Date,
        end: Date,
    ) -> Result<Report, Error> {
        self.privacy.ready().await.map_err(|_| Error::Unavailable)?;
        let rows = self.rows(db, world, start, end).await?;
        if rows.is_empty() || rows.len() > 100_000 {
            return Err(Error::Unavailable);
        }
        let mut days = days(start, end)?;
        let mut incomplete_deaths = BTreeSet::new();
        let mut previous = None;
        let mut preferences = None;
        for (id, date, level, world, name, deaths, ..) in &rows {
            if previous != Some(*id) {
                preferences = self
                    .privacy
                    .reference(*id, world, name, OffsetDateTime::now_utc().unix_timestamp())
                    .await
                    .map_err(|_| Error::Unavailable)?;
                previous = Some(*id);
            }
            let Some(p) = preferences.as_ref().filter(|p| !p.hidden) else {
                continue;
            };
            let day = days.get_mut(date).ok_or(Error::Unavailable)?;
            *day.levels
                .entry(level.parse().map_err(|_| Error::Unavailable)?)
                .or_default() += 1;
            if p.show_deaths {
                if let Some(count) = deaths {
                    *day.deaths.get_or_insert(0) +=
                        usize::try_from(*count).map_err(|_| Error::Unavailable)?;
                } else {
                    incomplete_deaths.insert(*date);
                }
            }
        }
        for date in incomplete_deaths {
            days.get_mut(&date).ok_or(Error::Unavailable)?.deaths = None;
        }
        // A report with only hidden subjects has the same public state as an
        // empty report. The response status must not disclose their presence.
        if days.values().all(|day| day.levels.is_empty()) {
            return Err(Error::Unavailable);
        }
        // Privacy reads use their own short transactions. Recheck the projection
        // rows and privacy revision after the last decision before returning data.
        self.privacy.ready().await.map_err(|_| Error::Unavailable)?;
        if rows != self.rows(db, world, start, end).await? {
            return Err(Error::Unavailable);
        }
        Ok(Report {
            days: days.into_values().collect(),
            online: None,
        })
    }
}

pub mod http;
pub mod kills;
#[cfg(test)]
mod tests;
