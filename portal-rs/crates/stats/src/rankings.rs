//! Portal-derived rankings over durable daily statistics, never game highscores.
//! Current public metadata and privacy decisions are required on every read.
use sqlx::{PgConnection, PgExecutor, PgPool, Postgres, Row, Transaction};
use std::{collections::BTreeMap, future::Future, pin::Pin, sync::Arc};
use time::Date;
use uuid::Uuid;

#[path = "rankings_http.rs"]
mod http;
pub use http::{configured_router, router};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Yesterday,
    Week,
    Month,
    Record,
    Oldest,
    Anniversaries,
    NameChanges,
    Transfers,
    Sold,
}
impl Kind {
    pub const ALL: [(Self, &'static str); 9] = [
        (Self::Yesterday, "yesterday"),
        (Self::Week, "week"),
        (Self::Month, "month"),
        (Self::Record, "record"),
        (Self::Oldest, "oldest"),
        (Self::Anniversaries, "anniversaries"),
        (Self::NameChanges, "name-changes"),
        (Self::Transfers, "transfers"),
        (Self::Sold, "sold"),
    ];

    fn uses_experience(self) -> bool {
        matches!(
            self,
            Self::Yesterday | Self::Week | Self::Month | Self::Record
        )
    }

    fn window(self, today: Date) -> Result<(Date, Date), Error> {
        let end = today.previous_day().ok_or(Error::Invalid)?;
        let days = match self {
            Self::Week => 7,
            Self::Month => 30,
            _ => 1,
        };
        let start = end
            .checked_sub(time::Duration::days(days))
            .ok_or(Error::Invalid)?;
        Ok((start, end))
    }
}
#[derive(Clone, Debug)]
pub struct Character {
    pub id: Uuid,
    pub name: String,
    pub world: Uuid,
    pub world_name: String,
    pub vocation: u8,
    pub pvp: Pvp,
    /// Authoritative creation date, never the first observation date.
    pub created: Option<Date>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pvp {
    Open,
    Optional,
    Hardcore,
}
pub type CatalogFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<Character>, Error>> + Send + 'a>>;
pub type RankingFuture<'a> = Pin<Box<dyn Future<Output = Result<Ranking, Error>> + Send + 'a>>;
/// Return only currently visible, active characters, with current scope metadata.
/// Unknown, stale or failed privacy/topology state must return Unavailable.
/// An empty result must mean an authoritative empty public population.
/// Implementations must honor public-projection epoch/watermark fences.
/// Confirm coverage for the requested kind; absent creation, event or experience
/// sources are unavailable, including when there are no local rows.
pub trait PublicCatalog: Send + Sync {
    fn characters(&self, kind: Kind) -> CatalogFuture<'_>;

    fn availability(&self, _kind: Kind) -> Result<(), Error> {
        Ok(())
    }

    fn ranking<'a>(
        &'a self,
        db: &'a PgPool,
        kind: Kind,
        today: Date,
        filters: &'a Filters,
    ) -> RankingFuture<'a> {
        Box::pin(async move {
            Rankings::rank(db, self.characters(kind).await?, kind, today, filters).await
        })
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Disabled,
    Invalid,
    Unsupported,
    Unavailable,
    NotFound,
}
impl From<sqlx::Error> for Error {
    fn from(_: sqlx::Error) -> Self {
        Self::Unavailable
    }
}
#[derive(Clone, Debug, Default)]
pub struct Filters {
    pub world: Option<Uuid>,
    pub vocation: Option<u8>,
    pub pvp: Option<Pvp>,
    pub page: usize,
}
#[derive(Debug)]
pub struct Entry {
    pub character: Character,
    pub value: String,
    pub day: Date,
}
#[derive(Debug)]
pub struct Ranking {
    pub worlds: Vec<(String, String)>,
    pub rows: Vec<Entry>,
    pub total: usize,
    pub page: usize,
}
#[derive(Clone)]
pub struct Rankings {
    pub db: PgPool,
    pub enabled: bool,
    pub catalog: Arc<dyn PublicCatalog>,
}
impl std::fmt::Debug for Rankings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Rankings")
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}
impl Rankings {
    pub async fn load(&self, kind: Kind, today: Date, filters: &Filters) -> Result<Ranking, Error> {
        if !self.enabled {
            return Err(Error::Disabled);
        }
        if filters.page == 0 || filters.page > 20_000 || filters.vocation.is_some_and(|v| v > 5) {
            return Err(Error::Invalid);
        }
        self.catalog.availability(kind)?;
        self.catalog.ranking(&self.db, kind, today, filters).await
    }

