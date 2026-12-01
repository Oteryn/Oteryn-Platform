//! Reference-only weekly report email, scheduled and delivered by the outbox worker.
use super::{Error, Locale, Reports, Result, Week, render};
use oteryn_db::outbox::{self, Job, OffsetDateTime};
use oteryn_notify::{Category, Email, EmailSender, EmailTemplate, Unsubscribe};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

pub const SCHEDULE_JOB: &str = "journal.weekly-email.schedule";
pub const DELIVERY_JOB: &str = "journal.weekly-email.deliver";
pub const DELIVERY_MODE_ENV: &str = "OTERYN_JOURNAL_WEEKLY_EMAIL_DELIVERY";

#[derive(Debug, PartialEq, Eq)]
pub enum Delivery {
    Complete,
    SourceUnavailable,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reference {
    account_id: Uuid,
    week_start: i64,
}

#[derive(Debug)]
pub struct WeeklyEmail {
    reports: Reports,
    sender: Arc<dyn EmailSender>,
    unsubscribe: Unsubscribe,
    origin: String,
    cursor: Mutex<Option<Uuid>>,
}

impl WeeklyEmail {
    pub fn new(
        reports: Reports,
        sender: Arc<dyn EmailSender>,
        unsubscribe: Unsubscribe,
        origin: String,
    ) -> Result<Self> {
        let uri: axum::http::Uri = origin.parse().map_err(|_| Error::Invalid)?;
        if uri.scheme_str() != Some("https")
            || uri
                .authority()
                .is_none_or(|authority| authority.as_str().contains('@'))
            || uri.path() != "/"
            || uri.query().is_some()
            || origin.contains('#')
        {
            return Err(Error::Invalid);
        }
        Ok(Self {
            reports,
            sender,
            unsubscribe,
            origin: origin.trim_end_matches('/').to_owned(),
            cursor: Mutex::new(None),
        })
    }

    fn enabled(&self) -> bool {
        self.reports.flags.enabled && self.reports.flags.weekly_email
    }

    async fn schedule(&self) -> Result<()> {
        if !self.enabled() {
            return Ok(());
        }
        let now = OffsetDateTime::now_utc().unix_timestamp();
        const WEEK: i64 = 7 * 86400;
        const FIRST_MONDAY: i64 = 4 * 86400;
        let week_start = now - (now - FIRST_MONDAY).rem_euclid(WEEK) - WEEK;
        Week::new(week_start, now)?;

        const PAGE: usize = 100;
        let after = *self.cursor.lock().map_err(|_| Error::Unavailable)?;
        let owners: Vec<Uuid> = sqlx::query_scalar(
            "SELECT r.account_id FROM pd_report_preferences r
             JOIN accounts a ON a.id=r.account_id
             JOIN account_notification_prefs n ON n.account_id=r.account_id
             WHERE r.account_id>$1 AND r.email_enabled AND n.category='news' AND n.email_enabled
               AND a.status='active' AND a.email_verified_at IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM pd_report_deliveries d
                               WHERE d.account_id=r.account_id AND d.week_start=$2)
             ORDER BY r.account_id LIMIT $3",
        )
        .bind(after.unwrap_or(Uuid::nil()))
        .bind(week_start)
        .bind(PAGE as i64)
        .fetch_all(&self.reports.pool)
        .await?;
        for &account_id in &owners {
            // Advance before consulting the source so a slow account cannot pin the scan.
            *self.cursor.lock().map_err(|_| Error::Unavailable)? = Some(account_id);
            if self
                .reports
                .complete_week(account_id, week_start, now)
                .await
                .is_ok()
            {
                self.reports
                    .enqueue_weekly_email(Reference {
                        account_id,
                        week_start,
                    })
                    .await?;
            }
        }
        if owners.len() < PAGE {
            *self.cursor.lock().map_err(|_| Error::Unavailable)? = None;
        }
        Ok(())
    }

