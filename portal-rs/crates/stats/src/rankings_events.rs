use super::{Character, Error, Filters, Kind, Pvp, Ranking, Rankings};
use sqlx::{PgPool, Postgres, Row, Transaction};
use time::Date;

/// The configured catalog reads the complete public cut and the corresponding
/// current ownership and preference data for the cohort in one bounded read.
#[derive(Clone)]
pub(super) struct EventCatalog {
    db: PgPool,
    authority: String,
    roster: oteryn_characters::lcfa::Settings,
    enabled: bool,
}

impl EventCatalog {
    pub(super) fn configured(db: PgPool) -> Self {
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
        }
    }

    async fn read(&self) -> Result<(Transaction<'static, Postgres>, Vec<Character>, i64), Error> {
        self.availability()?;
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
        let (epoch, through, deadline, legacy_profile) = sqlx::query_as::<
            _,
            (String, i64, i64, bool),
        >(
            "WITH clock AS (SELECT floor(extract(epoch FROM statement_timestamp()))::bigint AS now)
             SELECT w.epoch::text,w.watermark,least(w.watermark+29,f.complete_through+$3-$4),
                    w.payload='null'::jsonb
             FROM public_projection_state p
             JOIN public_snapshots w ON w.epoch=p.highest_epoch
                 AND w.family='character_profile' AND w.subject='' AND w.is_watermark
             CROSS JOIN account_character_feed f CROSS JOIN clock
             WHERE p.id=1 AND f.id=1 AND f.highest_epoch=f.watermark_epoch
               AND (w.payload='null'::jsonb OR w.payload->>'source_authority'=$1)
               AND f.source_authority=$2
               AND w.watermark BETWEEN clock.now-29 AND clock.now+1
               AND f.complete_through BETWEEN clock.now-$3+$4 AND clock.now+$4
               AND f.observed_at <= clock.now+$4
               AND NOT public_projection_conflicted(w.family,'')",
        )
        .bind(&self.authority)
        .bind(&self.roster.source_authority)
        .bind(i64::from(self.roster.freshness_seconds))
        .bind(i64::from(self.roster.clock_uncertainty_seconds))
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
                   AND s.watermark <= $2
                   AND (s.payload->>'source_authority'=$3
                        OR ($4 AND NOT (s.payload ? 'source_authority')))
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
               AND p.profile->>'vocation' ~ '^[0-9]$'
               AND uuid_extract_version(a.id)=7 AND uuid_extract_version(c.character_id)=7
               AND a.email_verified_at IS NOT NULL AND NOT a.character_profiles_hidden AND NOT pref.hidden
               AND NOT public_projection_conflicted('character_profile',p.subject)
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
        .bind(legacy_profile)
        .fetch_all(&mut *tx)
        .await?;
        if rows.len() > 100_000 {
            return Err(Error::Unavailable);
        }
        let mut characters = Vec::with_capacity(rows.len());
        for row in rows {
            let id = row
                .try_get::<&str, _>("vocation")?
                .parse()
                .map_err(|_| Error::Unavailable)?;
            let Some(vocation) = super::ranking_vocation(id) else {
                continue;
            };
            let pvp = match row.try_get::<&str, _>("pvp_type")? {
                "open" => Pvp::Open,
                "optional" => Pvp::Optional,
                "hardcore" => Pvp::Hardcore,
                _ => return Err(Error::Unavailable),
            };
            characters.push(Character {
                id: row.try_get("character_id")?,
                name: row.try_get("name")?,
                world: row.try_get("world_id")?,
                world_name: row.try_get("world_name")?,
                vocation,
                pvp,
                created: None,
            });
        }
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

impl EventCatalog {
    pub(super) fn availability(&self) -> Result<(), Error> {
        if !self.enabled {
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
        let (mut tx, characters, deadline) = self.read().await?;
        let ids: Vec<_> = characters.iter().map(|c| c.id).collect();
        let ranking =
            Rankings::from_facts(&mut *tx, characters, kind, today, filters, false).await?;
        if ranking.total == 0 {
            let covered: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT FROM stats_character_daily b WHERE b.character_ref=ANY($1) AND b.day <= $2
                       AND EXISTS (SELECT FROM stats_character_daily a
                                   WHERE a.character_ref=b.character_ref AND a.day < b.day)
                 )",
            )
            .bind(&ids)
            .bind(today)
            .fetch_one(&mut *tx)
            .await?;
            if !covered {
                return Err(Error::Unavailable);
            }
        }
        finish_read(tx, deadline).await?;
        Ok(ranking)
    }
}
