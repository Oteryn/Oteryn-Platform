//! Durable E7 operator alarms for commands missing a result in their current epoch.

use sqlx::PgPool;
use time::OffsetDateTime;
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

    pub async fn overdue(&self) -> Result<Vec<Uuid>, sqlx::Error> {
        self.overdue_at(None).await
    }

    /// Claim due candidates in publication order. A receipt or alarm retires
    /// the candidate until a restore opens a new result epoch.
    pub(crate) async fn overdue_at(
        &self,
        now: Option<OffsetDateTime>,
    ) -> Result<Vec<Uuid>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *tx)
            .await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        // Match the receipt lock order and hold the epoch steady until commit.
        sqlx::query("SELECT id FROM character_restore_locks WHERE id=1 FOR SHARE")
            .fetch_one(&mut *tx)
            .await?;
        let locked: Vec<Uuid> = sqlx::query_scalar(
            "WITH due AS MATERIALIZED (
                 SELECT operation_id FROM support_enforcement_result_candidates
                 WHERE published_at<=coalesce($1, statement_timestamp())-interval '5 minutes'
                 ORDER BY published_at, operation_id LIMIT $2
             )
             SELECT locked.operation_id FROM due
             CROSS JOIN LATERAL (
                 SELECT operation_id FROM support_enforcement_commands
                 WHERE operation_id=due.operation_id FOR UPDATE SKIP LOCKED
             ) locked",
        )
        .bind(now)
        .bind(PAGE_SIZE)
        .fetch_all(&mut *tx)
        .await?;
        if locked.is_empty() {
            return Ok(Vec::new());
        }

        // The new snapshot sees receipts and alarms committed before we got
        // the command lock. Retire the candidate and write the alarm together.
        let alarms = sqlx::query_scalar(
            "WITH retired AS (
                 DELETE FROM support_enforcement_result_candidates
                 WHERE operation_id=ANY($1) RETURNING operation_id,published_at
             ), alarms AS (
                 INSERT INTO audit_log(action,target,before,after,request_id,created_at)
                 SELECT 'support.enforcement_result_overdue', c.operation_id::text, 'null'::jsonb,
                        jsonb_build_object('published_at',c.published_at,'result_epoch',epoch.value),
                        c.operation_id, coalesce($2,statement_timestamp())
                 FROM retired c
                 CROSS JOIN LATERAL (
                     SELECT coalesce(max(new_generation),0) AS value
                     FROM support_enforcement_reopens WHERE operation_id=c.operation_id
                 ) epoch
                 WHERE NOT EXISTS (SELECT FROM support_enforcement_current_results r
                                   WHERE r.operation_id=c.operation_id)
                   AND NOT EXISTS (SELECT FROM audit_log a WHERE a.target=c.operation_id::text
                                   AND a.action='support.enforcement_result_overdue'
                                   AND coalesce(a.after->>'result_epoch','0')=epoch.value::text)
                 RETURNING id,request_id
             )
             SELECT request_id, pg_notify('oteryn_operator_alerts',id::text) FROM alarms",
        )
        .bind(&locked)
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(alarms)
    }
}
