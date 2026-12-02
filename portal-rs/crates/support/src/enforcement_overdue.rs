//! Collect the E7 operator alarm once per original or reopened receipt window.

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
        self.overdue_at(None).await
    }

    pub(crate) async fn overdue_at(
        &self,
        now: Option<OffsetDateTime>,
    ) -> Result<Vec<Uuid>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        // Use the same lock order as A3. A timely receipt can retire a candidate
        // while a worker waits, and a restore can supersede a receipt window.
        sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR SHARE")
            .fetch_one(&mut *tx)
            .await?;
        let alarms = sqlx::query_scalar(
            "WITH due AS MATERIALIZED (
                 SELECT operation_id, result_epoch FROM support_enforcement_result_candidates
                 WHERE published_at <= coalesce($1, statement_timestamp()) - interval '5 minutes'
                 ORDER BY published_at, operation_id, result_epoch LIMIT $2
             ), locked AS MATERIALIZED (
                 SELECT due.operation_id, due.result_epoch FROM due
                 CROSS JOIN LATERAL (
                     SELECT operation_id FROM support_enforcement_commands
                     WHERE operation_id = due.operation_id FOR UPDATE SKIP LOCKED
                 ) command
             ), claimed AS (
                 DELETE FROM support_enforcement_result_candidates c USING locked
                 WHERE c.operation_id = locked.operation_id AND c.result_epoch = locked.result_epoch
                 RETURNING c.operation_id, c.result_epoch, c.published_at
             ), alarms AS (
                 INSERT INTO audit_log (action, target, before, after, request_id, created_at)
                 SELECT 'support.enforcement_result_overdue', operation_id::text, 'null'::jsonb,
                        jsonb_build_object('published_at', published_at, 'result_epoch', result_epoch),
                        uuidv7(), coalesce($1, statement_timestamp())
                 FROM claimed RETURNING id, target
             )
             SELECT target::uuid FROM alarms
             CROSS JOIN LATERAL pg_notify('oteryn_operator_alerts', id::text)",
        )
        .bind(now)
        .bind(BATCH_SIZE)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(alarms)
    }
}
