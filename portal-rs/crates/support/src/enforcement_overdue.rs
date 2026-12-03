//! Durable deadline queue for one E7 operator alarm per receipt window.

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
        // Match receipt admission's lock order, and exclude restores while
        // locking operations and claiming the specific receipt windows.
        lock_restore(&mut tx, false).await?;
        let windows: Vec<(Uuid, i64)> = sqlx::query_as(
            "SELECT locked.operation_id, due.result_epoch
             FROM support_enforcement_result_candidates due
             CROSS JOIN LATERAL (
                 SELECT operation_id FROM support_enforcement_commands
                 WHERE operation_id=due.operation_id FOR UPDATE SKIP LOCKED
             ) locked
             WHERE due.published_at <= $1::timestamptz - interval '5 minutes'
             ORDER BY due.published_at, due.operation_id, due.result_epoch LIMIT $2",
        )
        .bind(now)
        .bind(BATCH_SIZE)
        .fetch_all(&mut *tx)
        .await?;
        if windows.is_empty() {
            return Ok(Vec::new());
        }
        let (operations, epochs): (Vec<_>, Vec<_>) = windows.into_iter().unzip();

        // Recheck the queue in a new snapshot after locking. A receipt may
        // have retired a window before the operation lock was acquired.
        let alarms = sqlx::query_scalar(
            "WITH claimed AS (
                 DELETE FROM support_enforcement_result_candidates c
                 USING unnest($1::uuid[], $2::bigint[]) AS due(operation_id, result_epoch)
                 WHERE c.operation_id=due.operation_id AND c.result_epoch=due.result_epoch
                 RETURNING c.operation_id, c.result_epoch, c.published_at
             ), alarms AS (
                 INSERT INTO audit_log (action, target, before, after, request_id, created_at)
                 SELECT 'support.enforcement_result_overdue', operation_id::text, 'null'::jsonb,
                        jsonb_build_object('published_at', published_at, 'result_epoch', result_epoch),
                        uuidv7(), $3
                 FROM claimed RETURNING id, target, after
             )
             SELECT target::uuid FROM alarms
             CROSS JOIN LATERAL pg_notify('oteryn_operator_alerts', id::text)
             ORDER BY (after->>'published_at')::timestamptz, target",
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
