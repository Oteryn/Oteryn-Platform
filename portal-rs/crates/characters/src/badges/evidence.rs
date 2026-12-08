use super::feed::AchievementFeed;
use super::{Character, Error, Evidence, Facts, PREMIUM_BADGE, valid_id};
use crate::{lcfa::Settings, overview::configured_projection};
use oteryn_core::Environment;
use sqlx::{Acquire, PgConnection};
use std::{future::Future, pin::Pin, sync::Arc};
use uuid::Uuid;

#[derive(Default)]
pub struct LocalEvidence {
    projection: Option<Settings>,
    feed: Option<Arc<dyn AchievementFeed>>,
}

impl std::fmt::Debug for LocalEvidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalEvidence")
            .field("projection_enabled", &self.projection.is_some())
            .field("achievement_feed_enabled", &self.feed.is_some())
            .finish()
    }
}

impl LocalEvidence {
    pub(super) fn configured() -> Self {
        let projection = configured_projection();
        let enabled = std::env::var("OTERYN_CHARACTER_PROFILES_ENABLED").as_deref() == Ok("true")
            && projection.enabled
            && matches!(
                projection.environment,
                Environment::Testing | Environment::Preprod
            )
            && (1..=128).contains(&projection.source_authority.len())
            && projection
                .source_authority
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b));
        Self {
            projection: enabled.then_some(projection),
            feed: None,
        }
    }

    pub fn with_achievement_feed(mut self, feed: Arc<dyn AchievementFeed>) -> Self {
        self.feed = Some(feed);
        self
    }

    async fn characters(
        &self,
        account: Uuid,
        connection: &mut PgConnection,
    ) -> Result<(Vec<Character>, bool), Error> {
        let Some(settings) = &self.projection else {
            return Ok((Vec::new(), false));
        };
        // The service already holds the account lock used by profile/privacy writers.
        // Restore can precede that account lock on command paths, so never wait for
        // the restore row here. Then use the T45 order: command fence, then LCFA feed.
        if sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR SHARE SKIP LOCKED")
            .fetch_optional(&mut *connection)
            .await?
            .is_none()
        {
            return Ok((Vec::new(), false));
        }
        sqlx::query("SELECT pg_advisory_xact_lock_shared(22005160000)")
            .execute(&mut *connection)
            .await?;
        sqlx::query("SELECT id FROM account_character_feed WHERE id=1 FOR SHARE")
            .fetch_one(&mut *connection)
            .await?;

        // Read the clock after taking the feed lock. A roster revision is a
        // conservative selection fence for characters without an ownership receipt.
        let rows = sqlx::query_as::<_, (Option<Uuid>, String, String, bool)>(
            "WITH clock AS MATERIALIZED (
                 SELECT floor(extract(epoch FROM clock_timestamp()))::bigint AS seconds
             ), restore AS (
                 SELECT max(new_recovery_generation) AS generation FROM character_restore_notices
                 HAVING NOT coalesce(bool_or(acknowledged_at IS NULL), false)
             )
             SELECT c.character_id, coalesce(c.name, ''),
                    CASE WHEN c.character_id IS NOT NULL
                      AND NOT EXISTS (
                          SELECT 1 FROM account_characters other
                          WHERE other.character_id=c.character_id AND other.account_id<>a.id
                      )
                      AND NOT EXISTS (
                          SELECT 1 FROM character_commands pending
                          WHERE pending.command='TransferCharacterOwnership' AND pending.state='PENDING'
                            AND pending.binding_json::jsonb->>'character_id'=c.character_id::text
                      )
                      AND (t.id IS NULL OR (
                          t.copies=1 AND t.target_account_id=a.id
                          AND (s.projection_epoch::numeric,s.projection_revision::numeric) >=
                              ((t.receipt->>'projection_epoch')::numeric,(t.receipt->>'to_projection_revision')::numeric)
                      ))
                      AND (initial.id IS NULL OR (
                          initial.copies=1 AND initial.account_id=a.id AND initial.receipt->>'world_id'=c.world_id::text
                          AND (s.projection_epoch::numeric,s.projection_revision::numeric) >=
                              ((initial.receipt->>'projection_epoch')::numeric,(initial.receipt->>'projection_revision')::numeric)
                      ))
                    THEN concat_ws('/', f.source_authority, f.highest_epoch, coalesce(r.generation, '0'),
                        coalesce(t.id::text, initial.id::text, 'snapshot:' || s.projection_revision))
                    ELSE '' END,
                    a.email_verified_at IS NOT NULL AND NOT a.character_profiles_hidden
                    AND coalesce(NOT p.hidden, false) AND coalesce(c.availability='AVAILABLE', false)
             FROM accounts a
             JOIN account_character_snapshots s ON s.account_id=a.id
             LEFT JOIN account_characters c ON c.account_id=a.id
             LEFT JOIN character_profiles p ON p.account_id=a.id AND p.character_id=c.character_id
             CROSS JOIN account_character_feed f
             CROSS JOIN clock
             CROSS JOIN restore r
             LEFT JOIN LATERAL (
                 SELECT id, target_account_id, receipt_json::jsonb AS receipt,
                        count(*) OVER (PARTITION BY receipt_json::jsonb->>'recovery_generation',
                                                    receipt_json::jsonb->>'character_revision') AS copies
                 FROM character_commands
                 WHERE command='TransferCharacterOwnership' AND state='TERMINAL'
                   AND binding_json::jsonb->>'character_id'=c.character_id::text
                   AND receipt_json::jsonb->>'outcome'='COMMITTED'
                 ORDER BY (receipt_json::jsonb->>'recovery_generation')::numeric DESC,
                          (receipt_json::jsonb->>'character_revision')::numeric DESC
                 LIMIT 1
             ) t ON true
             LEFT JOIN LATERAL (
                 SELECT id, account_id, receipt_json::jsonb AS receipt, count(*) OVER () AS copies
                 FROM character_commands
                 WHERE t.id IS NULL AND command='CreateCharacter' AND state='TERMINAL'
                   AND receipt_json::jsonb->>'character_id'=c.character_id::text
                   AND receipt_json::jsonb->>'outcome'='COMMITTED'
                 LIMIT 1
             ) initial ON true
             WHERE a.id=$1
               AND f.id=1 AND f.highest_epoch=f.watermark_epoch AND f.source_authority=$2
               AND f.complete_through BETWEEN clock.seconds - $3 + $4 AND clock.seconds + $4
               AND NOT s.invalid AND s.projection_epoch=f.highest_epoch AND s.source_authority=$2
             ORDER BY c.character_id LIMIT 64",
        )
        .bind(account)
        .bind(&settings.source_authority)
        .bind(i64::from(settings.freshness_seconds))
        .bind(i64::from(settings.clock_uncertainty_seconds))
        .fetch_all(connection)
        .await?;

        // The left join distinguishes a verified empty roster from a missing
        // snapshot. A row with an empty ownership cut is individually unverified.
        let roster_complete =
            !rows.is_empty() && rows.iter().all(|(id, _, _, _)| id.is_none_or(valid_id));
        let characters = rows
            .into_iter()
            .filter_map(|(id, name, ownership, public)| {
                Some(Character {
                    id: id.filter(|id| valid_id(*id))?,
                    owner: account,
                    name,
                    ownership,
                    public,
                    earned: None,
                })
            })
            .collect();
        Ok((characters, roster_complete))
    }
}

