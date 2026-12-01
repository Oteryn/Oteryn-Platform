//! Durable E7 operator alarms for published commands without current receipts.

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

    pub async fn overdue(&self) -> Result<Vec<Uuid>, sqlx::Error> {
        let now = sqlx::query_scalar("SELECT statement_timestamp()")
            .fetch_one(&self.pool)
            .await?;
        self.overdue_at(now).await
    }

    pub(crate) async fn overdue_at(&self, now: OffsetDateTime) -> Result<Vec<Uuid>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *tx)
            .await?;
        oteryn_db::mutation_budget(&mut tx).await?;

        // Match receipt admission's lock order. A restore must not re-arm an
        // operation between checking its active epoch and consuming its candidate.
        sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR SHARE")
            .fetch_one(&mut *tx)
            .await?;

        let operations: Vec<Uuid> = sqlx::query_scalar(
            "SELECT candidate.operation_id FROM support_enforcement_result_candidates candidate
             JOIN support_enforcement_commands command USING (operation_id)
             WHERE candidate.published_at <= $1::timestamptz - interval '5 minutes'
             ORDER BY candidate.published_at, candidate.operation_id
             LIMIT $2 FOR UPDATE OF command SKIP LOCKED",
        )
        .bind(now)
        .bind(BATCH_SIZE)
        .fetch_all(&mut *tx)
        .await?;
        if operations.is_empty() {
            return Ok(Vec::new());
        }

        // Recheck on a fresh snapshot after locking the commands. Retire the
        // candidate and persist the alarm before notifying the operator listener.
        let alarms = sqlx::query_scalar(
            "WITH resultless AS (
                 DELETE FROM support_enforcement_result_candidates candidate
                 WHERE candidate.operation_id = ANY($1)
                   AND NOT EXISTS (SELECT 1 FROM support_enforcement_current_results result
                                   WHERE result.operation_id = candidate.operation_id)
                 RETURNING operation_id, published_at
             ), alarms AS (
                 INSERT INTO audit_log (action, target, before, after, request_id, created_at)
                 SELECT 'support.enforcement_result_overdue', operation_id::text, 'null'::jsonb,
                        jsonb_build_object('published_at', published_at), uuidv7(), $2
                 FROM resultless
                 RETURNING id, target
             )
             SELECT target::uuid, pg_notify('oteryn_operator_alerts', id::text) FROM alarms",
        )
        .bind(&operations)
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(alarms)
    }
}
