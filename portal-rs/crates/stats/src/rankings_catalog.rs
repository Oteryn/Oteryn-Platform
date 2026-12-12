use super::{Character, Error, Filters, Kind, Pvp, Ranking, Rankings};
use oteryn_characters::{overview, profile::authority::Authority};
use serde::Deserialize;
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use std::time::Duration;
use time::{Date, OffsetDateTime};
use uuid::Uuid;

const MAX_COHORT: i64 = 1_000;

#[derive(Clone)]
pub(super) struct GrowthCatalog {
    db: PgPool,
    source: String,
    ownership_source: String,
    privacy: Authority,
}

#[derive(sqlx::FromRow)]
struct Coverage {
    epoch: String,
    ownership_epoch: String,
    profile_through: i64,
    skills_through: i64,
    oldest_through: i64,
    legacy_profile: bool,
}

#[derive(PartialEq, sqlx::FromRow)]
struct Candidate {
    id: Uuid,
    profile: Option<Value>,
    profile_revision: String,
    profile_covered: bool,
    skills_revision: Option<String>,
    skills_covered: bool,
    skills_world: Option<String>,
    world_name: Option<String>,
    pvp_type: Option<String>,
    ownership_conflicted: bool,
}

#[derive(Deserialize)]
struct Profile {
    name: String,
    world_id: Uuid,
    vocation: u8,
}

impl GrowthCatalog {
    pub(super) fn configured(db: PgPool) -> Self {
        let on = |key| std::env::var(key).as_deref() == Ok("true");
        let source = if on("PORTAL_PUBLIC_PROJECTIONS_ENABLED")
            && on("PORTAL_G4_SKILLS_SERVING_ENABLED")
            && oteryn_core::restricted_environment(|key| std::env::var(key).ok())
        {
            std::env::var("PORTAL_PUBLIC_PROJECTIONS_AUTHORITY").unwrap_or_default()
        } else {
            String::new()
        };
        Self {
            source,
            ownership_source: overview::configured_projection().source_authority,
            privacy: Authority::configured(db.clone()),
            db,
        }
    }

    pub(super) fn availability(&self) -> Result<(), Error> {
        if !(1..=128).contains(&self.source.len())
            || !self
                .source
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
        {
            return Err(Error::Unavailable);
        }
        Ok(())
    }

    pub(super) async fn load(
        &self,
        kind: Kind,
        today: Date,
        filters: &Filters,
    ) -> Result<Ranking, Error> {
        self.availability()?;
        if !kind.is_growth() {
            return Err(Error::Unsupported);
        }
        tokio::time::timeout(Duration::from_secs(5), self.read(kind, today, filters))
            .await
            .map_err(|_| Error::Unavailable)?
    }

    async fn read(&self, kind: Kind, today: Date, filters: &Filters) -> Result<Ranking, Error> {
        // Establish one initial cut without holding locks across T45 lookups.
        let mut tx = self.db.begin().await?;
        sqlx::query("SET LOCAL lock_timeout = '1s'")
            .execute(&mut *tx)
            .await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        let revision: i64 =
            sqlx::query_scalar("SELECT revision FROM community_privacy_revision WHERE id=1")
                .fetch_one(&mut *tx)
                .await?;
        let coverage = self.coverage(&mut tx).await?;
        let candidates = self.candidates(&mut tx, &coverage).await?;
        tx.commit().await?;

        self.privacy.ready().await.map_err(|_| Error::Unavailable)?;
        let mut public = Vec::new();
        for candidate in &candidates {
            if let Some(character) = self.visible(candidate).await? {
                public.push(character);
            }
        }
        // Batch 13 supplies qualified experience in the existing daily facts.
        // Validate the entire visible cohort before applying the requested filters.
        let result = Rankings::from_facts(&self.db, public, kind, today, filters, true).await;

        // Publishers lock the ownership and projection fences before replacing
        // evidence. Check the privacy revision after the last fact read so an
        // overlapping hide cannot serve an earlier allow.
        let mut tx = self.db.begin().await?;
        sqlx::query("SET LOCAL lock_timeout = '1s'")
            .execute(&mut *tx)
            .await?;
        sqlx::query("SELECT id FROM account_character_feed WHERE id=1 FOR SHARE")
            .fetch_one(&mut *tx)
            .await?;
        let current_revision: i64 = sqlx::query_scalar(
            "SELECT revision FROM community_privacy_revision WHERE id=1 FOR SHARE",
        )
        .fetch_one(&mut *tx)
        .await?;
        if revision != current_revision {
            return Err(Error::Unavailable);
        }
        sqlx::query("SELECT id FROM public_projection_state WHERE id=1 FOR SHARE")
            .fetch_one(&mut *tx)
            .await?;
        let current = self.coverage(&mut tx).await?;
        if current.epoch != coverage.epoch
            || current.ownership_epoch != coverage.ownership_epoch
            || current.legacy_profile != coverage.legacy_profile
            || self.candidates(&mut tx, &current).await? != candidates
        {
            return Err(Error::Unavailable);
        }
        let fresh: bool = sqlx::query_scalar(
            "SELECT $1 >= floor(extract(epoch FROM statement_timestamp()))::bigint-29
                 AND $2 = (statement_timestamp() AT TIME ZONE 'UTC')::date",
        )
        .bind(current.oldest_through)
        .bind(today)
        .fetch_one(&mut *tx)
        .await?;
        if !fresh {
            return Err(Error::Unavailable);
        }
        tx.commit().await?;
        result
    }