impl Evidence for LocalEvidence {
    fn achievement_feed(&self) -> Option<&dyn AchievementFeed> {
        self.feed.as_deref()
    }

    fn load<'a>(
        &'a self,
        account: Uuid,
        connection: &'a mut PgConnection,
    ) -> Pin<Box<dyn Future<Output = Result<Facts, Error>> + Send + 'a>> {
        Box::pin(async move {
            let years: i64 = sqlx::query_scalar("SELECT EXTRACT(YEAR FROM age(CURRENT_TIMESTAMP,created_at))::bigint FROM accounts WHERE id=$1 AND created_at<=CURRENT_TIMESTAMP")
                .bind(account).fetch_optional(&mut *connection).await?.ok_or(Error::Unavailable)?;
            // Loyalty and Premium share the store ledger. Use a savepoint so a
            // source error does not invalidate the owner page or profile selection.
            let mut ledger_read = connection.begin().await?;
            let statuses = sqlx::query_as::<_, (i64, Option<bool>)>(
                "WITH cutoff AS (SELECT date_trunc('second', statement_timestamp()) AS at),
                 ledger AS (
                     SELECT entitlement_id, effective_from, effective_until, lifecycle_revision,
                            event_type, delta_seconds
                     FROM premium_ledger WHERE account_id=$1
                 ), intervals AS (
                     SELECT DISTINCT ON (entitlement_id,effective_from) effective_from,effective_until
                     FROM ledger, cutoff WHERE effective_from < cutoff.at
                     ORDER BY entitlement_id,effective_from,lifecycle_revision DESC
                 ), consumed AS (
                     SELECT LEAST(2147483647, FLOOR(COALESCE(SUM(GREATEST(0,
                         EXTRACT(EPOCH FROM LEAST(effective_until, cutoff.at)-effective_from))),0)/86400))::bigint AS days
                     FROM intervals CROSS JOIN cutoff
                 ), latest AS (
                     SELECT * FROM ledger ORDER BY lifecycle_revision DESC LIMIT 1
                 ), totals AS (
                     SELECT count(*) AS revisions, count(DISTINCT entitlement_id) AS identities,
                            sum(delta_seconds) AS duration
                     FROM ledger
                 )
                 SELECT days, CASE
                     WHEN latest.lifecycle_revision IS NULL THEN false
                     WHEN totals.revisions <> latest.lifecycle_revision OR totals.identities <> 1
                       OR uuid_extract_version(latest.entitlement_id) IS DISTINCT FROM 7
                       OR totals.duration <> EXTRACT(EPOCH FROM latest.effective_until - latest.effective_from)
                     THEN NULL
                     ELSE latest.event_type = 'GRANT'
                       AND latest.effective_from <= cutoff.at AND cutoff.at < latest.effective_until
                 END
                 FROM consumed CROSS JOIN cutoff CROSS JOIN totals LEFT JOIN latest ON true",
            )
            .bind(account)
            .fetch_one(&mut *ledger_read)
            .await;
            let mut badges = vec![("account-age".into(), years)];
            match statuses {
                Ok((days, premium_active)) => {
                    ledger_read.commit().await?;
                    badges.push(("loyalty".into(), days));
                    if let Some(active) = premium_active {
                        badges.push((PREMIUM_BADGE.into(), i64::from(active)));
                    }
                }
                Err(_) => ledger_read.rollback().await?,
            }
            let (characters, roster_complete) = self.characters(account, connection).await?;
            Ok(Facts {
                badges,
                characters,
                roster_complete,
            })
        })
    }
}
