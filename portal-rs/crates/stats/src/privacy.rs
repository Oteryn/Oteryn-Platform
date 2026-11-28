//! Fresh T45/T09c policy for statistics; source qualification is a separate gate.
use crate::store::{PermissionFuture, Permissions, Visibility};
use sqlx::PgPool;
use uuid::Uuid;
#[derive(Clone, Debug)]
pub struct Authority {
    inner: oteryn_characters::profile::authority::Authority,
    enabled: bool,
}
impl Authority {
    pub fn new(inner: oteryn_characters::profile::authority::Authority) -> Self {
        Self {
            inner,
            enabled: true,
        }
    }
    pub fn configured(db: PgPool) -> Self {
        Self {
            inner: oteryn_characters::profile::authority::Authority::configured(db),
            enabled: std::env::var("OTERYN_CHARACTER_PROFILES_ENABLED").as_deref() == Ok("true"),
        }
    }
    pub fn enabled(&self) -> bool {
        self.enabled
    }
}
impl Visibility for Authority {
    fn current_permissions(&self, id: Uuid) -> PermissionFuture<'_> {
        Box::pin(async move {
            let Some(p) = self
                .inner
                .current(id, time::OffsetDateTime::now_utc().unix_timestamp())
                .await
                .ok()
                .flatten()
                .filter(|p| !p.hidden)
            else {
                return Permissions::default();
            };
            Permissions {
                visible: true,
                skills: p.show_skills,
                online: p.show_online_time,
                guild: p.show_guild,
                deaths: p.show_deaths,
            }
        })
    }
}

/// Coordinator update: no accepted statistics contract/producer. This source
/// qualification gate is independent of T45 privacy and cannot be enabled by flags.
pub const GAME_STATISTICS_ACCEPTED: bool = false;

#[derive(Clone, Debug)]
pub struct GuildSource {
    db: PgPool,
    privacy: Authority,
    source_authority: String,
}

#[derive(serde::Deserialize)]
struct GuildPublication {
    guild_id: Uuid,
    contract_version: u8,
    source_authority: String,
    guild: Vec<ProjectedGuild>,
}

#[derive(serde::Deserialize)]
struct ProjectedGuild {
    world_id: Uuid,
    name: String,
    founded_at: String,
    members: Vec<ProjectedMember>,
}

#[derive(serde::Deserialize)]
struct ProjectedMember {
    character_id: Uuid,
    name: String,
    rank_level: u8,
}

#[derive(serde::Deserialize)]
struct GuildProfile {
    world_id: Uuid,
    name: String,
    level: String,
    experience: Option<String>,
    guild_visible: bool,
    guild: Vec<Membership>,
}

#[derive(serde::Deserialize)]
struct Membership {
    guild_id: Uuid,
    rank_level: u8,
}

impl GuildSource {
    pub fn configured(db: PgPool) -> Self {
        let get = |key: &str| std::env::var(key).ok();
        Self {
            privacy: Authority::configured(db.clone()),
            db,
            source_authority: if oteryn_core::restricted_environment(get) {
                get("PORTAL_PUBLIC_PROJECTIONS_AUTHORITY").unwrap_or_default()
            } else {
                String::new()
            },
        }
    }

    async fn profile(&self, character: Uuid) -> Result<Option<GuildProfile>, crate::guilds::Error> {
        use crate::guilds::Error;
        let value: Option<sqlx::types::Json<GuildProfile>> = sqlx::query_scalar(
            "SELECT s.payload->'profile'->0
             FROM public_snapshots s
             JOIN public_projection_state f ON f.id=1 AND f.highest_epoch=s.epoch
             JOIN public_snapshots w ON w.family=s.family AND w.subject='' AND w.is_watermark
                AND w.epoch=s.epoch AND s.watermark <= w.watermark
             WHERE s.family='character_profile' AND s.subject=$1 AND NOT s.is_watermark
                AND jsonb_array_length(s.payload->'profile')=1",
        )
        .bind(character.to_string())
        .fetch_optional(&self.db)
        .await
        .map_err(|_| Error::Unavailable)?;
        Ok(value.map(|v| v.0))
    }

