//! Configured statistics read current public observations with a shared comparison cut.
use super::{Current, Daily, Error, History, PublicCharacter, SKILL_METRICS};
use oteryn_characters::lcfa::Settings;
use serde_json::Value;
use sqlx::PgPool;
use time::{Date, OffsetDateTime};
use uuid::Uuid;

pub(super) struct Evidence {
    db: PgPool,
    authority: String,
    ownership: Settings,
    skills_enabled: bool,
}

impl Evidence {
    pub(super) fn configured(db: PgPool) -> Option<Self> {
        let authority = std::env::var("PORTAL_PUBLIC_PROJECTIONS_AUTHORITY").ok()?;
        (oteryn_core::restricted_environment(|key| std::env::var(key).ok())
            && std::env::var("PORTAL_PUBLIC_PROJECTIONS_ENABLED").as_deref() == Ok("true")
            && (1..=128).contains(&authority.len())
            && authority
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b)))
        .then(|| Self {
            db,
            authority,
            ownership: oteryn_characters::overview::configured_projection(),
            skills_enabled: std::env::var("PORTAL_G4_SKILLS_SERVING_ENABLED").as_deref()
                == Ok("true"),
        })
    }

    pub(super) async fn history(
        &self,
        current: &impl Current,
        ids: &[Uuid],
        start: Date,
        end: Date,
    ) -> Result<Vec<(PublicCharacter, History)>, Error> {
        let before = self.read(ids, false).await?;
        let mut profiles = Vec::with_capacity(ids.len());
        for id in ids {
            profiles.push(current.character(*id).await?);
        }
        // A single committed statement cut covers every subject. Check the profile
        // revisions and the privacy/ownership generations spanning the Directory calls.
        let after = self.read(ids, self.skills_enabled).await?;
        before
            .into_iter()
            .zip(after)
            .zip(profiles)
            .map(|((before, row), public)| {
                if before.profile_epoch != row.profile_epoch
                    || before.profile_version != row.profile_version
                    || before.privacy_revision != row.privacy_revision
                    || before.ownership_epoch != row.ownership_epoch
                {
                    return Err(Error::Unavailable);
                }
                let profile = row.profile.as_ref().ok_or(Error::Unavailable)?;
                if profile["name"].as_str() != Some(public.name.as_str()) {
                    return Err(Error::Unavailable);
                }
                let history = row.observations(profile, public.permissions.skills, start, end)?;
                Ok((public, history))
            })
            .collect()
    }

    async fn read(&self, ids: &[Uuid], skills: bool) -> Result<Vec<Observation>, Error> {
        let rows = sqlx::query_as(
            "WITH clock AS (SELECT floor(extract(epoch FROM statement_timestamp()))::bigint AS now)
             SELECT w.epoch::text AS profile_epoch, p.version::text AS profile_version,
                    privacy.revision AS privacy_revision, ownership.highest_epoch AS ownership_epoch,
                    p.payload->'profile'->0 AS profile, p.watermark AS profile_observed,
                    s.body->0 AS skills, s.observed AS skills_observed
             FROM unnest($1::uuid[]) WITH ORDINALITY AS requested(id, position)
             CROSS JOIN clock
             JOIN community_privacy_revision privacy ON privacy.id=1
             JOIN account_character_feed ownership ON ownership.id=1
                 AND ownership.highest_epoch=ownership.watermark_epoch
                 AND ownership.source_authority=$2
                 AND ownership.complete_through BETWEEN clock.now-$3+$4 AND clock.now+$4
             JOIN public_projection_state fence ON fence.id=1
             JOIN public_snapshots w ON w.family='character_profile' AND w.subject='' AND w.is_watermark
                 AND w.epoch=fence.highest_epoch AND w.watermark BETWEEN clock.now-29 AND clock.now+1
                 AND NOT public_projection_conflicted(w.family)
             LEFT JOIN public_snapshots p ON p.family=w.family AND p.subject=requested.id::text
                 AND NOT p.is_watermark AND p.epoch=w.epoch AND p.watermark<=w.watermark
                 AND jsonb_array_length(p.payload->'profile')=1
             LEFT JOIN public_character_families_v2_watermarks sw ON $5 AND sw.family='character_skills'
                 AND sw.source_authority=$6 AND sw.epoch=w.epoch
                 AND sw.complete_through BETWEEN clock.now-29 AND clock.now+1
             LEFT JOIN public_character_families_v2 s ON s.family=sw.family AND s.character_id=requested.id
                 AND s.source_authority=sw.source_authority AND s.epoch=sw.epoch
                 AND s.observed BETWEEN clock.now-365*86400 AND sw.complete_through
                 AND NOT public_projection_conflicted(s.family,requested.id::text)
                 AND s.body->0->>'world_id'=p.payload->'profile'->0->>'world_id'
             WHERE NOT EXISTS (
                 SELECT 1 FROM account_characters c
                 JOIN accounts a ON a.id=c.account_id AND a.status='active'
                 JOIN account_character_snapshots snapshot ON snapshot.account_id=c.account_id
                 WHERE c.character_id=requested.id AND (snapshot.invalid
                     OR snapshot.projection_epoch IS DISTINCT FROM ownership.highest_epoch
                     OR snapshot.source_authority IS DISTINCT FROM ownership.source_authority)
             )
             ORDER BY requested.position",
        )
        .bind(ids)
        .bind(&self.ownership.source_authority)
        .bind(i64::from(self.ownership.freshness_seconds))
        .bind(i64::from(self.ownership.clock_uncertainty_seconds))
        .bind(skills)
        .bind(&self.authority)
        .fetch_all(&self.db)
        .await
        .map_err(|_| Error::Unavailable)?;
        if rows.len() != ids.len() {
            return Err(Error::Unavailable);
        }
        Ok(rows)
    }
}