    async fn rank<'e>(
        db: impl PgExecutor<'e>,
        public: Vec<Character>,
        kind: Kind,
        today: Date,
        filters: &Filters,
    ) -> Result<Ranking, Error> {
        if public.len() > 100_000 {
            return Err(Error::Unavailable);
        }
        let mut characters = BTreeMap::new();
        for c in public {
            if c.name.is_empty()
                || c.name.len() > 256
                || c.world_name.is_empty()
                || c.world_name.len() > 256
                || c.vocation > 5
                || c.created.is_some_and(|d| d > today)
                || characters.contains_key(&c.id)
            {
                return Err(Error::Unavailable);
            }
            characters.insert(c.id, c);
        }
        if filters
            .world
            .is_some_and(|w| !characters.values().any(|c| c.world == w))
        {
            return Err(Error::NotFound);
        }
        let mut worlds = BTreeMap::new();
        for c in characters.values() {
            if let Some((name, pvp)) = worlds.insert(c.world, (c.world_name.clone(), c.pvp))
                && (name != c.world_name || pvp != c.pvp)
            {
                return Err(Error::Unavailable);
            }
        }
        let worlds = worlds
            .into_iter()
            .map(|(id, (name, _))| (id.to_string(), name))
            .collect();
        characters.retain(|_, c| {
            filters.world.is_none_or(|w| c.world == w)
                && filters.vocation.is_none_or(|v| c.vocation == v)
                && filters.pvp.is_none_or(|p| c.pvp == p)
        });
        let ids: Vec<Uuid> = characters.keys().copied().collect();
        let mut entries = Vec::new();
        if matches!(kind, Kind::Oldest | Kind::Anniversaries) {
            for c in characters.values() {
                let created = c.created.ok_or(Error::Unavailable)?;
                if kind == Kind::Oldest
                    || (created.month(), created.day()) == (today.month(), today.day())
                {
                    entries.push(Entry {
                        character: c.clone(),
                        value: (today.year()
                            - created.year()
                            - i32::from(
                                (today.month(), today.day()) < (created.month(), created.day()),
                            ))
                        .to_string(),
                        day: created,
                    });
                }
            }
            entries.sort_by_key(|e| (e.day, e.character.id));
        } else {
            let (start, end) = kind.window(today)?;
            let rows = match kind {
                    Kind::Yesterday | Kind::Week | Kind::Month => sqlx::query("SELECT a.character_ref,(b.experience-a.experience)::text AS value,b.day FROM stats_character_daily a JOIN stats_character_daily b USING(character_ref) WHERE a.character_ref=ANY($3) AND a.day=$1 AND b.day=$2 AND a.experience IS NOT NULL AND b.experience IS NOT NULL ORDER BY b.experience-a.experience DESC,a.character_ref LIMIT 100001")
                        .bind(start).bind(end).bind(&ids).fetch_all(db).await,
                    Kind::Record => sqlx::query("WITH gains AS (SELECT b.character_ref,b.day,b.experience-a.experience AS gain FROM stats_character_daily a JOIN stats_character_daily b ON a.character_ref=b.character_ref AND b.day=a.day+1 WHERE b.character_ref=ANY($2) AND b.day <= $1 AND a.experience IS NOT NULL AND b.experience IS NOT NULL), best AS (SELECT DISTINCT ON (character_ref) character_ref,day,gain FROM gains ORDER BY character_ref,gain DESC,day) SELECT character_ref,day,gain::text AS value FROM best ORDER BY gain DESC,character_ref LIMIT 100001")
                        .bind(end).bind(&ids).fetch_all(db).await,
                    _ => {
                        let event = match kind { Kind::NameChanges => "name_change", Kind::Transfers => "world_change", Kind::Sold => "bazaar_sale", _ => return Err(Error::Invalid) };
                        sqlx::query("SELECT character_ref,day,kind AS value FROM stats_character_events WHERE character_ref=ANY($3) AND kind=$1 AND day <= $2 ORDER BY day DESC,character_ref,event_key LIMIT 100001")
                            .bind(event).bind(today).bind(&ids).fetch_all(db).await
                    }
                }.map_err(|_| Error::Unavailable)?;
            if rows.len() > 100_000 {
                return Err(Error::Unavailable);
            }
            for row in rows {
                let id = row
                    .try_get("character_ref")
                    .map_err(|_| Error::Unavailable)?;
                if let Some(c) = characters.get(&id) {
                    entries.push(Entry {
                        character: c.clone(),
                        value: row.try_get("value").map_err(|_| Error::Unavailable)?,
                        day: row.try_get("day").map_err(|_| Error::Unavailable)?,
                    });
                }
            }
            // Missing experience is unavailable, never a fabricated zero or empty ranking.
            if entries.is_empty() && !characters.is_empty() && kind.uses_experience() {
                return Err(Error::Unavailable);
            }
        }
        let total = entries.len();
        if filters.page > total.div_ceil(50).max(1) {
            return Err(Error::NotFound);
        }
        Ok(Ranking {
            worlds,
            rows: entries
                .into_iter()
                .skip((filters.page - 1) * 50)
                .take(50)
                .collect(),
            total,
            page: filters.page,
        })
    }
}

