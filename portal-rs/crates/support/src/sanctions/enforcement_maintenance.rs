//! Periodic maintenance for the Game enforcement journal.
use super::enforcement::{Command, Error, Intent, Profile, Settings, record};
use oteryn_db::outbox::{Cleanup, CleanupFuture};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

const BATCH_SIZE: i64 = 100;

/// Worker job for the default-off enforcement wire. The configured profile
/// list gates new EXPIRE commands. Every previously published operation can
/// still be checked for a missing result while the wire is enabled.
#[derive(Debug)]
pub struct Maintenance {
    pool: PgPool,
    settings: Settings,
}

impl Maintenance {
    pub fn new(pool: PgPool, settings: Settings) -> Self {
        Self { pool, settings }
    }

    async fn run(&self) -> Result<(), Error> {
        if !self.settings.reader_enabled {
            return Ok(());
        }
        let now = sqlx::query_scalar("SELECT statement_timestamp()")
            .fetch_one(&self.pool)
            .await?;
        let (expired, alarmed) = tokio::join!(self.expire_due(now), self.alarm_overdue(now));
        expired?;
        alarmed?;
        Ok(())
    }

    async fn expire_due(&self, now: OffsetDateTime) -> Result<usize, Error> {
        if !self.settings.reader_enabled {
            return Ok(0);
        }
        let profiles: Vec<_> = [Profile::Mute, Profile::Jail]
            .into_iter()
            .filter(|profile| self.settings.profiles.enabled(*profile))
            .map(Profile::as_str)
            .collect();
        if profiles.is_empty() {
            return Ok(0);
        }

        // Round up for a strict comparison against integer-millisecond ends.
        let cutoff_ms =
            now.unix_timestamp() * 1_000 + i64::from(now.nanosecond().div_ceil(1_000_000));
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let due: Vec<i64> = sqlx::query_scalar(
            "SELECT candidate.position FROM unnest($1::text[]) AS enabled(profile)
             CROSS JOIN LATERAL (
                 SELECT position, expires_at_ms FROM support_enforcement_expiry_candidates
                 WHERE profile = enabled.profile AND expires_at_ms < $2
                 ORDER BY expires_at_ms, position LIMIT $3
             ) candidate
             ORDER BY candidate.expires_at_ms, candidate.position LIMIT $3",
        )
        .bind(&profiles)
        .bind(cutoff_ms)
        .bind(BATCH_SIZE)
        .fetch_all(&mut *tx)
        .await?;

        let mut expired = 0;
        for position in due {
            let bytes: Vec<u8> = sqlx::query_scalar(
                "SELECT command FROM support_enforcement_commands WHERE position = $1",
            )
            .bind(position)
            .fetch_one(&mut *tx)
            .await?;
            let decision: TimedDecision =
                serde_json::from_slice(&bytes).map_err(|_| Error::Encoding)?;
            let command = decision.expire()?;
            // record revalidates the current decision under the publication
            // lock. A concurrent EXPIRE or decision can supersede a candidate.
            match record(&mut tx, &self.settings.profiles, &command).await {
                Ok(Some(_)) => expired += 1,
                Ok(None) | Err(Error::Stale) => {}
                Err(error) => return Err(error),
            }
        }
        tx.commit().await?;
        Ok(expired)
    }

    async fn alarm_overdue(&self, now: OffsetDateTime) -> Result<usize, Error> {
        if !self.settings.reader_enabled {
            return Ok(0);
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *tx)
            .await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        // Receipt admission uses the same command row lock. Skip in-flight
        // ingress. Its committed receipt removes the candidate atomically.
        let operations: Vec<Uuid> = sqlx::query_scalar(
            "WITH due AS MATERIALIZED (
                 SELECT operation_id FROM support_enforcement_result_candidates
                 WHERE published_at <= $1::timestamptz - interval '5 minutes'
                 ORDER BY published_at, operation_id LIMIT $2
             )
             SELECT locked.operation_id FROM due
             CROSS JOIN LATERAL (
                 SELECT operation_id FROM support_enforcement_commands
                 WHERE operation_id = due.operation_id FOR UPDATE SKIP LOCKED
             ) locked",
        )
        .bind(now)
        .bind(BATCH_SIZE)
        .fetch_all(&mut *tx)
        .await?;
        if operations.is_empty() {
            return Ok(0);
        }

        // The fresh snapshot after locking excludes candidates already retired
        // by concurrent ingress or a previous alarm.
        let alarms: Vec<Uuid> = sqlx::query_scalar(
            "WITH resultless AS (
                 DELETE FROM support_enforcement_result_candidates
                 WHERE operation_id = ANY($1) RETURNING operation_id, published_at
             ), alarms AS (
                 INSERT INTO audit_log (action, target, before, after, request_id, created_at)
                 SELECT 'support.enforcement_result_overdue', operation_id::text, 'null'::jsonb,
                        jsonb_build_object('published_at', published_at), uuidv7(), $2
                 FROM resultless
                 RETURNING id
             )
             SELECT id, pg_notify('oteryn_operator_alerts', id::text) FROM alarms",
        )
        .bind(&operations)
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(alarms.len())
    }
}

impl Cleanup for Maintenance {
    fn clean(&self) -> CleanupFuture<'_> {
        Box::pin(async move { self.run().await.map_err(|error| error.to_string()) })
    }
}

#[derive(serde::Deserialize)]
struct TimedDecision {
    sanction_stream_id: Uuid,
    profile: String,
    decision_revision: i64,
    policy_revision: i64,
    account_id: Uuid,
    character_id: Uuid,
    decided_at_ms: i64,
    audit_ref: Uuid,
}

impl TimedDecision {
    fn expire(self) -> Result<Command, Error> {
        let profile = match self.profile.as_str() {
            "MUTE" => Profile::Mute,
            "JAIL" => Profile::Jail,
            _ => return Err(Error::Encoding),
        };
        Ok(Command {
            operation_id: Uuid::now_v7(),
            sanction_stream_id: self.sanction_stream_id,
            intent: Intent::Expire,
            profile,
            decision_revision: self.decision_revision,
            prior_decision_revision: None,
            policy_revision: self.policy_revision,
            account_id: self.account_id,
            character_id: self.character_id,
            effective_at_ms: None,
            expires_at_ms: None,
            reason_code: None,
            decided_at_ms: self.decided_at_ms,
            audit_ref: self.audit_ref,
            correlation_id: Uuid::now_v7(),
        })
    }
}

#[cfg(test)]
#[path = "enforcement_maintenance_tests.rs"]
mod tests;
