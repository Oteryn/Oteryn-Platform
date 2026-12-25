//! Narrow read interface for accepted G-4 families. No identity is a public URL.
use super::Unavailable;
use crate::world_directories::world_id as valid_id;
use oteryn_characters::badges::{Evidence, PublicView, Service};
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use std::{future::Future, pin::Pin, time::Duration};
use uuid::Uuid;

#[derive(Debug, Clone, Default)]
pub struct Visibility {
    pub status: bool,
    pub guild: bool,
    pub house: bool,
    pub skills: bool,
    pub deaths: bool,
    /// Plain text from the current Platform preference, never HTML.
    pub comment: Option<String>,
}
#[derive(Debug, Clone)]
pub struct Subject {
    pub character_id: String,
    pub world_id: String,
    pub epoch: String,
}
#[derive(Debug, Clone, Default)]
pub struct Details {
    pub guild: Option<(String, String)>,
    pub house: Option<String>,
    /// Magic, fist, club, sword, axe, distance, shielding, fishing, in that order.
    pub skills: Option<[u16; 8]>,
    pub deaths: Option<Vec<Death>>,
}
#[derive(Debug, Clone)]
pub struct Death {
    pub occurred_at: i64,
    pub level: u32,
}
pub type DetailsFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Details, Unavailable>> + Send + 'a>>;
/// The adapter must use accepted G-4 facts at the subject's current epoch, with a
/// complete watermark at most 29 seconds old (at most 1 second in the future).
/// It must recheck the global epoch fence, World and name-handoff barrier.
/// None means unavailable, not an authoritative empty record. Deaths require
/// occurrence IDs internally, descending (time, id), unique and bounded to 20.
/// Historical killer names cannot prove current identity and are never rendered.
/// House owner names cannot establish a persistent ownership join.
/// Equipment, outfit and achievements have no public representation here.
pub trait PublicDetails: Send + Sync {
    fn current<'a>(&'a self, subject: &'a Subject) -> DetailsFuture<'a>;
}
/// Default-off, independently gated reads of the accepted G-4 stores.
#[derive(Clone, Default)]
pub(super) struct Config {
    pub(super) online: crate::online::Config,
    authority: String,
    guild: bool,
    pub(super) inline_skills: bool,
    skills: bool,
    deaths: bool,
}

impl Config {
    pub(super) fn from_env(get: impl Fn(&str) -> Option<String>) -> Self {
        let online = crate::online::Config::from_env(&get);
        let on = |key| get(key).as_deref() == Some("true");
        let authority = get("PORTAL_PUBLIC_PROJECTIONS_AUTHORITY").unwrap_or_default();
        if !oteryn_core::restricted_environment(&get)
            || !on("PORTAL_PUBLIC_PROJECTIONS_ENABLED")
            || !(1..=128).contains(&authority.len())
            || !authority
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
        {
            return Self {
                online,
                ..Self::default()
            };
        }
        let inline = on("PORTAL_PUBLIC_PROFILE_DETAILS_ENABLED");
        Self {
            online,
            authority,
            inline_skills: inline,
            guild: inline && crate::world_directories::guilds_enabled(&get),
            skills: on("PORTAL_G4_SKILLS_SERVING_ENABLED"),
            deaths: inline && on("PORTAL_DEATHS_ENABLED"),
        }
    }

