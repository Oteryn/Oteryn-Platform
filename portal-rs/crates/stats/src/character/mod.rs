//! Bounded character observations. No account facts or inferred online intervals.
use crate::store::{self, Daily, History, Permissions, Visibility};
use sqlx::PgPool;
use std::{future::Future, pin::Pin, sync::Arc};
use time::{Date, Duration};
use uuid::Uuid;

mod evidence;
pub mod http;
#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Disabled,
    Invalid,
    NotFound,
    Unavailable,
}
#[derive(Debug, Clone)]
pub struct PublicCharacter {
    pub name: String,
    pub permissions: Permissions,
    /// Approved public rank observations, ordered by (day, rank, stable id).
    pub ranks: Option<Vec<(Date, u32)>>,
}
impl PublicCharacter {
    fn validate(&self) -> Result<(), Error> {
        if !self.permissions.visible {
            return Err(Error::NotFound);
        }
        if self.name.is_empty() || self.name.len() > 256 {
            return Err(Error::Unavailable);
        }
        Ok(())
    }
}
const SKILL_METRICS: [&str; 8] = [
    "magic_level",
    "fist_level",
    "club_level",
    "sword_level",
    "axe_level",
    "distance_level",
    "shielding_level",
    "fishing_level",
];

pub type CurrentFuture<'a> =
    Pin<Box<dyn Future<Output = Result<PublicCharacter, Error>> + Send + 'a>>;
pub type HistoryFuture<'a> = Pin<
    Box<dyn Future<Output = Result<Option<Vec<(PublicCharacter, History)>>, Error>> + Send + 'a>,
>;
pub type NamedFuture<'a> = Pin<Box<dyn Future<Output = Result<(Uuid, String), Error>> + Send + 'a>>;

/// Resolve current eligible profile and T45 privacy on every read. Missing subjects
/// are NotFound; stale epochs, watermarks or unknown privacy are Unavailable.
/// Rank history requires retained authoritative rank evidence, never current ranks
/// retroactively applied to older days. No owner-only progress enters this port.
pub trait Current: Send + Sync {
    fn character(&self, id: Uuid) -> CurrentFuture<'_>;
    fn by_name<'a>(&'a self, _name: &'a str) -> NamedFuture<'a> {
        Box::pin(async { Err(Error::Unavailable) })
    }
    /// Observations authorized together for these subjects, in request order.
    /// An injected adapter can use the retained store via the default.
    fn qualified_history<'a>(
        &'a self,
        _ids: &'a [Uuid],
        _start: Date,
        _end: Date,
    ) -> HistoryFuture<'a> {
        Box::pin(async { Ok(None) })
    }
    /// Accepted world-specific XP threshold. None means no approved formula.
    fn experience_at_level(&self, _id: Uuid, _level: u32) -> Option<u64> {
        None
    }
}
#[derive(Clone)]
pub struct Characters {
    pub db: PgPool,
    pub enabled: bool,
    pub current: Arc<dyn Current>,
}
impl std::fmt::Debug for Characters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Characters")
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}
#[derive(Debug)]
pub struct Report {
    pub id: Uuid,
    disclosure: Permissions,
    pub name: String,
    pub history: History,
    /// Exact endpoint differences; missing dates remain missing.
    pub gains: [Option<i128>; 3],
    pub record: Option<i128>,
    pub ranks: Option<Vec<(Date, u32)>>,
    /// Derived estimate from seven consecutive observed daily intervals.
    pub predicted: Option<Date>,
}
struct Policy(Uuid, Permissions);
impl Visibility for Policy {
    fn permissions(&self, id: Uuid) -> Permissions {
        if id == self.0 {
            self.1
        } else {
            Permissions::default()
        }
    }
}
fn xp(d: &Daily) -> Option<i128> {
    let raw = d.experience.as_deref()?;
    let value = raw.parse::<u64>().ok()?;
    (value.to_string() == raw).then_some(i128::from(value))
}
fn gain(daily: &[Daily], end: Date, days: i64) -> Option<i128> {
    let start = end.checked_sub(Duration::days(days))?;
    Some(xp(daily.iter().find(|d| d.day == end)?)? - xp(daily.iter().find(|d| d.day == start)?)?)
}
fn predict(daily: &[Daily], end: Date, threshold: Option<u64>) -> Option<Date> {
    let threshold = i128::from(threshold?);
    for days in 0..=7 {
        let date = end.checked_sub(Duration::days(days))?;
        xp(daily.iter().find(|d| d.day == date)?)?;
    }
    let current = xp(daily.iter().find(|d| d.day == end)?)?;
    let delta = gain(daily, end, 7)?;
    if delta <= 0 || threshold <= current {
        return None;
    }
    let numerator = (threshold - current).checked_mul(7)?;
    let days = (numerator + delta - 1) / delta;
    if days > 3650 {
        return None;
    }
    end.checked_add(Duration::days(i64::try_from(days).ok()?))
}
impl Characters {
    pub async fn load(
        &self,
        id: Uuid,
        start: Date,
        end: Date,
        target: Option<u32>,
    ) -> Result<Report, Error> {
        if !self.enabled {
            return Err(Error::Disabled);
        }
        Self::validate(&[id], start, end, target)?;
        if let Some(mut reports) = self.qualified(&[id], start, end, target).await? {
            return reports.pop().ok_or(Error::Unavailable);
        }
        self.load_retained(id, start, end, target).await
    }

