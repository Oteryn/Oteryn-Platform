//! Qualified G-4 experience samples for the current UTC day.
use crate::store;
use serde_json::Value;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

pub(super) struct Sources {
    public: String,
    ownership: String,
}

fn authority_valid(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
}

impl Sources {
    pub(super) fn configured(lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        if !oteryn_core::restricted_environment(&lookup)
            || ![
                "PORTAL_PUBLIC_PROJECTIONS_ENABLED",
                "PORTAL_G4_SKILLS_SERVING_ENABLED",
                "OTERYN_CHARACTER_PROFILES_ENABLED",
                "OTERYN_LCFA_ENABLED",
            ]
            .into_iter()
            .all(|key| lookup(key).as_deref() == Some("true"))
        {
            return None;
        }
        Some(Self {
            public: lookup("PORTAL_PUBLIC_PROJECTIONS_AUTHORITY").filter(|s| authority_valid(s))?,
            ownership: lookup("OTERYN_LCFA_SOURCE_AUTHORITY").filter(|s| authority_valid(s))?,
        })
    }

    pub(super) async fn capture(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        as_of: Option<i64>,
    ) -> Result<(), sqlx::Error> {
        // The caller holds the public epoch fence and the statistics write lock.
        // Share the LCFA feed and then the privacy revision in publisher order.
        // The next statement sees the ownership/preferences committed at that cut.
        sqlx::query("SET LOCAL lock_timeout = '5s'")
            .execute(&mut **tx)
            .await?;
        sqlx::query("SELECT id FROM account_character_feed WHERE id=1 FOR SHARE")
            .fetch_one(&mut **tx)
            .await?;
        sqlx::query("SELECT id FROM community_privacy_revision WHERE id=1 FOR SHARE")
            .fetch_one(&mut **tx)
            .await?;
        let now = match as_of {
            Some(now) => now,
            None => {
                sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
                    .fetch_one(&mut **tx)
                    .await?
            }
        };
        let day = super::date(now)?;
        let from = day.midnight().assume_utc().unix_timestamp();
        // V1 profile rows come from the authenticated ingest and share its epoch.
        // Both watermarks must cover the skills observation. Only an actual
        // skills observation on this UTC day can supply experience for the day.
        let rows: Vec<(Uuid, i64, String, Value, bool)> = sqlx::query_as(
            "SELECT k.character_id,k.observed,xp.value::text,p.payload->'profile'->0,
                    d.character_ref IS NOT NULL
             FROM public_projection_state e
             JOIN public_character_families_v2_watermarks kw
               ON kw.family='character_skills' AND kw.epoch=e.highest_epoch AND kw.source_authority=$1
             JOIN public_character_families_v2 k
               ON k.family=kw.family AND k.epoch=kw.epoch AND k.source_authority=kw.source_authority
             JOIN public_snapshots pw
               ON pw.family='character_profile' AND pw.subject='' AND pw.is_watermark AND pw.epoch=k.epoch
             JOIN public_snapshots p
               ON p.family=pw.family AND p.subject=k.character_id::text AND NOT p.is_watermark
              AND p.epoch=pw.epoch AND p.watermark<=pw.watermark
             JOIN account_character_feed f
               ON f.id=1 AND f.highest_epoch=f.watermark_epoch AND f.source_authority=$2
             LEFT JOIN stats_character_daily d ON d.character_ref=k.character_id AND d.day=$3
             CROSS JOIN LATERAL (
                 SELECT CASE WHEN jsonb_typeof(k.body->0->'total_experience')='string'
                              AND k.body->0->>'total_experience' ~ '^(0|[1-9][0-9]{0,18})$'
                             THEN (k.body->0->>'total_experience')::numeric END AS value
             ) xp
             WHERE e.id=1
               AND kw.complete_through BETWEEN $5::bigint-29 AND $5+1
               AND pw.watermark BETWEEN $5-29 AND $5+1
               AND f.complete_through BETWEEN $5-29 AND $5+1
               AND k.observed >= $4::bigint AND k.observed < $4+86400
               AND k.observed <= least(kw.complete_through,pw.watermark)
               AND NOT public_projection_conflicted(k.family,k.character_id::text)
               AND NOT public_projection_conflicted(p.family)
               AND p.payload->>'character_id'=p.subject
               AND p.payload->'profile'->1 IS NULL
               AND k.body->0->>'world_id'=p.payload->'profile'->0->>'world_id'
               AND xp.value BETWEEN 0 AND 9223372036854775807
               AND d.experience IS DISTINCT FROM xp.value
               AND ((d.character_ref IS NULL AND p.watermark < $4)
                 OR (d.world::text=p.payload->'profile'->0->>'world_id'
                     AND d.name=p.payload->'profile'->0->>'name' AND d.observed_at>=p.watermark))
               AND (SELECT count(*)=1 AND bool_and(owner.allowed)
                    FROM (
                        SELECT NOT s.invalid AND s.projection_epoch=f.highest_epoch
                               AND s.source_authority=f.source_authority
                               AND s.source_observed_at<=f.complete_through
                               AND a.email_verified_at IS NOT NULL AND NOT a.character_profiles_hidden
                               AND pref.hidden IS FALSE AND pref.show_skills IS TRUE
                               AND c.world_id::text=p.payload->'profile'->0->>'world_id'
                               AND c.name=p.payload->'profile'->0->>'name' AS allowed
                        FROM account_characters c
                        JOIN accounts a ON a.id=c.account_id AND a.status='active'
                        LEFT JOIN account_character_snapshots s ON s.account_id=a.id
                        LEFT JOIN character_profiles pref ON pref.account_id=a.id AND pref.character_id=c.character_id
                        WHERE c.character_id=k.character_id
                        LIMIT 2
                    ) owner)
             ORDER BY k.character_id
             LIMIT 100",
        )
        .bind(&self.public)
        .bind(&self.ownership)
        .bind(day)
        .bind(from)
        .bind(now)
        .fetch_all(&mut **tx)
        .await?;
        for (character, observed, experience, profile, has_daily) in rows {
            if has_daily {
                sqlx::query(
                    "UPDATE stats_character_daily SET experience=$3::text::numeric
                     WHERE character_ref=$1 AND day=$2",
                )
                .bind(character)
                .bind(day)
                .bind(experience)
                .execute(&mut **tx)
                .await?;
            } else {
                // A fresh profile watermark can still cover an unchanged profile
                // on a new day. The skills observation supplies the sample date.
                store::partitions(tx, day).await?;
                let sample =
                    super::profile_snapshot(character, day, observed, &profile, Some(experience))?;
                store::snapshot(tx, &sample).await?;
            }
        }
        Ok(())
    }
}