    /// The caller holds the shared projection and privacy fences. All publishers
    /// serialize on the projection row before writing evidence or withdrawals.
    pub(super) async fn read(
        &self,
        db: &mut sqlx::PgConnection,
        subject: &Subject,
        profile: &Value,
        visibility: &Visibility,
    ) -> Result<Records, sqlx::Error> {
        let guild_id = (self.guild && visibility.guild)
            .then(|| single(&profile["guild"])?.get("guild_id")?.as_str())
            .flatten()
            .filter(|id| valid_id(id));
        let skills = self.skills && visibility.skills;
        let deaths = self.deaths && visibility.deaths;
        if !(skills || deaths || guild_id.is_some())
            || !valid_id(&subject.character_id)
            || !valid_id(&subject.world_id)
        {
            return Ok(Vec::new());
        }

        // Deaths are character-scoped on the wire. The current profile supplies
        // the World. A retained World change invalidates pre-transition evidence.
        sqlx::query_as(
            "SELECT kind, body, through FROM (
                SELECT 'guild' AS kind, s.payload->'guild' AS body, w.watermark AS through
                FROM public_snapshots s
                JOIN public_snapshots w ON w.family=s.family AND w.subject='v2'
                    AND w.is_watermark AND w.epoch=s.epoch AND s.watermark<=w.watermark
                WHERE s.family='guild' AND s.subject=$4 AND NOT s.is_watermark
                    AND s.epoch=$2::numeric AND NOT public_projection_conflicted('guild')
                    AND s.payload @> jsonb_build_object('contract_version',2,
                        'source_authority',$3::text,'guild_id',$4::text)
                    AND w.payload @> jsonb_build_object('contract_version',2,'source_authority',$3::text)
                UNION ALL
                SELECT 'skills', s.body, w.complete_through
                FROM public_character_families_v2 s
                JOIN public_character_families_v2_watermarks w ON w.family=s.family
                    AND w.source_authority=s.source_authority AND w.epoch=s.epoch
                    AND s.observed<=w.complete_through
                WHERE $5 AND s.family='character_skills' AND s.character_id=$1::text::uuid
                    AND s.epoch=$2::numeric AND s.source_authority=$3
                    AND NOT public_projection_conflicted('character_skills')
                UNION ALL
                SELECT 'deaths', s.deaths, w.complete_through
                FROM public_deaths_v2 s
                JOIN public_deaths_v2_watermark w ON w.id=1 AND w.authority=s.authority
                    AND w.epoch=s.epoch AND s.observed<=w.complete_through
                WHERE $6 AND s.subject=$1 AND s.epoch=$2::numeric AND s.authority=$3
                    AND NOT public_projection_conflicted('character_deaths')
                    AND NOT EXISTS (
                        SELECT 1 FROM public_snapshots p
                        WHERE p.family='character_profile' AND p.subject=s.subject AND NOT p.is_watermark
                            AND p.epoch=s.epoch AND p.previous_snapshot->>'epoch'=p.epoch::text
                            AND p.previous_snapshot #>> '{payload,profile,0,world_id}' IS DISTINCT FROM $7
                            AND s.observed<p.watermark
                    )
            ) evidence
            WHERE through BETWEEN floor(extract(epoch FROM statement_timestamp()))::bigint-29
                              AND floor(extract(epoch FROM statement_timestamp()))::bigint+1",
        )
        .bind(&subject.character_id)
        .bind(&subject.epoch)
        .bind(&self.authority)
        .bind(guild_id)
        .bind(skills)
        .bind(deaths)
        .bind(&subject.world_id)
        .fetch_all(db)
        .await
    }
}

/// The account id is resolved internally. The concrete reader is also used by
/// the account badges page, so serving follows its current evidence policy.
pub(super) trait Selections: Send + Sync {
    fn public_badges(&self, owner: Uuid, profile: Uuid) -> SelectionFuture<'_, PublicView>;
    fn loyalty_character(&self, owner: Uuid) -> SelectionFuture<'_, Option<Uuid>>;
}
type SelectionFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

impl<E: Evidence> Selections for Service<E> {
    fn public_badges(&self, owner: Uuid, profile: Uuid) -> SelectionFuture<'_, PublicView> {
        Box::pin(async move { self.public(owner, profile).await.unwrap_or_default() })
    }

    fn loyalty_character(&self, owner: Uuid) -> SelectionFuture<'_, Option<Uuid>> {
        Box::pin(async move { Service::loyalty_character(self, owner).await.ok().flatten() })
    }
}

/// A candidate selection is never itself permission to publish. Its row
/// version lets the final profile fence discard changes during revalidation.
pub(super) type BadgeCandidate = (Uuid, String, String, Option<i64>);

