//! Scheduled disposal of Platform account records after verified closure.
use super::{Error, Result};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug)]
pub struct Retention(pub PgPool);

impl Retention {
    pub async fn run(&self, limit: i64) -> Result<()> {
        if !(1..=1000).contains(&limit) {
            return Err(Error::InvalidInput);
        }
        let due: Vec<Uuid> = sqlx::query_scalar(
            "SELECT t.id FROM account_terminations t JOIN accounts a ON a.id = t.account_id
             WHERE t.finalized_at <= statement_timestamp() - interval '720 hours'
               AND t.cancelled_at IS NULL AND t.disposed_at IS NULL AND a.status = 'closed'
             ORDER BY t.disposal_attempted_at NULLS FIRST, t.finalized_at, t.id LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&self.0)
        .await?;

        let mut failure = None;
        for closure in due {
            if let Err(error) = self.dispose(closure).await {
                // A failed closure must not block later accounts. Record the
                // attempt separately because the disposal was rolled back.
                sqlx::query(
                    "UPDATE account_terminations SET disposal_attempted_at = clock_timestamp()
                     WHERE id = $1 AND disposed_at IS NULL",
                )
                .bind(closure)
                .execute(&self.0)
                .await?;
                failure = Some(error);
            }
        }
        // Repair leftovers from closures processed before this sweep existed.
        // Only already-disposed accounts qualify, independent of their digests.
        sqlx::query(
            "WITH jobs AS (
                 SELECT j.id FROM outbox j
                 WHERE j.kind='email.account_exists' AND EXISTS (
                     SELECT 1 FROM account_terminations t
                     WHERE t.account_id::text=j.payload->>'account_id' AND t.disposed_at IS NOT NULL
                 )
                 ORDER BY j.id LIMIT $1 FOR UPDATE OF j SKIP LOCKED
             )
             DELETE FROM outbox j USING jobs WHERE j.id=jobs.id",
        )
        .bind(limit)
        .execute(&self.0)
        .await?;
        sqlx::query("SELECT platform_expire_tax_billing($1)")
            .bind(limit)
            .execute(&self.0)
            .await?;
        failure.map_or(Ok(()), |error| Err(error.into()))
    }
    async fn dispose(&self, closure: Uuid) -> sqlx::Result<()> {
        let mut tx = self.0.begin().await?;
        let disposed: bool = sqlx::query_scalar("SELECT platform_dispose_account($1)")
            .bind(closure)
            .fetch_one(&mut *tx)
            .await?;
        if disposed {
            // Keep the closure and account locks held by the disposal function.
            // Both signup producers use this subject ID, even on terminal jobs.
            sqlx::query(
                "DELETE FROM outbox j USING account_terminations t
                 WHERE t.id=$1 AND j.kind='email.account_exists'
                   AND j.payload->>'account_id'=t.account_id::text",
            )
            .bind(closure)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await
    }
}

impl oteryn_db::outbox::Cleanup for Retention {
    fn clean(&self) -> oteryn_db::outbox::CleanupFuture<'_> {
        Box::pin(async {
            self.run(100).await.map_err(|error| match error {
                Error::Database(error) => error.to_string(),
                error => error.to_string(),
            })
        })
    }
}