    fn validate(ids: &[Uuid], start: Date, end: Date, target: Option<u32>) -> Result<(), Error> {
        if ids.iter().any(|id| id.get_version_num() != 7)
            || start > end
            || (end - start).whole_days() > 365
            || end > time::OffsetDateTime::now_utc().date()
            || target == Some(0)
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }

    async fn qualified(
        &self,
        ids: &[Uuid],
        start: Date,
        end: Date,
        target: Option<u32>,
    ) -> Result<Option<Vec<Report>>, Error> {
        let Some(histories) = self.current.qualified_history(ids, start, end).await? else {
            return Ok(None);
        };
        if histories.len() != ids.len() {
            return Err(Error::Unavailable);
        }
        ids.iter()
            .zip(histories)
            .map(|(&id, (public, history))| self.report(id, start, end, target, public, history))
            .collect::<Result<Vec<_>, _>>()
            .map(Some)
    }

    async fn load_retained(
        &self,
        id: Uuid,
        start: Date,
        end: Date,
        target: Option<u32>,
    ) -> Result<Report, Error> {
        let public = self.current.character(id).await?;
        public.validate()?;
        let policy = Policy(
            id,
            Permissions {
                online: false,
                ..public.permissions
            },
        );
        let history = store::history(&self.db, id, start, end, &policy)
            .await
            .map_err(|_| Error::Unavailable)?;
        let report = self.report(id, start, end, target, public, history)?;
        // Recheck after storage I/O so a concurrent privacy suppression fails closed.
        let latest = self.current.character(id).await?;
        if !latest.permissions.visible {
            return Err(Error::NotFound);
        }
        if latest.permissions.skills != report.disclosure.skills
            || latest.permissions.guild != report.disclosure.guild
            || latest.permissions.deaths != report.disclosure.deaths
            || latest.name != report.name
        {
            return Err(Error::Unavailable);
        }
        Ok(report)
    }

