//! Local Bazaar deadline scheduling and the worker's final dispatch check.
use super::{Kind, Reminders, Result, localized, message};
use askama::Template;
use oteryn_db::outbox::{self, Job};
use oteryn_notify::{Email, EmailSender};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use time::OffsetDateTime;
use uuid::Uuid;

pub const BAZAAR_REMINDER_SCHEDULE_JOB: &str = "playerdata.reminders.bazaar.schedule";
pub const BAZAAR_REMINDER_DELIVERY_JOB: &str = "playerdata.reminders.bazaar.email";

const BATCH: i64 = 64;
const LEAD_SECONDS: i32 = 5 * 60;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Task {
    reminder: Uuid,
    listing: Uuid,
    ends_at_us: i64,
    consent_revision: Uuid,
}

impl Task {
    fn entity_key(&self) -> String {
        format!("bazaar/{}/{}", self.listing, self.ends_at_us)
    }

    fn due_at_ms(&self) -> i64 {
        self.ends_at_us.div_euclid(1000) + i64::from(self.ends_at_us.rem_euclid(1000) > 0)
            - i64::from(LEAD_SECONDS) * 1000
    }
}

#[derive(Template)]
#[template(source = "<p>{{ body }}</p>", ext = "html")]
struct ReminderMail<'a> {
    body: &'a str,
}

#[derive(Debug, thiserror::Error)]
#[error("Bazaar reminder email delivery failed")]
struct SendFailed;

impl Reminders {
    /// The worker uses this gate for both job kinds before claiming work.
    pub fn bazaar_reminders_enabled(&self) -> bool {
        self.flags.reminders && self.flags.email
    }

    /// Queue at most one batch per tick. Bazaar owns these deadlines for active
    /// coin item auctions. Scheduling looks one lead interval ahead of dispatch.
    pub async fn schedule_bazaar_reminders(&self) -> Result<usize> {
        if !self.bazaar_reminders_enabled() {
            return Ok(0);
        }
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let candidates: Vec<(Uuid, Uuid, i64, Uuid)> = sqlx::query_as(
            "SELECT l.id,l.owner,source.ends_at_us,p.consent_revision
             FROM bazaar_listings l
             JOIN accounts a ON a.id=l.owner
             JOIN pd_journal_reminder_preferences p
               ON p.account_id=l.owner AND p.kind='bazaar' AND p.channel='email'
             CROSS JOIN LATERAL (SELECT (extract(epoch FROM l.ends_at)*1000000)::bigint AS ends_at_us) source
             WHERE l.state='active' AND l.kind='item' AND l.form='auction' AND l.currency='coins'
               AND l.ends_at > statement_timestamp()
               AND l.ends_at <= statement_timestamp() + make_interval(secs=>$1)
               AND a.status='active' AND a.email_verified_at IS NOT NULL AND p.enabled
               AND NOT EXISTS (SELECT 1 FROM bazaar_moderation_holds h WHERE h.listing_id=l.id)
               AND NOT EXISTS (
                   SELECT 1 FROM bazaar_authority_assets asset
                   WHERE asset.listing_id=l.id AND (asset.cancel_requested OR asset.refusal_code IS NOT NULL)
               )
               AND NOT bazaar_item_restricted(l.id,l.price)
               AND NOT EXISTS (
                   SELECT 1 FROM pd_scoped_reminders r
                   WHERE r.account_id=l.owner AND r.kind='bazaar' AND r.channel='email'
                     AND r.entity_key=concat('bazaar/',l.id,'/',source.ends_at_us)
                     AND r.character_id IS NULL AND r.cut IS NULL
               )
             ORDER BY l.ends_at,l.id LIMIT $2",
        )
        .bind(f64::from(2 * LEAD_SECONDS))
        .bind(BATCH)
        .fetch_all(&mut *tx)
        .await?;
        let mut queued = 0;
        for (listing, owner, ends_at_us, consent_revision) in candidates {
            let task = Task {
                reminder: Uuid::now_v7(),
                listing,
                ends_at_us,
                consent_revision,
            };
            let due_at_ms = task.due_at_ms();
            let inserted = sqlx::query(
                "INSERT INTO pd_scoped_reminders(id,account_id,kind,entity_key,channel,due_at_ms)
                 VALUES($1,$2,'bazaar',$3,'email',$4)
                 ON CONFLICT ON CONSTRAINT pd_scoped_reminders_identity DO NOTHING",
            )
            .bind(task.reminder)
            .bind(owner)
            .bind(task.entity_key())
            .bind(due_at_ms)
            .execute(&mut *tx)
            .await?;
            if inserted.rows_affected() == 1 {
                let due =
                    OffsetDateTime::from_unix_timestamp_nanos(i128::from(due_at_ms) * 1_000_000)?;
                // SMTP acceptance can be ambiguous after a timeout. One attempt,
                // with a stable message ID, prevents an automatic resend.
                outbox::enqueue(
                    &mut tx,
                    BAZAAR_REMINDER_DELIVERY_JOB,
                    &serde_json::to_string(&task)?,
                    &task.reminder.to_string(),
                    due,
                    1,
                )
                .await?;
                queued += 1;
            }
        }
        tx.commit().await?;
        Ok(queued)
    }

