//! Fresh, owner-opted-in G-4 progression and the watch worker's durable handoff.
use sqlx::{PgConnection, Postgres, Transaction};

pub(crate) struct Settings {
    pub(crate) authority: String,
    pub(crate) ownership_authority: String,
}

impl Settings {
    pub(super) fn configured() -> Option<Self> {
        let on = |key: &str| std::env::var(key).as_deref() == Ok("true");
        if !oteryn_core::restricted_environment(|key| std::env::var(key).ok())
            || !on("PORTAL_PUBLIC_PROJECTIONS_ENABLED")
            || !on("PORTAL_G4_SKILLS_SERVING_ENABLED")
            || !on("OTERYN_CHARACTER_PROFILES_ENABLED")
        {
            return None;
        }
        let ownership = oteryn_characters::overview::configured_projection();
        let authority = std::env::var("PORTAL_PUBLIC_PROJECTIONS_AUTHORITY").ok()?;
        let valid = |value: &str| {
            (1..=128).contains(&value.len())
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
        };
        if !ownership.enabled || !valid(&ownership.source_authority) || !valid(&authority) {
            return None;
        }
        Some(Self {
            authority,
            ownership_authority: ownership.source_authority,
        })
    }
}

pub(super) async fn poll(
    tx: &mut Transaction<'_, Postgres>,
    settings: &Settings,
) -> Result<usize, sqlx::Error> {
    // The caller already holds the public epoch fence. Transfer receipts and
    // ownership feed updates must be stable through the sampling transaction.
    sqlx::query(
        "SELECT set_config('lock_timeout','1s',true),set_config('statement_timeout','2500ms',true)",
    )
    .execute(&mut **tx)
    .await?;
    sqlx::query("SELECT pg_advisory_xact_lock_shared(22005160000)")
        .execute(&mut **tx)
        .await?;
    sqlx::query("SELECT id FROM account_character_feed WHERE id=1 FOR SHARE")
        .fetch_one(&mut **tx)
        .await?;
    sqlx::query("SELECT id FROM community_privacy_revision WHERE id=1 FOR SHARE")
        .fetch_one(&mut **tx)
        .await?;

    // All writes use the same qualified cut. The cursor advances even when a
    // day's first sample already exists, so intra-day level-ups can be handed off.
    // Gaps between revisions are valid for sampling, but can hide a suppressed
    // cut, so only consecutive, privacy-continuous revisions can alert.
    let count = sqlx::query(
        "WITH clock AS MATERIALIZED (
            SELECT floor(extract(epoch FROM clock_timestamp()))::bigint AS now
        ), qualified AS MATERIALIZED (
            SELECT opt.character_id, s.source_authority, s.epoch, s.revision, s.observed,
                   c.world_id, (s.body->0->>'character_revision')::numeric AS character_revision,
                   (s.body->0->>'level')::bigint AS level,
                   (s.body->0->>'total_experience')::numeric AS experience,
                   (s.body->0) - ARRAY['world_id','character_revision','level','total_experience'] AS skills,
                   a.privacy_revision, f.highest_epoch AS ownership_epoch,
                   greatest(profile_privacy.updated_at,a.updated_at,opt.opted_in_at) AS privacy_at,
                   opt.last_authority, opt.last_epoch, opt.last_revision,
                   opt.last_observed, opt.last_level, opt.last_ownership_epoch,
                   opt.last_privacy_revision, opt.last_privacy_at
            FROM stats_g4_opt_ins opt
            JOIN public_character_families_v2 s ON s.family='character_skills'
                AND s.character_id=opt.character_id AND s.source_authority=$1
            JOIN public_projection_state e ON e.id=1 AND e.highest_epoch=s.epoch
            JOIN public_character_families_v2_watermarks w ON w.family=s.family
                AND w.epoch=s.epoch AND w.source_authority=s.source_authority
            JOIN public_snapshots profile ON profile.family='character_profile'
                AND profile.subject=s.character_id::text AND profile.epoch=s.epoch
                AND NOT profile.is_watermark
            JOIN public_snapshots pw ON pw.family=profile.family AND pw.subject=''
                AND pw.is_watermark AND pw.epoch=profile.epoch
            JOIN accounts a ON a.id=opt.account_id
            JOIN character_profiles p ON p.account_id=a.id AND p.character_id=opt.character_id
            -- An account-wide hide can be toggled from any character's settings.
            JOIN LATERAL (
                SELECT updated_at FROM character_profiles
                WHERE account_id=a.id ORDER BY updated_at DESC LIMIT 1
            ) profile_privacy ON true
            JOIN account_characters c ON c.account_id=a.id AND c.character_id=opt.character_id
            JOIN account_character_snapshots o ON o.account_id=a.id AND NOT o.invalid
                AND o.source_authority=$2
            JOIN account_character_feed f ON f.id=1 AND f.highest_epoch=o.projection_epoch
                AND f.watermark_epoch=f.highest_epoch AND f.source_authority=o.source_authority
            LEFT JOIN LATERAL (
                SELECT cmd.target_account_id, cmd.updated_at, cmd.receipt_json::jsonb AS receipt
                FROM character_commands cmd
                WHERE cmd.command='TransferCharacterOwnership'
                    AND cmd.binding_json::jsonb->>'character_id'=c.character_id::text
                    AND cmd.state='TERMINAL' AND cmd.receipt_json::jsonb->>'outcome'='COMMITTED'
                ORDER BY cmd.source_revision DESC LIMIT 1
            ) transfer ON true
            CROSS JOIN clock t
            WHERE NOT public_projection_conflicted(s.family)
                AND NOT public_projection_conflicted(profile.family)
                AND w.complete_through BETWEEN t.now-29 AND t.now+1
                AND pw.watermark BETWEEN t.now-29 AND t.now+1
                AND f.complete_through BETWEEN t.now-29 AND t.now+1
                AND s.observed BETWEEN t.now-29 AND least(w.complete_through,pw.watermark,f.complete_through)
                AND profile.watermark <= pw.watermark AND o.source_observed_at <= f.complete_through
                AND jsonb_array_length(s.body)=1 AND jsonb_array_length(profile.payload->'profile')=1
                AND s.body->0->>'world_id'=c.world_id::text
                AND profile.payload->'profile'->0->>'world_id'=c.world_id::text
                AND profile.payload->'profile'->0->>'name'=c.name
                AND a.status='active' AND a.email_verified_at IS NOT NULL
                AND NOT a.character_profiles_hidden AND NOT p.hidden AND p.show_skills
                AND uuid_extract_version(a.id)=7 AND uuid_extract_version(c.character_id)=7
                AND c.availability='AVAILABLE'
                AND s.observed > extract(epoch FROM greatest(profile_privacy.updated_at,a.updated_at,opt.opted_in_at))+1
                AND NOT EXISTS (
                    SELECT 1 FROM account_characters other
                    WHERE other.character_id=c.character_id AND other.account_id<>a.id
                )
                AND NOT EXISTS (
                    SELECT 1 FROM character_commands cmd
                    WHERE cmd.command='TransferCharacterOwnership'
                        AND cmd.binding_json::jsonb->>'character_id'=c.character_id::text
                        AND cmd.state='PENDING'
                )
                AND (transfer.receipt IS NULL OR (
                    transfer.target_account_id=a.id AND opt.opted_in_at>transfer.updated_at
                    AND (o.projection_epoch::numeric,o.projection_revision::numeric)
                        >= ((transfer.receipt->>'projection_epoch')::numeric,
                            (transfer.receipt->>'to_projection_revision')::numeric)
                ))
                AND (opt.last_epoch IS NULL OR s.epoch>opt.last_epoch OR (
                    s.epoch=opt.last_epoch AND s.source_authority=opt.last_authority
                    AND s.revision>opt.last_revision AND s.observed>=opt.last_observed
                    AND (s.body->0->>'character_revision')::numeric>opt.last_character_revision
                ))
            ORDER BY s.observed, opt.character_id
            LIMIT 100
            FOR UPDATE OF opt
        ), sampled AS (
            INSERT INTO stats_g4_daily
                (character_id,day,observed,world,source_authority,epoch,revision,level,experience,skills)
            SELECT character_id,(to_timestamp(observed) AT TIME ZONE 'UTC')::date,
                   observed,world_id,source_authority,epoch,revision,level,experience,skills
            FROM qualified
            ON CONFLICT (character_id,day) DO NOTHING
        ), handoff AS (
            INSERT INTO stats_g4_watch_events
                (character_id,source_authority,epoch,revision,observed,ownership_epoch,privacy_revision,privacy_at)
            SELECT character_id,source_authority,epoch,revision,observed,ownership_epoch,privacy_revision,privacy_at
            FROM qualified
            WHERE source_authority=last_authority AND epoch=last_epoch
                AND revision=last_revision+1 AND observed>last_observed AND level>last_level
                AND ownership_epoch=last_ownership_epoch
                AND privacy_revision=last_privacy_revision AND privacy_at=last_privacy_at
            ON CONFLICT (character_id,source_authority,epoch,revision) DO NOTHING
        )
        UPDATE stats_g4_opt_ins opt
        SET last_authority=q.source_authority, last_epoch=q.epoch, last_revision=q.revision,
            last_character_revision=q.character_revision, last_observed=q.observed, last_level=q.level,
            last_ownership_epoch=q.ownership_epoch, last_privacy_revision=q.privacy_revision,
            last_privacy_at=q.privacy_at
        FROM qualified q
        WHERE opt.character_id=q.character_id",
    )
    .bind(&settings.authority)
    .bind(&settings.ownership_authority)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    usize::try_from(count).map_err(|_| super::invalid())
}

pub(super) async fn purge(tx: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query(
        "WITH expired_days AS (
            SELECT character_id,day FROM stats_g4_daily
            WHERE day <= (now() AT TIME ZONE 'UTC')::date-365
            ORDER BY day,character_id LIMIT 10000
        ), removed_days AS (
            DELETE FROM stats_g4_daily d USING expired_days x
            WHERE d.character_id=x.character_id AND d.day=x.day
        ), expired_events AS (
            SELECT id FROM stats_g4_watch_events
            WHERE observed < floor(extract(epoch FROM now()))::bigint-29
            ORDER BY observed,id LIMIT 10000
        )
        DELETE FROM stats_g4_watch_events e USING expired_events x WHERE e.id=x.id",
    )
    .execute(tx)
    .await?;
    Ok(())
}
