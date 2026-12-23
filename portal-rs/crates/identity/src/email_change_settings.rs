//! Owner-only email settings, with fresh proof on each mutation.
use super::*;

#[derive(serde::Deserialize)]
pub struct ManageRequest {
    pub action: ManageAction,
    pub target: String,
    pub current_password: String,
    pub proof: String,
    #[serde(default)]
    pub recovery: bool,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManageAction {
    Cancel,
    RemoveBackup,
}

#[derive(Default)]
pub struct Settings {
    pub pending: Vec<Pending>,
    pub backup: Option<Backup>,
}

#[derive(sqlx::FromRow)]
pub struct Pending {
    pub id: Uuid,
    pub kind: String,
    pub new_email: String,
    pub status: String,
}

#[derive(sqlx::FromRow)]
pub struct Backup {
    pub email: String,
    pub version: String,
}

impl Service {
    pub async fn settings(&self, account: AccountId) -> Result<Settings, sqlx::Error> {
        if !self.ready() {
            return Ok(Settings::default());
        }
        let pending = sqlx::query_as(
            "SELECT c.id,c.kind,c.new_email,
                    CASE WHEN c.expires_at<=clock_timestamp() THEN 'pending-expired'
                         WHEN c.confirmed_at IS NOT NULL THEN 'pending-confirmed'
                         ELSE 'pending-confirmation' END AS status
             FROM account_email_changes c JOIN accounts a ON a.id=c.account_id
             WHERE a.id=$1 AND a.status='active' AND a.email_verified_at IS NOT NULL
               AND c.applied_at IS NULL AND c.cancelled_at IS NULL AND c.reverted_at IS NULL
             ORDER BY c.kind",
        )
        .bind(account)
        .fetch_all(&self.pool)
        .await?;
        let backup = sqlx::query_as(
            "SELECT b.email,extract(epoch FROM b.verified_at)::text AS version
             FROM account_backup_emails b JOIN accounts a ON a.id=b.account_id
             WHERE a.id=$1 AND a.status='active' AND a.email_verified_at IS NOT NULL",
        )
        .bind(account)
        .fetch_optional(&self.pool)
        .await?;
        Ok(Settings { pending, backup })
    }

    pub async fn manage(
        &self,
        actor: crate::mutation_actor::MutationActor,
        input: ManageRequest,
    ) -> Result<Outcome, sqlx::Error> {
        if !self.ready()
            || input.current_password.is_empty()
            || input.current_password.len() > 1024
            || input.proof.is_empty()
            || input.proof.len() > 1024
            || input.target.is_empty()
            || input.target.len() > 64
        {
            return Ok(Outcome::Refused);
        }
        let account = actor.account;
        // The caller counted this attempt; start on a connection that answers now.
        let hash: Option<String> = sqlx::query_scalar(
            "SELECT password_hash FROM accounts WHERE id=$1 AND status='active'
               AND email_verified_at IS NOT NULL",
        )
        .bind(account)
        .fetch_optional(&mut *oteryn_db::tested_connection(&self.pool).await?)
        .await?;
        let Some(hash) = hash else {
            return Ok(Outcome::Refused);
        };
        if !password_matches(input.current_password, hash.clone()).await? {
            return Ok(Outcome::Refused);
        }
        let proof = if input.recovery {
            let Some(proof) = self
                .security
                .prepare_recovery(&self.pool, Some(account), &input.proof, false)
                .await?
            else {
                return Ok(Outcome::Refused);
            };
            proof
        } else {
            input.proof
        };
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        if input.recovery && delivery_dispositions_enabled() {
            oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        }
        let current_hash: Option<String> = sqlx::query_scalar(
            "SELECT password_hash FROM accounts WHERE id=$1 AND status='active'
               AND email_verified_at IS NOT NULL FOR UPDATE",
        )
        .bind(account)
        .fetch_optional(&mut *tx)
        .await?;
        if current_hash.as_deref() != Some(hash.as_str())
            || !actor.live(&mut tx).await?
            || !matches!(
                self.security
                    .proof(&mut tx, account, input.recovery, &proof, false)
                    .await?,
                Some(VerifiedProof::Current)
            )
        {
            return Ok(Outcome::Refused);
        }
        let outcome = match input.action {
            ManageAction::Cancel => {
                let Ok(id) = Uuid::parse_str(&input.target) else {
                    return Ok(Outcome::Refused);
                };
                let cancelled = sqlx::query(
                    "UPDATE account_email_changes SET cancelled_at=clock_timestamp(),updated_at=clock_timestamp()
                     WHERE account_id=$1 AND id=$2 AND applied_at IS NULL
                       AND cancelled_at IS NULL AND reverted_at IS NULL",
                )
                .bind(account)
                .bind(id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if cancelled != 1 {
                    return Ok(Outcome::Refused);
                }
                audit(&mut tx, account, "identity.email_change_cancelled", id).await?;
                Outcome::Cancelled
            }
            ManageAction::RemoveBackup => {
                let removed = sqlx::query(
                    "DELETE FROM account_backup_emails
                     WHERE account_id=$1 AND extract(epoch FROM verified_at)::text=$2",
                )
                .bind(account)
                .bind(&input.target)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if removed != 1 {
                    return Ok(Outcome::Refused);
                }
                // Explicit removal fences the whole previous backup chain and
                // any outstanding link to install another backup.
                sqlx::query(
                    "UPDATE account_email_changes
                     SET previous_backup_email=NULL,previous_backup_verified_at=NULL,
                         cancelled_at=CASE WHEN kind='backup' AND applied_at IS NULL
                                              AND cancelled_at IS NULL AND reverted_at IS NULL
                                           THEN clock_timestamp() ELSE cancelled_at END,
                         updated_at=clock_timestamp()
                     WHERE account_id=$1 AND (previous_backup_email IS NOT NULL
                        OR (kind='backup' AND applied_at IS NULL
                            AND cancelled_at IS NULL AND reverted_at IS NULL))",
                )
                .bind(account)
                .execute(&mut *tx)
                .await?;
                invalidate_backup_reset(&mut tx, account).await?;
                audit(&mut tx, account, "identity.backup_email_removed", account).await?;
                Outcome::BackupRemoved
            }
        };
        if input.recovery {
            if !self.security.revoke(&mut tx, account).await? {
                return Ok(Outcome::Refused);
            }
            crate::mutation_actor::lock_browser_sessions(&mut tx, account).await?;
            let Some(deadline) = actor.before_rotation(&mut tx).await? else {
                return Ok(Outcome::Refused);
            };
            advance_generation(&mut tx, account).await?;
            delete_browser_sessions(&mut tx, account).await?;
            if !deadline.still_live(&mut tx).await? {
                return Ok(Outcome::Refused);
            }
        } else if !actor.live_before_commit(&mut tx).await? {
            return Ok(Outcome::Refused);
        }
        tx.commit().await?;
        Ok(outcome)
    }
}

impl std::fmt::Debug for ManageRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManageRequest")
            .field("action", &self.action)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field("pending", &self.pending.len())
            .field("has_backup", &self.backup.is_some())
            .finish()
    }
}

impl std::fmt::Debug for Pending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pending")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for Backup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Backup").finish_non_exhaustive()
    }
}
