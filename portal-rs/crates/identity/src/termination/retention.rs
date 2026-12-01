//! Scheduled disposal of Platform account records after verified closure.
use super::{Error, Result};
use crate::reset::DeliveryKey;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug)]
pub struct Retention(pub PgPool, pub Option<DeliveryKey>);

#[derive(sqlx::FromRow)]
struct UnboundInvite {
    id: Uuid,
    invited_by: Uuid,
    request_key: Uuid,
    email: String,
    role_ids: Vec<Uuid>,
    locale: String,
}

impl Retention {
    pub async fn run(&self, limit: i64) -> Result<()> {
        if !(1..=1000).contains(&limit) {
            return Err(Error::InvalidInput);
        }
        if let Some(key) = &self.1 {
            self.bind_legacy_requests(limit, key).await?;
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
        sqlx::query("SELECT platform_expire_tax_billing($1)")
            .bind(limit)
            .execute(&self.0)
            .await?;
        sqlx::query("SELECT platform_redact_expired_staff_invite_recipients($1,$2)")
            .bind(limit)
            .bind(self.1.is_some())
            .execute(&self.0)
            .await?;
        failure.map_or(Ok(()), |error| Err(error.into()))
    }
    async fn bind_legacy_requests(&self, limit: i64, key: &DeliveryKey) -> sqlx::Result<()> {
        let mut tx = self.0.begin().await?;
        let invites = sqlx::query_as::<_, UnboundInvite>(
            "SELECT i.id,i.invited_by,i.request_key,i.email,i.role_ids,i.locale
             FROM staff_invites i JOIN accounts a ON a.id=i.invited_by
             WHERE i.request_key IS NOT NULL AND i.request_proof IS NULL
               AND i.email <> '[redacted]' AND a.status <> 'closed'
             ORDER BY i.id LIMIT $1 FOR UPDATE OF i SKIP LOCKED",
        )
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
        for invite in invites {
            let proof = key.staff_invite_request_proof(
                invite.invited_by,
                invite.request_key,
                &invite.email,
                &invite.role_ids,
                &invite.locale,
            )?;
            sqlx::query("UPDATE staff_invites SET request_proof=$2 WHERE id=$1")
                .bind(invite.id)
                .bind(proof.as_slice())
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await
    }
    async fn dispose(&self, closure: Uuid) -> sqlx::Result<()> {
        sqlx::query("SELECT platform_dispose_account_with_staff_invites($1,NULL,$2)")
            .bind(closure)
            .bind(self.1.is_some())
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
