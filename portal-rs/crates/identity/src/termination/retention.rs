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
        sqlx::query("SELECT platform_detach_tax_billing($1)")
            .bind(limit)
            .execute(&self.0)
            .await?;
        sqlx::query("SELECT platform_expire_tax_billing($1)")
            .bind(limit)
            .execute(&self.0)
            .await?;
        sqlx::query("SELECT platform_redact_expired_staff_invite_recipients($1)")
            .bind(limit)
            .execute(&self.0)
            .await?;
        sqlx::query("SELECT platform_redact_expired_legacy_staff_invitation_recipients($1)")
            .bind(limit)
            .execute(&self.0)
            .await?;
        // Older disposals consumed the address digests. Match only the account
        // IDs on the invite and keep the original disposal marker and audit.
        // Issuance ownership counts for unaccepted invites issued before the
        // closure, as in the disposal function.
        // The producer creates the invite and its delivery job together.
        // Lock invites first, then recheck leases under the outbox row lock.
        sqlx::query(
            "WITH disposed AS (
                 SELECT account_id, finalized_at FROM account_terminations
                 WHERE disposed_at IS NOT NULL
             ), candidates AS (
                 SELECT i.id, o.id AS job_id FROM staff_invites i
                 LEFT JOIN outbox o ON o.kind='email.staff-invite' AND o.idempotency_key=i.id::text
                 WHERE (i.invited_by IN (SELECT account_id FROM disposed)
                        OR i.accepted_by IN (SELECT account_id FROM disposed)
                        OR (i.accepted_by IS NULL AND EXISTS (
                            SELECT FROM disposed d WHERE d.account_id=i.recipient_at_issuance
                              AND i.created_at<=d.finalized_at)))
                   AND (o.id IS NULL OR o.state<>'running' OR o.leased_until<=statement_timestamp())
                 ORDER BY i.id LIMIT $1 FOR UPDATE OF i SKIP LOCKED
             ), jobs AS (
                 SELECT o.id FROM outbox o JOIN candidates c ON c.job_id=o.id
                 WHERE o.state<>'running' OR o.leased_until<=statement_timestamp()
                 ORDER BY o.id FOR UPDATE OF o SKIP LOCKED
             ), erased_jobs AS (
                 DELETE FROM outbox o USING jobs WHERE o.id=jobs.id RETURNING o.id
             )
             DELETE FROM staff_invites i USING candidates c
             WHERE i.id=c.id AND (c.job_id IS NULL OR c.job_id IN (SELECT id FROM erased_jobs))",
        )
        .bind(limit)
        .execute(&self.0)
        .await?;
        failure.map_or(Ok(()), |error| Err(error.into()))
    }
    async fn dispose(&self, closure: Uuid) -> sqlx::Result<()> {
        let mut tx = self.0.begin().await?;
        oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        sqlx::query("SELECT platform_dispose_account($1)")
            .bind(closure)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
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