pub(super) async fn badge_candidate(
    db: &mut PgConnection,
    profile: Uuid,
    world: &str,
    name: &str,
) -> Result<Option<BadgeCandidate>, sqlx::Error> {
    let rows = sqlx::query_as(
        "SELECT s.account_id,s.xmin::text,owner_snapshot.xmin::text,
             CASE WHEN cardinality(s.achievement_keys)>0 THEN
                 (SELECT activation_id FROM achievement_catalogue_revisions WHERE activated_at IS NOT NULL)
             END
         FROM account_characters c
         JOIN account_badge_selections s ON s.account_id=c.account_id AND s.profile_id=c.character_id
         JOIN account_character_snapshots owner_snapshot ON owner_snapshot.account_id=c.account_id
             AND NOT owner_snapshot.invalid
         JOIN account_character_feed f ON f.id=1 AND f.highest_epoch=f.watermark_epoch
             AND f.highest_epoch=owner_snapshot.projection_epoch AND f.source_authority=owner_snapshot.source_authority
             AND f.complete_through BETWEEN floor(extract(epoch FROM statement_timestamp()))::bigint-29
                                       AND floor(extract(epoch FROM statement_timestamp()))::bigint+1
         WHERE c.character_id=$1 AND c.world_id::text=$2 AND c.name=$3
           AND c.availability='AVAILABLE' AND (cardinality(s.badge_keys)>0 OR cardinality(s.achievement_keys)>0)
         LIMIT 2",
    )
    .bind(profile)
    .bind(world)
    .bind(name)
    .fetch_all(db)
    .await?;
    let mut rows = rows.into_iter();
    let first = rows.next();
    Ok(first.filter(|_| rows.next().is_none()))
}

#[derive(PartialEq, Eq, sqlx::FromRow)]
pub(super) struct AchievementCut {
    authority: String,
    epoch: String,
    revision: String,
    head_version: String,
    watermark_version: String,
    pub complete_through: i64,
}

/// Capture the covered head before reading the names and compare it under the
/// final projection lock. Both subject suppression and watermark expiry fail closed.
pub(super) async fn achievement_cut(
    db: &mut PgConnection,
    character: Uuid,
) -> Result<Option<AchievementCut>, sqlx::Error> {
    let cut: Option<AchievementCut> = sqlx::query_as(
        "SELECT h.source_authority AS authority, h.epoch::text AS epoch,
                h.revision::text AS revision, h.xmin::text AS head_version,
                w.xmin::text AS watermark_version, w.complete_through
         FROM achievement_feed_heads h
         JOIN public_character_families_v2_watermarks w
           ON w.family='character_achievements' AND w.source_authority=h.source_authority
           AND w.epoch=h.epoch
         JOIN public_projection_state p ON p.id=1 AND p.highest_epoch=h.epoch
         JOIN achievement_catalogue_revisions r ON r.activated_at IS NOT NULL
           AND r.activation_id=h.activation_id AND r.catalogue_revision=(h.body->0->>'catalogue_revision')
         WHERE h.character_id=$1 AND h.observed BETWEEN 1 AND w.complete_through
           AND NOT public_projection_conflicted(w.family,h.character_id::text)",
    )
    .bind(character)
    .fetch_optional(db)
    .await?;
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    Ok(cut.filter(|cut| fresh(cut.complete_through, now)))
}

pub(super) struct ProfileBadges {
    pub profile: Uuid,
    pub selection: BadgeCandidate,
    pub achievements: Option<AchievementCut>,
    pub values: PublicView,
}