#[derive(sqlx::FromRow)]
struct Observation {
    profile_epoch: String,
    profile_version: Option<String>,
    privacy_revision: i64,
    ownership_epoch: String,
    profile: Option<Value>,
    profile_observed: Option<i64>,
    skills: Option<Value>,
    skills_observed: Option<i64>,
}

impl Observation {
    fn observations(
        &self,
        profile: &Value,
        allow_skills: bool,
        start: Date,
        end: Date,
    ) -> Result<History, Error> {
        let level = decimal(profile, "level")
            .filter(|n| *n > 0)
            .ok_or(Error::Unavailable)?;
        let day = utc_day(self.profile_observed).ok_or(Error::Unavailable)?;
        let range = start..=end;
        let mut daily = Vec::new();
        let skills = allow_skills.then(|| self.progression()).flatten();
        if range.contains(&day) && skills.as_ref().is_none_or(|d| d.day != day) {
            daily.push(Daily {
                day,
                level,
                experience: None,
                skills: None,
                achievement_points: None,
                minutes_online: None,
            });
        }
        daily.extend(skills.filter(|d| range.contains(&d.day)));
        daily.sort_by_key(|d| d.day);

        // T65 retained rows lack per-row epoch and consent evidence. The current
        // publishers prove observations only, with no qualified event history.
        Ok(History {
            daily,
            events: Vec::new(),
        })
    }

    fn progression(&self) -> Option<Daily> {
        let body = self.skills.as_ref()?;
        let level = decimal(body, "level").filter(|n| (1..=u64::from(u32::MAX)).contains(n))?;
        let experience = decimal(body, "total_experience")?;
        let skills = SKILL_METRICS
            .into_iter()
            .map(|key| {
                let min = if key == "magic_level" { 0 } else { 10 };
                let value = body
                    .get(key)?
                    .as_u64()
                    .filter(|n| (min..=1000).contains(n))?;
                Some((key.to_owned(), Value::from(value)))
            })
            .collect::<Option<serde_json::Map<String, Value>>>()?;
        Some(Daily {
            day: utc_day(self.skills_observed)?,
            level,
            experience: Some(experience.to_string()),
            skills: Some(Value::Object(skills)),
            achievement_points: None,
            minutes_online: None,
        })
    }
}

fn utc_day(observed: Option<i64>) -> Option<Date> {
    Some(OffsetDateTime::from_unix_timestamp(observed?).ok()?.date())
}

fn decimal(body: &Value, key: &str) -> Option<u64> {
    let raw = body.get(key)?.as_str()?;
    let value: u64 = raw.parse().ok()?;
    (value.to_string() == raw).then_some(value)
}
