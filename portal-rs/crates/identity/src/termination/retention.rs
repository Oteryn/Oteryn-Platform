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
            if let Err(error) = sqlx::query("SELECT platform_dispose_account($1)")
                .bind(closure)
                .execute(&self.0)
                .await
            {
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
        sqlx::query("SELECT platform_expire_tax_billing($1)")
            .bind(limit)
            .execute(&self.0)
            .await?;
        failure.map_or(Ok(()), |error| Err(error.into()))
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
