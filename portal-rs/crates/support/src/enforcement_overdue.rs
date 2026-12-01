//! Durable deadline queue for the E7 operator alarm.

use crate::sanctions::enforcement::{Error, lock_restore};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

const BATCH_SIZE: i64 = 100;

#[derive(Debug)]
pub struct Scan {
    pool: PgPool,
}

impl Scan {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Record one batch of due alarms using the database clock.
    pub async fn overdue(&self) -> Result<Vec<Uuid>, Error> {
        let now = sqlx::query_scalar("SELECT statement_timestamp()")
            .fetch_one(&self.pool)
            .await?;
        self.overdue_at(now).await
    }

    pub(crate) async fn overdue_at(&self, now: OffsetDateTime) -> Result<Vec<Uuid>, Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *tx)
            .await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        // Match receipt admission's lock order. Exclude restores until after
        // committing the alarms and skip any receipt currently being written.
        lock_restore(&mut tx, false).await?;
        let candidates: Vec<(Uuid, Option<i64>)> = sqlx::query_as(
            "SELECT locked.operation_id, due.result_epoch
             FROM (
                 SELECT operation_id, published_at, NULL::bigint AS result_epoch
                 FROM support_enforcement_result_candidates
                 UNION ALL
                 SELECT operation_id, published_at, result_epoch
                 FROM support_enforcement_recovered_alarm_candidates
             ) due
             CROSS JOIN LATERAL (
                 SELECT operation_id FROM support_enforcement_commands
                 WHERE operation_id = due.operation_id FOR UPDATE SKIP LOCKED
             ) locked
             WHERE due.published_at <= $1::timestamptz - interval '5 minutes'
             ORDER BY due.published_at, due.operation_id, due.result_epoch LIMIT $2",
        )
        .bind(now)
        .bind(BATCH_SIZE)
        .fetch_all(&mut *tx)
        .await?;
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let (operations, epochs): (Vec<_>, Vec<_>) = candidates.into_iter().unzip();

        // Recheck the queue after locking. Another worker or an on-time receipt
        // may have retired a candidate. A late receipt leaves the breach queued.
        let alarms = sqlx::query_scalar(
            "WITH selected AS (
                 SELECT * FROM unnest($1::uuid[], $2::bigint[]) AS candidate(operation_id, result_epoch)
             ), retired AS (
                 DELETE FROM support_enforcement_result_candidates
                 WHERE operation_id IN (SELECT operation_id FROM selected WHERE result_epoch IS NULL)
                 RETURNING operation_id, published_at
             ), recovered AS (
                 DELETE FROM support_enforcement_recovered_alarm_candidates candidate
                 USING selected
                 WHERE candidate.operation_id = selected.operation_id
                   AND candidate.result_epoch = selected.result_epoch
                 RETURNING candidate.operation_id, candidate.published_at, candidate.result_epoch
             ), alarms AS (
                 INSERT INTO audit_log (action, target, before, after, request_id, created_at)
                 SELECT 'support.enforcement_result_overdue', operation_id::text, 'null'::jsonb,
                        jsonb_build_object('published_at', published_at), uuidv7(), $3::timestamptz
                 FROM retired
                 UNION ALL
                 SELECT 'support.enforcement_result_overdue', operation_id::text, 'null'::jsonb,
                        jsonb_build_object('published_at', published_at, 'result_epoch', result_epoch),
                        uuidv7(), $3::timestamptz
                 FROM recovered
                 RETURNING id, target::uuid AS operation_id
             )
             SELECT operation_id, pg_notify('oteryn_operator_alerts', id::text) FROM alarms",
        )
        .bind(&operations)
        .bind(&epochs)
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(alarms)
    }
}
