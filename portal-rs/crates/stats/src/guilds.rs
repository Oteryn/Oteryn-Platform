//! Guild statistics for explicitly permitted members. Rankings are derived observations.
use crate::store::Visibility;
use sqlx::{PgPool, Row};
use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use time::Date;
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
/// A source returns only qualified, same-world current roster candidates.
pub type GuildFuture<'a, T = Vec<Guild>> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, Error>> + Send + 'a>>;

#[derive(Debug, PartialEq, Eq)]
pub struct DisclosureCut {
    pub(crate) projection: String,
    pub(crate) ownership: String,
    pub(crate) privacy: i64,
}

pub trait Source: Visibility + Send + Sync {
    fn contract_accepted(&self) -> bool {
        true
    }

    fn current_guilds(&self) -> GuildFuture<'_>;

    fn disclosure_cut<'a>(
        &'a self,
        _subjects: &'a [Uuid],
    ) -> GuildFuture<'a, Option<DisclosureCut>> {
        Box::pin(async { Ok(None) })
    }

    fn member_visible<'a>(&'a self, _world: Uuid, member: &'a Member) -> GuildFuture<'a, bool> {
        Box::pin(async move {
            let p = self.current_permissions(member.id).await;
            Ok(p.visible && p.guild)
        })
    }

    fn former_member_name<'a>(
        &'a self,
        _guild: &'a Guild,
        id: Uuid,
        observed_name: &'a str,
    ) -> GuildFuture<'a, Option<String>> {
        Box::pin(async move {
            let p = self.current_permissions(id).await;
            Ok((p.visible && p.guild).then(|| observed_name.to_owned()))
        })
    }
}