/// The configured catalog reads the complete public cut and the corresponding
/// current ownership and preference data for the cohort in one bounded read.
struct ProjectionCatalog {
    db: PgPool,
    authority: String,
    roster: oteryn_characters::lcfa::Settings,
    enabled: bool,
    experience: bool,
}

impl ProjectionCatalog {
    fn configured(db: PgPool) -> Self {
        let on = |key| std::env::var(key).as_deref() == Ok("true");
        let authority = std::env::var("PORTAL_PUBLIC_PROJECTIONS_AUTHORITY").unwrap_or_default();
        let roster = oteryn_characters::overview::configured_projection();
        let valid_authority = |s: &str| {
            (1..=128).contains(&s.len())
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
        };
        let enabled = oteryn_core::restricted_environment(|key| std::env::var(key).ok())
            && on("PORTAL_PUBLIC_PROJECTIONS_ENABLED")
            && oteryn_community::profiles::enabled()
            && on("OTERYN_CHARACTER_PROFILES_ENABLED")
            && roster.enabled
            && valid_authority(&roster.source_authority)
            && valid_authority(&authority)
            && authority != "staging-sample";
        Self {
            db,
            authority,
            roster,
            enabled,
            experience: on("PORTAL_G4_SKILLS_SERVING_ENABLED"),
        }
    }