    /// Dispatch only a live, due outbox claim. The transaction authorizes a
    /// single handoff to SMTP. Recipient addresses stay out of queued payloads.
    pub async fn dispatch_bazaar_reminder(
        &self,
        job: &Job,
        sender: &dyn EmailSender,
    ) -> Result<bool> {
        if !self.bazaar_reminders_enabled() || job.kind != BAZAAR_REMINDER_DELIVERY_JOB {
            return Ok(false);
        }
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let Some(payload) = sqlx::query_scalar::<_, String>(
            "SELECT payload::text FROM outbox
             WHERE id=$1 AND kind=$2 AND attempts=$3 AND state='running'
               AND run_after<=clock_timestamp() AND leased_until>clock_timestamp() FOR SHARE",
        )
        .bind(job.id)
        .bind(BAZAAR_REMINDER_DELIVERY_JOB)
        .bind(job.attempts)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(false);
        };
        let task: Task = serde_json::from_str(&payload)?;
        let Some(owner) = sqlx::query_scalar::<_, Uuid>(
            "SELECT account_id FROM pd_scoped_reminders
             WHERE id=$1 AND kind='bazaar' AND channel='email' AND state='pending'
               AND entity_key=$2 AND due_at_ms=$3 AND character_id IS NULL AND cut IS NULL
             FOR UPDATE",
        )
        .bind(task.reminder)
        .bind(task.entity_key())
        .bind(task.due_at_ms())
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(false);
        };
        // Take the listing lock before reading holds, which Bazaar changes
        // under the same lock. Read the deadline against the database clock.
        sqlx::query("SELECT id FROM bazaar_listings WHERE id=$1 FOR SHARE")
            .bind(task.listing)
            .execute(&mut *tx)
            .await?;
        let recipient: Option<(String, String)> = sqlx::query_as(
            "SELECT a.email,coalesce(a.mail_locale,a.locale)
             FROM accounts a JOIN pd_journal_reminder_preferences p ON p.account_id=a.id
             WHERE a.id=$1 AND a.status='active' AND a.email_verified_at IS NOT NULL
               AND p.kind='bazaar' AND p.channel='email' AND p.enabled AND p.consent_revision=$2
             FOR SHARE OF a,p",
        )
        .bind(owner)
        .bind(task.consent_revision)
        .fetch_optional(&mut *tx)
        .await?;
        let ends_at =
            OffsetDateTime::from_unix_timestamp_nanos(i128::from(task.ends_at_us) * 1000)?;
        let current: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM bazaar_listings l
                 WHERE l.id=$1 AND l.owner=$2 AND l.state='active'
                   AND l.kind='item' AND l.form='auction' AND l.currency='coins'
                   AND l.ends_at=$3 AND l.ends_at>clock_timestamp()
                   AND NOT EXISTS (SELECT 1 FROM bazaar_moderation_holds h WHERE h.listing_id=l.id)
                   AND NOT EXISTS (
                       SELECT 1 FROM bazaar_authority_assets asset
                       WHERE asset.listing_id=l.id AND (asset.cancel_requested OR asset.refusal_code IS NOT NULL)
                   )
                   AND NOT bazaar_item_restricted(l.id,l.price)
             )",
        )
        .bind(task.listing)
        .bind(owner)
        .bind(ends_at)
        .fetch_one(&mut *tx)
        .await?;
        let email = if let Some((recipient, locale)) = recipient.filter(|_| current) {
            let text = message(&locale, Kind::Bazaar)?;
            Some(Email {
                id: task.reminder,
                recipient,
                subject: localized(&locale, "bazaar-subject")?,
                html: ReminderMail { body: &text }.render()?,
                text,
                unsubscribe: None,
            })
        } else {
            None
        };
        sqlx::query("UPDATE pd_scoped_reminders SET state=$2,updated_at=now() WHERE id=$1")
            .bind(task.reminder)
            .bind(if email.is_some() {
                "delivered"
            } else {
                "cancelled"
            })
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        let Some(email) = email else {
            return Ok(false);
        };
        tokio::time::timeout(Duration::from_secs(10), sender.send(&email))
            .await
            .map_err(|_| SendFailed)?
            .map_err(|_| SendFailed)?;
        Ok(true)
    }
}