    fn report(
        &self,
        id: Uuid,
        start: Date,
        end: Date,
        target: Option<u32>,
        public: PublicCharacter,
        mut history: History,
    ) -> Result<Report, Error> {
        public.validate()?;
        if history.daily.len() > 366 || history.events.len() > 10_000 {
            return Err(Error::Unavailable);
        }
        // Achievement points can be account-scoped. Never expose them publicly.
        for day in &mut history.daily {
            if !public.permissions.skills {
                day.experience = None;
                day.skills = None;
            }
            day.achievement_points = None;
            day.minutes_online = None;
        }
        // Public event presentation uses a closed field allowlist in the HTTP layer.
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        history.events.retain(|e| {
            if e.kind.starts_with("guild_") && !public.permissions.guild {
                return false;
            }
            if e.kind == "death" {
                return public.permissions.deaths
                    && e.details
                        .get("occurred_at")
                        .and_then(|v| v.as_str())
                        .and_then(|v| v.parse::<i64>().ok())
                        .is_some_and(|t| t > 0 && t <= now && now - t <= 30 * 86400);
            }
            matches!(
                e.kind.as_str(),
                "name_change"
                    | "world_change"
                    | "guild_join"
                    | "guild_leave"
                    | "level_up"
                    | "bazaar_sale"
                    | "death"
            )
        });
        let mut deaths: Vec<_> = history
            .events
            .iter()
            .filter(|e| e.kind == "death")
            .filter_map(|e| {
                let raw = e.details.get("death_occurrence_id")?.as_str()?;
                let id = Uuid::parse_str(raw).ok()?;
                if id.is_nil() || id.get_version_num() != 7 || id.to_string() != raw {
                    return None;
                }
                let occurred = e
                    .details
                    .get("occurred_at")?
                    .as_str()?
                    .parse::<i64>()
                    .ok()?;
                Some((occurred, id))
            })
            .collect();
        deaths.sort_by(|a, b| b.cmp(a));
        deaths.dedup();
        deaths.truncate(20);
        history.events.retain(|e| {
            e.kind != "death"
                || e.details
                    .get("death_occurrence_id")
                    .and_then(|v| v.as_str())
                    .and_then(|v| Uuid::parse_str(v).ok())
                    .is_some_and(|id| deaths.iter().any(|(_, allowed)| *allowed == id))
        });
        let gains = [1, 7, 30].map(|days| gain(&history.daily, end, days));
        let record = history
            .daily
            .windows(2)
            .filter_map(|pair| {
                if pair[0].day.next_day() != Some(pair[1].day) {
                    return None;
                }
                Some(xp(&pair[1])? - xp(&pair[0])?)
            })
            .max();
        let threshold = target
            .filter(|level| {
                history
                    .daily
                    .last()
                    .is_some_and(|d| u64::from(*level) > d.level)
            })
            .and_then(|level| self.current.experience_at_level(id, level));
        let predicted = predict(&history.daily, end, threshold);
        if public
            .ranks
            .as_ref()
            .is_some_and(|rows| rows.len() > 366 || rows.iter().any(|(_, rank)| *rank == 0))
        {
            return Err(Error::Unavailable);
        }
        let ranks = public.ranks.map(|mut rows| {
            rows.retain(|(d, r)| *d >= start && *d <= end && *r > 0);
            rows.sort();
            rows
        });
        Ok(Report {
            id,
            disclosure: public.permissions,
            name: public.name,
            history,
            gains,
            record,
            ranks,
            predicted,
        })
    }
    /// All-or-nothing comparison: hidden subjects cannot be inferred from partial output.
    pub async fn compare(
        &self,
        ids: &[Uuid],
        start: Date,
        end: Date,
    ) -> Result<Vec<Report>, Error> {
        if !self.enabled {
            return Err(Error::Disabled);
        }
        if !(2..=5).contains(&ids.len())
            || ids.iter().enumerate().any(|(i, id)| ids[..i].contains(id))
        {
            return Err(Error::Invalid);
        }
        Self::validate(ids, start, end, None)?;
        if let Some(mut reports) = self.qualified(ids, start, end, None).await? {
            reports.sort_by_key(|r| r.id);
            return Ok(reports);
        }
        let mut reports = Vec::new();
        for id in ids {
            reports.push(self.load_retained(*id, start, end, None).await?);
        }
        for report in &reports {
            let current = self.current.character(report.id).await?;
            if !current.permissions.visible {
                return Err(Error::NotFound);
            }
            if current.permissions.skills != report.disclosure.skills
                || current.permissions.guild != report.disclosure.guild
                || current.permissions.deaths != report.disclosure.deaths
                || current.name != report.name
                || (!current.permissions.skills
                    && report.history.daily.iter().any(|d| d.skills.is_some()))
            {
                return Err(Error::Unavailable);
            }
        }
        reports.sort_by_key(|r| r.id);
        Ok(reports)
    }
}