async fn validate_cut(
    source: &dyn Source,
    before: Option<DisclosureCut>,
    mut subjects: Vec<Uuid>,
) -> Result<(), Error> {
    subjects.sort_unstable();
    subjects.dedup();
    if source.disclosure_cut(&subjects).await? != before {
        return Err(Error::Unavailable);
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct Member {
    pub id: Uuid,
    pub rank: u8,
    pub name: String,
    pub level: Option<u64>,
    pub experience: Option<u64>,
}
#[derive(Clone, Debug)]
pub struct Guild {
    pub id: Uuid,
    pub world: Uuid,
    pub name: String,
    pub founded_at: i64,
    pub members: Vec<Member>,
}
impl Guild {
    fn member_ids(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.members.iter().map(|member| member.id)
    }
}

#[derive(Debug)]
pub struct Summary {
    pub guild: Guild,
    pub members: usize,
    pub total_level: Option<u128>,
    pub average_level: Option<f64>,
    pub experience: Option<u128>,
    /// Owner-only achievement points and unsupported war statistics are unavailable.
    pub achievement_points: Option<u64>,
    pub wars: Option<u64>,
}
/// Derived ranking over the current visible cohort; not a Game ranking.
/// Internal stable IDs break ties but must never appear in public output.
pub async fn list(config: Config, source: &dyn Source) -> Result<Vec<Summary>, Error> {
    if !config.enabled {
        return Err(Error::Disabled);
    }
    let cut = source.disclosure_cut(&[]).await?;
    let result = summarize_guilds(source).await?;
    validate_cut(
        source,
        cut,
        result.iter().flat_map(|s| s.guild.member_ids()).collect(),
    )
    .await?;
    Ok(result)
}

async fn summarize_guilds(source: &dyn Source) -> Result<Vec<Summary>, Error> {
    if !source.contract_accepted() {
        return Err(Error::Unavailable);
    }
    let guilds = source.current_guilds().await?;
    if guilds.len() > 1000 {
        return Err(Error::BadInput);
    }
    let mut ids = BTreeSet::new();
    let mut result = Vec::new();
    let mut member_ids = BTreeSet::new();
    for mut guild in guilds {
        if guild.id.is_nil()
            || guild.world.is_nil()
            || guild.name.is_empty()
            || guild.name.len() > 128
            || guild.founded_at <= 0
            || !ids.insert(guild.id)
            || guild.members.len() > 2000
        {
            return Err(Error::BadInput);
        }
        let mut members = BTreeSet::new();
        for m in &guild.members {
            if m.id.is_nil()
                || !(1..=20).contains(&m.rank)
                || m.name.is_empty()
                || m.name.len() > 128
                || m.level == Some(0)
                || !members.insert(m.id)
                || !member_ids.insert(m.id)
            {
                return Err(Error::BadInput);
            }
        }
        let mut visible = Vec::new();
        for m in guild.members {
            if source.member_visible(guild.world, &m).await? {
                visible.push(m);
            }
        }
        guild.members = visible;
        guild.members.sort_by_key(|m| (m.rank, m.id));
        let count = guild.members.len();
        let total_level = if count == 0 {
            None
        } else {
            guild
                .members
                .iter()
                .map(|m| m.level.map(u128::from))
                .sum::<Option<u128>>()
        };
        let experience = if count == 0 {
            None
        } else {
            guild
                .members
                .iter()
                .map(|m| m.experience.map(u128::from))
                .sum::<Option<u128>>()
        };
        result.push(Summary {
            members: count,
            average_level: total_level.map(|n| n as f64 / count as f64),
            total_level,
            experience,
            guild,
            achievement_points: None,
            wars: None,
        });
    }
    result.sort_by(|a, b| {
        b.total_level
            .cmp(&a.total_level)
            .then(a.guild.id.cmp(&b.guild.id))
    });
    Ok(result)
}
#[derive(Debug)]
pub struct Observation {
    character: Uuid,
    pub day: Date,
    pub member: String,
    pub level: u64,
}
#[derive(Debug)]
pub struct History {
    /// Daily samples carrying a recorded association and passing current disclosure.
    pub observations: Vec<Observation>,
    /// Same current members, same guild/world at both endpoints; missing evidence is unknown.
    pub experience_gain: Option<i128>,
}
pub async fn history(
    db: &PgPool,
    config: Config,
    source: &dyn Source,
    guild_id: Uuid,
    start: Date,
    end: Date,
) -> Result<History, Error> {
    if !config.enabled {
        return Err(Error::Disabled);
    }
    if guild_id.is_nil() || start > end || (end - start).whole_days() > 30 {
        return Err(Error::BadInput);
    }
    let cut = source.disclosure_cut(&[]).await?;
    let selected = summarize_guilds(source)
        .await?
        .into_iter()
        .find(|s| s.guild.id == guild_id)
        .ok_or(Error::Unavailable)?;
    let report = guild_history(db, source, &selected.guild, start, end).await?;
    validate_cut(
        source,
        cut,
        selected
            .guild
            .member_ids()
            .chain(report.observations.iter().map(|o| o.character))
            .collect(),
    )
    .await?;
    Ok(report)
}

async fn guild_history(
    db: &PgPool,
    source: &dyn Source,
    guild: &Guild,
    start: Date,
    end: Date,
) -> Result<History, Error> {
    let rows = sqlx::query(
        "SELECT character_ref, name, day, level::text, experience::text
         FROM stats_character_daily
         WHERE guild=$1 AND world=$2 AND day BETWEEN $3 AND $4
         ORDER BY day, character_ref LIMIT 62001",
    )
    .bind(guild.id)
    .bind(guild.world)
    .bind(start)
    .bind(end)
    .fetch_all(db)
    .await
    .map_err(|_| Error::Unavailable)?;
    if rows.len() > 62000 {
        return Err(Error::Unavailable);
    }
    let mut names: BTreeMap<_, _> = guild
        .members
        .iter()
        .map(|m| (m.id, Some(m.name.clone())))
        .collect();
    let mut observations = Vec::new();
    let mut endpoints: BTreeMap<_, _> = guild.member_ids().map(|id| (id, (None, None))).collect();
    for row in rows {
        let id = row
            .try_get("character_ref")
            .map_err(|_| Error::Unavailable)?;
        let name = match names.entry(id) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let recorded_name = row.try_get("name").map_err(|_| Error::Unavailable)?;
                entry.insert(source.former_member_name(guild, id, recorded_name).await?)
            }
        };
        let Some(name) = name else {
            continue;
        };
        let day = row.try_get("day").map_err(|_| Error::Unavailable)?;
        if let Some(pair) = endpoints.get_mut(&id)
            && (day == start || day == end)
        {
            let value: Option<String> =
                row.try_get("experience").map_err(|_| Error::Unavailable)?;
            let xp = value
                .map(|v| v.parse::<i128>())
                .transpose()
                .map_err(|_| Error::Unavailable)?;
            if day == start {
                pair.0 = xp;
            }
            if day == end {
                pair.1 = xp;
            }
        }
        observations.push(Observation {
            character: id,
            day,
            member: name.clone(),
            level: crate::store::read_level(&row, "level").map_err(|_| Error::Unavailable)?,
        });
    }
    let experience_gain = if endpoints.is_empty() {
        None
    } else {
        endpoints
            .into_values()
            .map(|(start, end)| end?.checked_sub(start?))
            .try_fold(0_i128, |sum, value| sum.checked_add(value?))
    };
    Ok(History {
        observations,
        experience_gain,
    })
}
pub mod http;
#[cfg(test)]
mod tests;