    pub async fn deliver(&self, job: &Job) -> Result<Delivery> {
        if !self.enabled() {
            return Ok(Delivery::Complete);
        }
        if job.kind != DELIVERY_JOB {
            return Err(Error::Invalid);
        }
        let reference: Reference =
            serde_json::from_str(&job.payload).map_err(|_| Error::Invalid)?;
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let source_unavailable = match self
            .reports
            .complete_week(reference.account_id, reference.week_start, now)
            .await
        {
            Ok(()) => false,
            Err(Error::Unavailable) => true,
            Err(Error::Denied | Error::Invalid | Error::Disabled) => return Ok(Delivery::Complete),
        };
        // Resolve the current verified address and both consents after the source
        // check, immediately before rendering/sending. Queue payloads carry neither.
        let mut tx = self.reports.pool.begin().await?;
        let Some((address, locale, source_retry_open)) =
            recipient(&mut *tx, reference.account_id, Some(reference.week_start)).await?
        else {
            return Ok(Delivery::Complete);
        };
        // Give the source 24 hours from enqueue to recover. After that,
        // persistent outages use the ordinary failure budget.
        if source_unavailable {
            return if source_retry_open {
                Ok(Delivery::SourceUnavailable)
            } else {
                Err(Error::Unavailable)
            };
        }
        let (locale, notify_locale) = match locale.as_str() {
            "en" => (Locale::En, oteryn_notify::Locale::En),
            "pl" => (Locale::Pl, oteryn_notify::Locale::Pl),
            _ => return Err(Error::Invalid),
        };
        let template = EmailTemplate::News {
            title: render::message(locale, "title")?,
            body: format!(
                "{} {}/{}/account/journal/reports?week={}",
                render::message(locale, "email")?,
                self.origin,
                locale.code(),
                reference.week_start,
            ),
        };
        let rendered = template.render(notify_locale).map_err(|_| Error::Invalid)?;
        let unsubscribe = self
            .unsubscribe
            .link(reference.account_id, Category::News, now)
            .map_err(|_| Error::Unavailable)?;
        // Claim the external side effect before SMTP. Consent and address remain
        // locked through commit. An uncertain commit or SMTP result never grants
        // another automatic attempt, including after lease expiry.
        let claimed = sqlx::query(
            "UPDATE pd_report_deliveries SET send_started_at=clock_timestamp()
             WHERE account_id=$1 AND week_start=$2 AND send_started_at IS NULL",
        )
        .bind(reference.account_id)
        .bind(reference.week_start)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if claimed == 0 {
            return Ok(Delivery::Complete);
        }
        let leased = sqlx::query(
            "UPDATE outbox SET max_attempts=1
             WHERE id=$1 AND attempts=$2 AND kind=$3 AND idempotency_key=$4
               AND state='running' AND leased_until>clock_timestamp()",
        )
        .bind(job.id)
        .bind(job.attempts)
        .bind(DELIVERY_JOB)
        .bind(reference.key())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if leased == 0 {
            return Ok(Delivery::Complete);
        }
        tx.commit().await?;
        self.sender
            .send(&Email {
                id: job.id,
                recipient: address,
                subject: rendered.subject,
                text: rendered.text,
                html: rendered.html,
                unsubscribe: Some(unsubscribe),
            })
            .await
            .map(|()| Delivery::Complete)
            .map_err(|_| Error::Unavailable)
    }
}

impl Reference {
    fn key(&self) -> String {
        format!("{}:{}", self.account_id, self.week_start)
    }
}

impl Reports {
    /// Queue a reference only after checking coverage and both email consents.
    pub async fn email_week(&self, account_id: Uuid, week_start: i64, now: i64) -> Result<bool> {
        if !self.flags.weekly_email {
            return Err(Error::Disabled);
        }
        self.complete_week(account_id, week_start, now).await?;
        self.enqueue_weekly_email(Reference {
            account_id,
            week_start,
        })
        .await
    }

    async fn enqueue_weekly_email(&self, reference: Reference) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        if recipient(&mut *tx, reference.account_id, None)
            .await?
            .is_none()
        {
            return Ok(false);
        }
        let inserted = sqlx::query(
            "INSERT INTO pd_report_deliveries(account_id,week_start) VALUES($1,$2)
             ON CONFLICT DO NOTHING",
        )
        .bind(reference.account_id)
        .bind(reference.week_start)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if inserted == 0 {
            return Ok(false);
        }
        let payload = serde_json::to_string(&reference).map_err(|_| Error::Invalid)?;
        let key = reference.key();
        outbox::enqueue(
            &mut tx,
            DELIVERY_JOB,
            &payload,
            &key,
            OffsetDateTime::now_utc(),
            5,
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }
}

impl outbox::Cleanup for WeeklyEmail {
    fn clean(&self) -> outbox::CleanupFuture<'_> {
        Box::pin(async move { self.schedule().await.map_err(|e| e.to_string()) })
    }
}

async fn recipient<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    account: Uuid,
    queued_week: Option<i64>,
) -> Result<Option<(String, String, bool)>> {
    Ok(sqlx::query_as(
        "SELECT a.email,coalesce(a.mail_locale,a.locale),
                coalesce(d.created_at>statement_timestamp()-interval '24 hours',false)
         FROM accounts a
         JOIN pd_report_preferences r ON r.account_id=a.id
         JOIN account_notification_prefs n ON n.account_id=a.id
         LEFT JOIN pd_report_deliveries d ON d.account_id=a.id AND d.week_start=$2
         WHERE a.id=$1 AND a.status='active' AND a.email_verified_at IS NOT NULL
           AND r.email_enabled AND n.category='news' AND n.email_enabled
           AND ($2::bigint IS NULL OR (d.account_id IS NOT NULL AND d.send_started_at IS NULL))
         FOR SHARE OF a,r,n",
    )
    .bind(account)
    .bind(queued_week)
    .fetch_optional(executor)
    .await?)
}
