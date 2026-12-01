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
        // A disposed closure only needs another pass if an invite still names its account.
        let due: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM (
                 SELECT t.id, t.disposal_attempted_at, t.finalized_at
                 FROM account_terminations t JOIN accounts a ON a.id = t.account_id
                 WHERE t.finalized_at <= statement_timestamp() - interval '720 hours'
                   AND t.cancelled_at IS NULL AND t.disposed_at IS NULL AND a.status = 'closed'
                 UNION ALL
                 SELECT t.id, t.disposal_attempted_at, t.finalized_at
                 FROM (
                     SELECT invited_by AS account_id FROM staff_invites
                     UNION
                     SELECT accepted_by FROM staff_invites WHERE accepted_by IS NOT NULL
                 ) invite_subjects
                 JOIN account_terminations t USING (account_id)
                 JOIN accounts a ON a.id = t.account_id
                 WHERE t.finalized_at <= statement_timestamp() - interval '720 hours'
                   AND t.cancelled_at IS NULL AND t.disposed_at IS NOT NULL AND a.status = 'closed'
             ) AS due
             ORDER BY disposal_attempted_at NULLS FIRST, finalized_at, id LIMIT $1",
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
                     WHERE id = $1 AND cancelled_at IS NULL",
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
                 WHERE j.kind='email.account_exists'
                   AND (j.state<>'running' OR j.leased_until<=statement_timestamp())
                   AND EXISTS (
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
        sqlx::query("SELECT platform_dispose_account($1)")
            .bind(closure)
            .execute(&self.0)
            .await?;
        Ok(())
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