    async fn coverage(&self, db: &mut PgConnection) -> Result<Coverage, Error> {
        // V1 stores a JSON-null watermark, while G-4 and LCFA retain their
        // configured authorities. The V1 ingest has already authenticated its source.
        sqlx::query_as(
            "SELECT f.highest_epoch::text AS epoch, l.highest_epoch AS ownership_epoch,
                    p.watermark AS profile_through, s.complete_through AS skills_through,
                    least(p.watermark, s.complete_through, l.complete_through) AS oldest_through,
                    p.payload='null'::jsonb AS legacy_profile
             FROM public_projection_state f
             JOIN public_snapshots p ON p.epoch=f.highest_epoch
             JOIN public_character_families_v2_watermarks s ON s.epoch=f.highest_epoch
             JOIN account_character_feed l ON l.id=1
             CROSS JOIN (SELECT floor(extract(epoch FROM statement_timestamp()))::bigint AS now) clock
             WHERE f.id=1 AND p.family='character_profile' AND p.is_watermark AND p.subject=''
               AND (p.payload='null'::jsonb OR p.payload->>'source_authority'=$1)
               AND s.family='character_skills' AND s.source_authority=$1
               AND l.source_authority=$2 AND l.highest_epoch=l.watermark_epoch
               AND p.watermark BETWEEN clock.now-29 AND clock.now+1
               AND s.complete_through BETWEEN clock.now-29 AND clock.now+1
               AND l.complete_through BETWEEN clock.now-29 AND clock.now+1
               AND NOT public_projection_conflicted(p.family,
                   CASE WHEN p.payload='null'::jsonb THEN NULL ELSE '' END)
               AND NOT public_projection_conflicted(s.family,
                   CASE WHEN p.payload='null'::jsonb THEN NULL ELSE '' END)",
        )
        .bind(&self.source)
        .bind(&self.ownership_source)
        .fetch_optional(db)
        .await?
        .ok_or(Error::MissingGameData)
    }

    async fn candidates(
        &self,
        db: &mut PgConnection,
        coverage: &Coverage,
    ) -> Result<Vec<Candidate>, Error> {
        let rows: Vec<Candidate> = sqlx::query_as(
            "SELECT p.subject::uuid AS id, p.payload->'profile'->0 AS profile,
                    p.version::text AS profile_revision,
                    p.watermark <= $2 AS profile_covered,
                    s.revision::text AS skills_revision,
                    coalesce(s.observed <= $3, false) AS skills_covered,
                    s.body->0->>'world_id' AS skills_world,
                    w.name AS world_name, w.pvp_type,
                    EXISTS (
                        SELECT 1 FROM account_characters c
                        JOIN accounts a ON a.id=c.account_id
                        JOIN account_character_snapshots o ON o.account_id=c.account_id
                        WHERE c.character_id=p.subject::uuid AND a.status='active'
                          AND (o.invalid OR o.projection_epoch IS DISTINCT FROM $6
                               OR o.source_authority IS DISTINCT FROM $7)
                    ) AS ownership_conflicted
             FROM public_snapshots p
             LEFT JOIN public_character_families_v2 s ON s.family='character_skills'
                  AND s.character_id=p.subject::uuid AND s.epoch=p.epoch AND s.source_authority=$4
             LEFT JOIN world_status w ON w.id=(p.payload->'profile'->0->>'world_id')::uuid
             WHERE p.family='character_profile' AND NOT p.is_watermark AND p.epoch=$1::text::numeric
               AND (p.payload->>'source_authority'=$4
                    OR ($8 AND NOT (p.payload ? 'source_authority')))
               AND NOT public_projection_conflicted(p.family,p.subject)
               AND NOT public_projection_conflicted('character_skills',p.subject)
             ORDER BY p.subject LIMIT $5",
        )
        .bind(&coverage.epoch)
        .bind(coverage.profile_through)
        .bind(coverage.skills_through)
        .bind(&self.source)
        .bind(MAX_COHORT + 1)
        .bind(&coverage.ownership_epoch)
        .bind(&self.ownership_source)
        .bind(coverage.legacy_profile)
        .fetch_all(db)
        .await?;
        if rows.len() > MAX_COHORT as usize || rows.iter().any(|row| !row.profile_covered) {
            return Err(Error::Unavailable);
        }
        Ok(rows)
    }

    async fn visible(&self, candidate: &Candidate) -> Result<Option<Character>, Error> {
        let Some(profile) = &candidate.profile else {
            return Ok(None);
        };
        let profile = Profile::deserialize(profile).map_err(|_| Error::Unavailable)?;
        let Some(vocation) = super::ranking_vocation(profile.vocation) else {
            return Ok(None);
        };
        let world = profile.world_id.to_string();
        let preferences = self
            .privacy
            .reference(
                candidate.id,
                &world,
                &profile.name,
                OffsetDateTime::now_utc().unix_timestamp(),
            )
            .await
            .map_err(|_| Error::Unavailable)?;
        if !preferences.is_some_and(|p| !p.hidden && p.show_skills) {
            return Ok(None);
        }
        if !candidate.skills_covered {
            return Err(Error::Unavailable);
        }
        // A covered empty body is the producer's explicit suppression.
        let Some(skills_world) = &candidate.skills_world else {
            return Ok(None);
        };
        if skills_world != &world {
            return Err(Error::Unavailable);
        }
        let pvp = match candidate.pvp_type.as_deref() {
            Some("open") => Pvp::Open,
            Some("optional") => Pvp::Optional,
            Some("hardcore") => Pvp::Hardcore,
            _ => return Err(Error::Unavailable),
        };
        Ok(Some(Character {
            id: candidate.id,
            name: profile.name,
            world: profile.world_id,
            world_name: candidate.world_name.clone().ok_or(Error::Unavailable)?,
            vocation,
            pvp,
            created: None,
        }))
    }
}