    async fn allows_reference(
        &self,
        character: Uuid,
        world: Uuid,
        name: &str,
    ) -> Result<bool, crate::guilds::Error> {
        let preferences = self
            .privacy
            .inner
            .reference(
                character,
                &world.to_string(),
                name,
                time::OffsetDateTime::now_utc().unix_timestamp(),
            )
            .await
            .map_err(|_| crate::guilds::Error::Unavailable)?;
        Ok(preferences.is_some_and(|p| !p.hidden && p.show_guild))
    }
}
impl Visibility for GuildSource {
    fn current_permissions(&self, id: Uuid) -> PermissionFuture<'_> {
        self.privacy.current_permissions(id)
    }
}
impl crate::guilds::Source for GuildSource {
    fn disclosure_cut<'a>(
        &'a self,
        subjects: &'a [Uuid],
    ) -> crate::guilds::GuildFuture<'a, Option<crate::guilds::DisclosureCut>> {
        Box::pin(async move {
            use crate::guilds::{DisclosureCut, Error};
            if !(1..=128).contains(&self.source_authority.len())
                || !self
                    .source_authority
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
            {
                return Err(Error::Unavailable);
            }
            self.privacy
                .inner
                .ready()
                .await
                .map_err(|_| Error::Unavailable)?;
            // G-4 publishers replace the state row even at the same epoch.
            // V1 profile ingest checks authority at admission and stores no authority.
            // LCFA can mark a subject invalid without changing its feed or ownership rows.
            let (projection, ownership, privacy) = sqlx::query_as(
                "SELECT f.xmin::text, a.xmin::text, r.revision
                 FROM public_projection_state f
                 JOIN public_snapshots g ON g.family='guild' AND g.subject='v2'
                    AND g.is_watermark AND g.epoch=f.highest_epoch
                 JOIN public_snapshots p ON p.family='character_profile' AND p.subject=''
                    AND p.is_watermark AND p.epoch=f.highest_epoch
                 JOIN account_character_feed a ON a.id=1
                 JOIN community_privacy_revision r ON r.id=1
                 WHERE f.id=1 AND NOT public_projection_conflicted('guild')
                    AND NOT public_projection_conflicted('character_profile')
                    AND g.payload->'contract_version'='2'::jsonb
                    AND g.payload->>'source_authority'=$1
                    AND least(g.watermark,p.watermark) >= floor(extract(epoch FROM now()))::bigint-29
                    AND greatest(g.watermark,p.watermark) <= floor(extract(epoch FROM now()))::bigint+1
                    AND NOT EXISTS (
                        SELECT FROM account_characters c
                        JOIN account_character_snapshots s USING(account_id)
                        JOIN accounts owner ON owner.id=c.account_id AND owner.status='active'
                        WHERE c.character_id=ANY($2) AND s.invalid
                    )",
            )
            .bind(&self.source_authority)
            .bind(subjects)
            .fetch_one(&self.db)
            .await
            .map_err(|_| Error::Unavailable)?;
            Ok(Some(DisclosureCut {
                projection,
                ownership,
                privacy,
            }))
        })
    }

    fn current_guilds(&self) -> crate::guilds::GuildFuture<'_> {
        Box::pin(async move {
            use crate::guilds::{Error, Guild, Member};
            let rows: Vec<(String, sqlx::types::Json<GuildPublication>, bool)> = sqlx::query_as(
                "SELECT s.subject, s.payload, s.watermark <= w.watermark
                 FROM public_snapshots s
                 JOIN public_projection_state f ON f.id=1 AND f.highest_epoch=s.epoch
                 JOIN public_snapshots w ON w.family=s.family AND w.subject='v2'
                    AND w.is_watermark AND w.epoch=s.epoch
                 WHERE s.family='guild' AND NOT s.is_watermark ORDER BY s.subject LIMIT 1001",
            )
            .fetch_all(&self.db)
            .await
            .map_err(|_| Error::Unavailable)?;
            if rows.len() > 1000 {
                return Err(Error::Unavailable);
            }
            let mut result = Vec::new();
            for (subject, sqlx::types::Json(payload), complete) in rows {
                let id = payload.guild_id;
                if !complete
                    || payload.contract_version != 2
                    || payload.source_authority != self.source_authority
                    || id.to_string() != subject
                {
                    return Err(Error::Unavailable);
                }
                let g = match payload.guild.as_slice() {
                    [] => continue,
                    [record] => record,
                    _ => return Err(Error::Unavailable),
                };
                if g.members.len() > 2000 {
                    return Err(Error::Unavailable);
                }
                let world = g.world_id;
                let mut members = Vec::new();
                for m in &g.members {
                    let Some(p) = self.profile(m.character_id).await? else {
                        continue;
                    };
                    if p.world_id != world
                        || p.name != m.name
                        || !p.guild_visible
                        || !matches!(p.guild.as_slice(), [g] if g.guild_id == id && g.rank_level == m.rank_level)
                    {
                        continue;
                    }
                    members.push(Member {
                        id: m.character_id,
                        rank: m.rank_level,
                        name: p.name,
                        level: p.level.parse().ok(),
                        experience: p.experience.and_then(|v| v.parse().ok()),
                    });
                }
                result.push(Guild {
                    id,
                    world,
                    name: g.name.clone(),
                    founded_at: g.founded_at.parse().map_err(|_| Error::Unavailable)?,
                    members,
                });
            }
            Ok(result)
        })
    }

    fn member_visible<'a>(
        &'a self,
        world: Uuid,
        member: &'a crate::guilds::Member,
    ) -> crate::guilds::GuildFuture<'a, bool> {
        Box::pin(self.allows_reference(member.id, world, &member.name))
    }

    fn former_member_name<'a>(
        &'a self,
        guild: &'a crate::guilds::Guild,
        id: Uuid,
        _observed_name: &'a str,
    ) -> crate::guilds::GuildFuture<'a, Option<String>> {
        Box::pin(async move {
            let Some(p) = self.profile(id).await? else {
                return Ok(None);
            };
            // An assertion of current membership must agree with the current
            // roster. A former member can be shown under a verified current name.
            if p.world_id != guild.world
                || !p.guild_visible
                || p.guild.len() > 1
                || p.guild.iter().any(|m| m.guild_id == guild.id)
            {
                return Ok(None);
            }
            Ok(self
                .allows_reference(id, guild.world, &p.name)
                .await?
                .then_some(p.name))
        })
    }
}

/// Narrows a qualified ownership-history provider with current T45/T09c floors.
/// The provider must still establish owned_since and retained-set coverage; LCFA
/// alone has no ownership-history boundary and cannot fabricate one.
#[derive(Debug)]
pub struct OnlineOwner<P> {
    pub ownership: P,
    pub privacy: Authority,
}
impl<P> OnlineOwner<P> {
    pub fn configured(db: PgPool, ownership: P) -> Self {
        Self {
            ownership,
            privacy: Authority::configured(db),
        }
    }
}
impl<P: crate::rankings::online::OwnerPolicy> crate::rankings::online::OwnerPolicy
    for OnlineOwner<P>
{
    fn characters(&self, account: Uuid, now: i64) -> crate::rankings::online::OwnerFuture<'_> {
        Box::pin(async move {
            let mut result = Vec::new();
            for c in self.ownership.characters(account, now).await? {
                let p = self.privacy.current_permissions(c.character).await;
                if p.visible && p.online {
                    result.push(c);
                }
            }
            Ok(result)
        })
    }
}

#[cfg(test)]
#[path = "guilds/source_tests.rs"]
mod guild_source_tests;
