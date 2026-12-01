//! Durable E7 operator alarms for commands missing a result in their current epoch.

use sqlx::PgPool;
use uuid::Uuid;

const PAGE_SIZE: i64 = 1024;

#[derive(Debug)]
pub struct Scan {
    pool: PgPool,
}

impl Scan {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Claim the oldest due operations in the indexed pending queue.
    pub async fn overdue(&self) -> Result<Vec<Uuid>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *tx)
            .await?;
        oteryn_db::mutation_budget(&mut tx).await?;

        // Match receipt ingestion's lock order. A fresh snapshot after locking
        // catches receipts committed while the claim statement was starting.
        sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR SHARE")
            .fetch_one(&mut *tx)
            .await?;
        let locked: Vec<Uuid> = sqlx::query_scalar(
            "SELECT c.operation_id FROM support_enforcement_result_candidates p
             JOIN support_enforcement_commands c USING(operation_id)
             WHERE p.published_at <= statement_timestamp() - interval '5 minutes'
             ORDER BY p.published_at, p.operation_id LIMIT $1 FOR UPDATE OF c SKIP LOCKED",
        )
        .bind(PAGE_SIZE)
        .fetch_all(&mut *tx)
        .await?;
        let alarmed = if locked.is_empty() {
            vec![]
        } else {
            sqlx::query_scalar(
                "WITH claimed AS (
                     DELETE FROM support_enforcement_result_candidates
                     WHERE operation_id = ANY($1) RETURNING operation_id, published_at
                 )
                 INSERT INTO audit_log(action,target,before,after,request_id)
                 SELECT 'support.enforcement_result_overdue', p.operation_id::text, 'null'::jsonb,
                        jsonb_build_object('published_at',p.published_at,'result_epoch',epoch.value),
                        p.operation_id
                 FROM claimed p
                 CROSS JOIN LATERAL (
                    SELECT coalesce(max(new_generation), 0) AS value
                    FROM support_enforcement_reopens WHERE operation_id=p.operation_id
                 ) epoch
                 WHERE NOT EXISTS (SELECT 1 FROM support_enforcement_current_results r
                                   WHERE r.operation_id=p.operation_id)
                   AND NOT EXISTS (SELECT 1 FROM audit_log a WHERE a.request_id=p.operation_id
                                   AND a.action='support.enforcement_result_overdue'
                                   AND a.after->>'result_epoch'=epoch.value::text)
                 RETURNING request_id",
            )
            .bind(&locked)
            .fetch_all(&mut *tx)
            .await?
        };
        tx.commit().await?;
        Ok(alarmed)
    }
}
