//! Durable E7 operator alarms for commands missing a result in their current epoch.

use sqlx::PgPool;
use std::sync::atomic::{AtomicI64, Ordering};
use uuid::Uuid;

const PAGE_SIZE: i64 = 1024;

#[derive(Debug)]
pub struct Scan {
    pool: PgPool,
    after: AtomicI64,
}

impl Scan {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            after: AtomicI64::new(0),
        }
    }

    /// Examine a bounded journal page. Each missing result generates one durable
    /// alarm per active result epoch, including across restarts and worker claims.
    pub async fn overdue(&self) -> Result<Vec<Uuid>, sqlx::Error> {
        let after = self.after.load(Ordering::Relaxed);
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *tx)
            .await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let rows: Vec<(i64, Option<Uuid>)> = sqlx::query_as(
            "SELECT c.position,
                    CASE WHEN c.created_at <= statement_timestamp() - interval '5 minutes'
                         AND NOT EXISTS (SELECT 1 FROM support_enforcement_current_results r
                                         WHERE r.operation_id=c.operation_id)
                    THEN c.operation_id END
             FROM (SELECT position, operation_id, created_at FROM support_enforcement_commands
                   WHERE position > $1 ORDER BY position LIMIT $2) c
             ORDER BY c.position",
        )
        .bind(after)
        .bind(PAGE_SIZE)
        .fetch_all(&mut *tx)
        .await?;
        let next = if rows.len() == PAGE_SIZE as usize {
            rows.last().map_or(0, |row| row.0)
        } else {
            0
        };
        let due: Vec<_> = rows
            .into_iter()
            .filter_map(|(_, operation)| operation)
            .collect();
        let alarmed = if due.is_empty() {
            vec![]
        } else {
            // Follow receipt ingestion's lock order. A fresh snapshot after
            // locking catches receipts committed while the scan was starting.
            sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR SHARE")
                .fetch_one(&mut *tx)
                .await?;
            let locked: Vec<Uuid> = sqlx::query_scalar(
                "SELECT operation_id FROM support_enforcement_commands
                 WHERE operation_id = ANY($1) ORDER BY position FOR UPDATE SKIP LOCKED",
            )
            .bind(&due)
            .fetch_all(&mut *tx)
            .await?;
            sqlx::query_scalar(
                "INSERT INTO audit_log(action,target,before,after,request_id)
                 SELECT 'support.enforcement_result_overdue', c.operation_id::text, 'null'::jsonb,
                        jsonb_build_object('published_at',c.created_at,'result_epoch',epoch.value),
                        c.operation_id
                 FROM support_enforcement_commands c
                 CROSS JOIN LATERAL (
                    SELECT coalesce(max(new_generation), 0) AS value
                    FROM support_enforcement_reopens WHERE operation_id=c.operation_id
                 ) epoch
                 WHERE c.operation_id = ANY($1)
                   AND NOT EXISTS (SELECT 1 FROM support_enforcement_current_results r
                                   WHERE r.operation_id=c.operation_id)
                   AND NOT EXISTS (SELECT 1 FROM audit_log a WHERE a.request_id=c.operation_id
                                   AND a.action='support.enforcement_result_overdue'
                                   AND a.after->>'result_epoch'=epoch.value::text)
                 RETURNING request_id",
            )
            .bind(&locked)
            .fetch_all(&mut *tx)
            .await?
        };
        tx.commit().await?;
        let _ = self
            .after
            .compare_exchange(after, next, Ordering::Relaxed, Ordering::Relaxed);
        Ok(alarmed)
    }
}