    async fn read(
        &self,
        kind: Kind,
    ) -> Result<(Transaction<'static, Postgres>, Vec<Character>, i64), Error> {
        self.availability(kind)?;
        let mut tx = self.db.begin().await?;
        sqlx::query(
            "SELECT set_config('lock_timeout','1s',true),
                            set_config('transaction_timeout','2500ms',true)",
        )
        .execute(&mut *tx)
        .await?;
        // Ingest locks the projection and roster fences before changing their
        // evidence. Roster updates can advance the privacy revision, so take
        // that lock last. Keep these fences through the ranking query.
        for statement in [
            "SELECT id FROM public_projection_state WHERE id=1 FOR SHARE",
            "SELECT id FROM account_character_feed WHERE id=1 FOR SHARE",
            "SELECT id FROM community_privacy_revision WHERE id=1 FOR SHARE",
        ] {
            sqlx::query(statement).fetch_one(&mut *tx).await?;
        }
        let (epoch, through, deadline) = sqlx::query_as::<_, (String, i64, i64)>(
            "WITH clock AS (SELECT floor(extract(epoch FROM statement_timestamp()))::bigint AS now)
             SELECT w.epoch::text,w.watermark,least(w.watermark+29,f.complete_through+$3-$4)
             FROM public_projection_state p
             JOIN public_snapshots w ON w.epoch=p.highest_epoch
                 AND w.family='character_profile' AND w.subject='' AND w.is_watermark
             CROSS JOIN account_character_feed f CROSS JOIN clock
             WHERE p.id=1 AND f.id=1 AND f.highest_epoch=f.watermark_epoch
               AND w.payload->>'source_authority'=$1 AND f.source_authority=$2
               AND w.watermark BETWEEN clock.now-29 AND clock.now+1
               AND f.complete_through BETWEEN clock.now-$3+$4 AND clock.now+$4
               AND f.observed_at <= clock.now+$4
               AND NOT public_projection_conflicted(w.family,'')
               AND (NOT $5 OR NOT public_projection_conflicted('character_skills',''))",
        )
        .bind(&self.authority)
        .bind(&self.roster.source_authority)
        .bind(i64::from(self.roster.freshness_seconds))
        .bind(i64::from(self.roster.clock_uncertainty_seconds))
        .bind(kind.uses_experience())
        .fetch_one(&mut *tx)
        .await?;

        // Apply the T45 public-reference rules in bulk. The stable ID joins
        // to the uniquely owned, verified roster entry and its saved settings.
        let rows = sqlx::query(
            "WITH profiles AS (
                 SELECT s.subject,s.payload->'profile'->0 AS profile,
                        count(*) OVER (PARTITION BY lower(s.payload->'profile'->0->>'name')) AS names
                 FROM public_snapshots s
                 WHERE s.family='character_profile' AND NOT s.is_watermark AND s.epoch=$1::numeric
                   AND s.watermark <= $2 AND s.payload->>'source_authority'=$3
                   AND s.payload->>'character_id'=s.subject
                   AND jsonb_array_length(s.payload->'profile')=1
             )
             SELECT c.character_id,c.name,c.world_id,w.name AS world_name,w.pvp_type,
                    p.profile->>'vocation' AS vocation
             FROM profiles p
             JOIN account_characters c ON c.character_id=p.subject::uuid
                 AND c.name=p.profile->>'name' AND c.world_id::text=p.profile->>'world_id'
             JOIN accounts a ON a.id=c.account_id AND a.status='active'
             JOIN account_character_feed f ON f.id=1
             JOIN account_character_snapshots s ON s.account_id=a.id AND NOT s.invalid
                 AND s.projection_epoch=f.highest_epoch AND s.source_authority=f.source_authority
                 AND s.source_observed_at <= f.complete_through
             JOIN character_profiles pref ON pref.account_id=a.id AND pref.character_id=c.character_id
             LEFT JOIN world_status w ON w.id=c.world_id
             WHERE p.names=1 AND c.availability='AVAILABLE'
               AND p.profile->>'vocation' IN ('0','1','2','3','4','5')
               AND uuid_extract_version(a.id)=7 AND uuid_extract_version(c.character_id)=7
               AND a.email_verified_at IS NOT NULL AND NOT a.character_profiles_hidden AND NOT pref.hidden
               AND NOT public_projection_conflicted('character_profile',p.subject)
               AND (NOT $4 OR (pref.show_skills AND NOT public_projection_conflicted('character_skills',p.subject)))
               AND NOT EXISTS (
                   SELECT FROM account_characters other
                   JOIN accounts owner ON owner.id=other.account_id AND owner.status='active'
                   WHERE other.character_id=c.character_id AND other.account_id<>a.id
               )
             LIMIT 100001",
        )
        .bind(epoch)
        .bind(through)
        .bind(&self.authority)
        .bind(kind.uses_experience())
        .fetch_all(&mut *tx)
        .await?;
        if rows.len() > 100_000 {
            return Err(Error::Unavailable);
        }
        let characters = rows
            .into_iter()
            .map(|row| {
                let pvp = match row.try_get::<&str, _>("pvp_type")? {
                    "open" => Pvp::Open,
                    "optional" => Pvp::Optional,
                    "hardcore" => Pvp::Hardcore,
                    _ => return Err(Error::Unavailable),
                };
                Ok(Character {
                    id: row.try_get("character_id")?,
                    name: row.try_get("name")?,
                    world: row.try_get("world_id")?,
                    world_name: row.try_get("world_name")?,
                    vocation: row
                        .try_get::<&str, _>("vocation")?
                        .parse()
                        .map_err(|_| Error::Unavailable)?,
                    pvp,
                    created: None,
                })
            })
            .collect::<Result<_, Error>>()?;
        Ok((tx, characters, deadline))
    }
}

