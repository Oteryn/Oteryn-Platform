use super::{Actor, Channel, Kind, Reminders, Result, denied};
use uuid::Uuid;

impl Reminders {
    /// Missing consent defaults to off. The actor must come from the owner session.
    pub async fn preference(
        &self,
        actor: Actor,
        owner: Uuid,
        kind: Kind,
        channel: Channel,
    ) -> Result<bool> {
        actor.authorize(owner)?;
        sqlx::query_scalar(
            "SELECT coalesce(p.enabled,false) FROM accounts a
             LEFT JOIN pd_journal_reminder_preferences p
               ON p.account_id=a.id AND p.kind=$2 AND p.channel=$3
             WHERE a.id=$1 AND a.status='active'",
        )
        .bind(owner)
        .bind(kind.key())
        .bind(channel.key())
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(denied)
    }

    /// Revocation remains available while scheduling and dispatch are disabled.
    pub async fn set_preference(
        &self,
        actor: Actor,
        owner: Uuid,
        kind: Kind,
        channel: Channel,
        enabled: bool,
    ) -> Result<()> {
        actor.authorize(owner)?;
        if kind == Kind::Rent || enabled && (!self.flags.reminders || !channel.enabled(self.flags))
        {
            return Err(denied());
        }
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM accounts WHERE id=$1 AND status='active' FOR SHARE",
        )
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(denied)?;
        // Bind jobs to the consent that authorized them. Re-enabling cannot
        // revive work queued under a revoked preference.
        sqlx::query(
            "INSERT INTO pd_journal_reminder_preferences(account_id,kind,channel,enabled)
             VALUES($1,$2,$3,$4)
             ON CONFLICT(account_id,kind,channel) DO UPDATE
             SET enabled=EXCLUDED.enabled, consent_revision=EXCLUDED.consent_revision,
                 updated_at=EXCLUDED.updated_at
             WHERE pd_journal_reminder_preferences.enabled IS DISTINCT FROM EXCLUDED.enabled",
        )
        .bind(owner)
        .bind(kind.key())
        .bind(channel.key())
        .bind(enabled)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}