pub(super) async fn profile_badges(
    db: &PgPool,
    selections: &dyn Selections,
    id: &str,
    world: &str,
    name: &str,
) -> Option<ProfileBadges> {
    let profile = Uuid::parse_str(id).ok()?;
    tokio::time::timeout(Duration::from_secs(1), async {
        let (selection, achievements) = {
            let mut connection = db.acquire().await.ok()?;
            let selection = badge_candidate(&mut connection, profile, world, name)
                .await
                .ok()??;
            let achievements = if selection.3.is_some() {
                achievement_cut(&mut connection, profile)
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };
            (selection, achievements)
        };
        let values = selections.public_badges(selection.0, profile).await;
        (values != PublicView::default()).then_some(ProfileBadges {
            profile,
            selection,
            achievements,
            values,
        })
    })
    .await
    .ok()
    .flatten()
}

pub(super) type Records = Vec<(String, Value, i64)>;

pub(super) fn assemble(records: Records, subject: &Subject, profile: &Value, now: i64) -> Details {
    let mut details = Details::default();
    for (kind, body, through) in records {
        if !fresh(through, now) {
            continue;
        }
        match kind.as_str() {
            "guild" => details.guild = guild(&body, subject, single(&profile["guild"])),
            "skills" => details.skills = skills(&body, &subject.world_id),
            "deaths" => details.deaths = deaths(&body, now),
            _ => {}
        }
    }
    details
}

pub(super) fn fresh(through: i64, now: i64) -> bool {
    (now.saturating_sub(29)..=now.saturating_add(1)).contains(&through)
}

fn single(value: &Value) -> Option<&Value> {
    let [record] = value.as_array()?.as_slice() else {
        return None;
    };
    Some(record)
}

fn guild(body: &Value, subject: &Subject, membership: Option<&Value>) -> Option<(String, String)> {
    let rank_level = membership?["rank_level"].as_u64()?;
    if !(1..=20).contains(&rank_level) {
        return None;
    }
    let record = single(body)?;
    if record["world_id"].as_str()? != subject.world_id {
        return None;
    }
    let members = record["members"].as_array()?;
    let ranks = record["ranks"].as_array()?;
    if members.len() > 2000 || !(3..=20).contains(&ranks.len()) {
        return None;
    }
    let mut matching_members = members
        .iter()
        .filter(|m| m["character_id"].as_str() == Some(subject.character_id.as_str()));
    if matching_members.next()?["rank_level"].as_u64()? != rank_level
        || matching_members.next().is_some()
    {
        return None;
    }
    let mut matching_ranks = ranks
        .iter()
        .filter(|r| r["level"].as_u64() == Some(rank_level));
    let rank = matching_ranks.next()?["name"].as_str()?;
    let guild = record["name"].as_str()?;
    if matching_ranks.next().is_some() || !super::valid_name(guild) || !super::valid_name(rank) {
        return None;
    }
    Some((guild.to_owned(), rank.to_owned()))
}

fn skills(body: &Value, world: &str) -> Option<[u16; 8]> {
    let record = single(body)?;
    if record["world_id"].as_str()? != world {
        return None;
    }
    let skill = |key: &str| u16::try_from(record[key].as_u64()?).ok();
    Some([
        skill("magic_level")?,
        skill("fist_level")?,
        skill("club_level")?,
        skill("sword_level")?,
        skill("axe_level")?,
        skill("distance_level")?,
        skill("shielding_level")?,
        skill("fishing_level")?,
    ])
}

fn deaths(body: &Value, now: i64) -> Option<Vec<Death>> {
    let records = body.as_array()?;
    if records.len() > 20 {
        return None;
    }
    let mut deaths = Vec::with_capacity(records.len());
    let mut ids = std::collections::HashSet::with_capacity(records.len());
    let mut previous = None;
    for record in records {
        let id = record["death_occurrence_id"].as_str()?;
        let occurred_at = record["occurred_at"].as_str()?.parse::<i64>().ok()?;
        let level = record["level"].as_str()?.parse::<u32>().ok()?;
        let key = (occurred_at, id);
        if !valid_id(id)
            || !ids.insert(id)
            || previous.is_some_and(|previous| key >= previous)
            || level == 0
            || occurred_at <= 0
            || occurred_at > now.saturating_add(1)
        {
            return None;
        }
        previous = Some(key);
        deaths.push(Death { occurred_at, level });
    }
    Some(deaths)
}