async fn finish_read(mut tx: Transaction<'static, Postgres>, deadline: i64) -> Result<(), Error> {
    let fresh: bool =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint <= $1")
            .bind(deadline)
            .fetch_one(&mut *tx)
            .await?;
    if !fresh {
        return Err(Error::Unavailable);
    }
    Ok(tx.commit().await?)
}

/// Check why the requested page was empty before describing it as an empty
/// ranking. Coverage here is for the entire eligible cohort before filters.
async fn empty_with_coverage(
    db: &mut PgConnection,
    kind: Kind,
    today: Date,
    ids: &[Uuid],
) -> Result<(), Error> {
    let covered: bool = if kind.uses_experience() {
        let (start, end) = kind.window(today)?;
        sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT FROM stats_character_daily b
                 JOIN stats_character_daily a ON a.character_ref=b.character_ref
                     AND a.day=coalesce($3,b.day-1)
                 WHERE b.character_ref=ANY($1) AND b.day <= $2 AND (b.day=$2 OR $3 IS NULL)
                   AND a.experience IS NOT NULL AND b.experience IS NOT NULL
             )",
        )
        .bind(ids)
        .bind(end)
        .bind((kind != Kind::Record).then_some(start))
        .fetch_one(db)
        .await?
    } else {
        sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT FROM stats_character_daily b WHERE b.character_ref=ANY($1) AND b.day <= $2
                   AND EXISTS (SELECT FROM stats_character_daily a
                               WHERE a.character_ref=b.character_ref AND a.day < b.day)
             )",
        )
        .bind(ids)
        .bind(today)
        .fetch_one(db)
        .await?
    };
    if !covered {
        return Err(Error::Unavailable);
    }
    Ok(())
}

impl PublicCatalog for ProjectionCatalog {
    fn availability(&self, kind: Kind) -> Result<(), Error> {
        if matches!(kind, Kind::Oldest | Kind::Anniversaries | Kind::Sold) {
            return Err(Error::Unsupported);
        }
        if !self.enabled || (kind.uses_experience() && !self.experience) {
            return Err(Error::Unavailable);
        }
        Ok(())
    }

    fn characters(&self, kind: Kind) -> CatalogFuture<'_> {
        Box::pin(async move {
            let (mut tx, characters, deadline) = self.read(kind).await?;
            let ids: Vec<_> = characters.iter().map(|c| c.id).collect();
            empty_with_coverage(&mut tx, kind, time::OffsetDateTime::now_utc().date(), &ids)
                .await?;
            finish_read(tx, deadline).await?;
            Ok(characters)
        })
    }

    fn ranking<'a>(
        &'a self,
        _db: &'a PgPool,
        kind: Kind,
        today: Date,
        filters: &'a Filters,
    ) -> RankingFuture<'a> {
        Box::pin(async move {
            let (mut tx, characters, deadline) = self.read(kind).await?;
            let ids: Vec<_> = characters.iter().map(|c| c.id).collect();
            let ranking = Rankings::rank(&mut *tx, characters, kind, today, filters).await?;
            if ranking.total == 0 {
                empty_with_coverage(&mut tx, kind, today, &ids).await?;
            }
            finish_read(tx, deadline).await?;
            Ok(ranking)
        })
    }
}

#[cfg(test)]
#[path = "rankings_tests.rs"]
mod tests;

#[path = "rankings_online.rs"]
pub mod online;
