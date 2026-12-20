//! Reference-only weekly report email, scheduled and delivered by the outbox worker.
use super::{Error, Locale, Reports, Result, Week, render};
use oteryn_db::outbox::{self, Job, OffsetDateTime, Postgres, Transaction};
use oteryn_notify::{Category, Email, EmailSender, EmailTemplate, Unsubscribe};
use serde::{Deserialize, Serialize};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use uuid::Uuid;

pub const SCHEDULE_JOB: &str = "journal.weekly-email.schedule";
pub const DELIVERY_JOB: &str = "journal.weekly-email.deliver";
pub const DELIVERY_MODE_ENV: &str = "OTERYN_JOURNAL_WEEKLY_EMAIL_DELIVERY";

pub(super) async fn delivery_message(
    pool: &sqlx::PgPool,
    account: Uuid,
    week: i64,
    locale: Locale,
) -> Result<Option<String>> {
    let key: Option<String> = sqlx::query_scalar(
        "SELECT CASE
            WHEN d.handoff_confirmed_at IS NOT NULL THEN 'email-delivery-sent'
            WHEN d.handoff_started_at IS NOT NULL THEN 'email-delivery-unconfirmed'
            WHEN j.state IN ('pending', 'running') THEN 'email-delivery-queued'
            WHEN j.state IN ('done', 'dead') THEN 'email-delivery-skipped'
         END
         FROM pd_report_deliveries d LEFT JOIN outbox j
           ON j.kind=$3 AND j.idempotency_key=d.account_id::text || ':' || d.week_start::text
         WHERE d.account_id=$1 AND d.week_start=$2",
    )
    .bind(account)
    .bind(week)
    .bind(DELIVERY_JOB)
    .fetch_optional(pool)
    .await?
    .flatten();
    key.as_deref()
        .map(|key| render::message(locale, key))
        .transpose()
}

// Use the two-integer advisory lock namespace, scoped to the preferences table.
// Multiple workers can advertise concurrently. Session state cannot be restored
// from a backup or carried over by a worker that restarts with delivery off.
const WORKER_PRESENCE: i32 = 121250;

/// Hold this connection while running both configured weekly email jobs.
pub async fn register_worker(pool: &sqlx::PgPool) -> Result<sqlx::PgConnection> {
    let mut connection = pool.acquire().await?.detach();
    // Bound stale presence if the worker stops reaching the database.
    sqlx::query("SET idle_session_timeout = '2min'")
        .execute(&mut connection)
        .await?;
    sqlx::query("SELECT pg_advisory_lock_shared($1, 'pd_report_preferences'::regclass::oid::int)")
        .bind(WORKER_PRESENCE)
        .execute(&mut connection)
        .await?;
    Ok(connection)
}

/// Whether a running worker currently advertises weekly email delivery.
pub async fn worker_ready(pool: &sqlx::PgPool) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT FROM pg_locks
            WHERE locktype = 'advisory' AND granted AND mode = 'ShareLock'
              AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
              AND classid = $1::int::oid AND objsubid = 2
              AND objid = 'pd_report_preferences'::regclass::oid
        )",
    )
    .bind(WORKER_PRESENCE)
    .fetch_one(pool)
    .await?)
}
const MAX_DELIVERY_ATTEMPTS: i32 = 5;
// Leave time for the final consent check and acknowledgement within the worker deadline.
const SOURCE_BUDGET: Duration = Duration::from_secs(5);
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(10);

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
        // Weekly and operational mail use the same localized unsubscribe routes.
        if !unsubscribe.operational_ready() {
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
        self.reports.flags.email_delivery()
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
               AND a.status='active' AND a.email_verified_at IS NOT NULL AND NOT a.journal_opted_out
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
                .weekly(account_id, week_start, now)
                .await
                .is_ok()
            {
                self.enqueue(Reference {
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

    async fn enqueue(&self, reference: Reference) -> Result<()> {
        let mut tx = self.reports.pool.begin().await?;
        if recipient(&mut tx, reference.account_id, None)
            .await?
            .is_none()
        {
            return Ok(());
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
            return Ok(());
        }
        let payload = serde_json::to_string(&reference).map_err(|_| Error::Invalid)?;
        let key = format!("{}:{}", reference.account_id, reference.week_start);
        outbox::enqueue(
            &mut tx,
            DELIVERY_JOB,
            &payload,
            &key,
            OffsetDateTime::now_utc(),
            // Retry source and lease failures until an SMTP handoff starts.
            MAX_DELIVERY_ATTEMPTS,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn deliver_queued(&self, job: &Job) -> Result<Delivery> {
        let result = self.deliver(job).await;
        if result == Err(Error::UnconfirmedHandoff) {
            // The handler observed the failure and will acknowledge its live
            // claim. Further attempts can report the persisted fence but cannot
            // call SMTP. An abandoned claim retains its single-handoff budget.
            sqlx::query(
                "UPDATE outbox SET max_attempts=GREATEST(max_attempts,$3)
                 WHERE id=$1 AND attempts=$2 AND state='running' AND leased_until>clock_timestamp()",
            )
            .bind(job.id)
            .bind(job.attempts)
            .bind(MAX_DELIVERY_ATTEMPTS)
            .execute(&self.reports.pool)
            .await?;
        }
        result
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
        match Week::new(reference.week_start, now) {
            Ok(_) => {}
            Err(Error::Denied) => return Ok(Delivery::Complete), // The week aged out of retention.
            Err(error) => return Err(error),
        }
        let handoff: Option<(bool, bool)> = sqlx::query_as(
            "SELECT handoff_started_at IS NOT NULL,handoff_confirmed_at IS NOT NULL
             FROM pd_report_deliveries WHERE account_id=$1 AND week_start=$2",
        )
        .bind(reference.account_id)
        .bind(reference.week_start)
        .fetch_optional(&self.reports.pool)
        .await?;
        match handoff {
            None | Some((_, true)) => return Ok(Delivery::Complete),
            Some((true, false)) => return Err(Error::UnconfirmedHandoff),
            Some((false, false)) => {}
        }
        // Avoid report I/O for a recipient who already withdrew consent.
        let mut preflight = self.reports.pool.begin().await?;
        oteryn_db::mutation_budget(&mut preflight).await?;
        let eligible = recipient(
            &mut preflight,
            reference.account_id,
            Some(reference.week_start),
        )
        .await?
        .is_some();
        preflight.commit().await?;
        if !eligible {
            return Ok(Delivery::Complete);
        }
        let source_unavailable = match tokio::time::timeout(
            SOURCE_BUDGET,
            self.reports
                .weekly(reference.account_id, reference.week_start, now),
        )
        .await
        {
            Ok(Ok(_)) => false,
            Ok(Err(Error::Unavailable)) | Err(_) => true,
            Ok(Err(Error::Denied | Error::Invalid | Error::Disabled)) => {
                return Ok(Delivery::Complete);
            }
            Ok(Err(error)) => return Err(error),
        };

        // Hold the account and consent locks from recipient resolution through SMTP.
        let mut tx = self.reports.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let Some((address, locale, source_retry_open)) =
            recipient(&mut tx, reference.account_id, Some(reference.week_start)).await?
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
        let link = self
            .unsubscribe
            .link(reference.account_id, Category::News, now)
            .map_err(|_| Error::Unavailable)?;
        let mut unsubscribe = url::Url::parse(&link).map_err(|_| Error::Unavailable)?;
        unsubscribe.set_path(&format!("/{}/unsubscribe", locale.code()));
        let unsubscribe = String::from(unsubscribe);
        // Commit the SMTP fence separately while the account and consents remain
        // locked. Close the retry window atomically with the persisted handoff.
        let started: bool = sqlx::query_scalar(
            "WITH own_claim AS (
                 SELECT id FROM outbox WHERE id=$3 AND attempts=$4 AND kind=$5
                   AND state='running' AND payload=$6::text::jsonb
                   AND leased_until>clock_timestamp()+make_interval(secs => $7)
                 FOR UPDATE
             ), handoff AS (
                 UPDATE pd_report_deliveries SET handoff_started_at=clock_timestamp()
                 WHERE account_id=$1 AND week_start=$2 AND handoff_started_at IS NULL
                   AND EXISTS (SELECT 1 FROM own_claim)
                 RETURNING account_id
             ), fenced AS (
                 UPDATE outbox SET max_attempts=attempts WHERE id IN (SELECT id FROM own_claim)
                   AND EXISTS (SELECT 1 FROM handoff)
                 RETURNING id
             )
             SELECT EXISTS (SELECT 1 FROM fenced)",
        )
        .bind(reference.account_id)
        .bind(reference.week_start)
        .bind(job.id)
        .bind(job.attempts)
        .bind(DELIVERY_JOB)
        .bind(&job.payload)
        .bind(HANDOFF_TIMEOUT.as_secs_f64())
        .fetch_one(&self.reports.pool)
        .await?;
        if !started {
            return Err(Error::Unavailable);
        }
        let email = Email {
            id: job.id,
            recipient: address,
            subject: rendered.subject,
            text: rendered.text,
            html: rendered.html,
            unsubscribe: Some(unsubscribe),
        };
        tokio::time::timeout(HANDOFF_TIMEOUT, self.sender.send(&email))
            .await
            .map_err(|_| Error::UnconfirmedHandoff)?
            .map_err(|_| Error::UnconfirmedHandoff)?;

        sqlx::query(
            "UPDATE pd_report_deliveries SET handoff_confirmed_at=clock_timestamp()
             WHERE account_id=$1 AND week_start=$2",
        )
        .bind(reference.account_id)
        .bind(reference.week_start)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Delivery::Complete)
    }
}

impl outbox::Cleanup for WeeklyEmail {
    fn clean(&self) -> outbox::CleanupFuture<'_> {
        Box::pin(async move { self.schedule().await.map_err(|e| e.to_string()) })
    }
}

async fn recipient(
    tx: &mut Transaction<'_, Postgres>,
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
         WHERE a.id=$1 AND a.status='active' AND a.email_verified_at IS NOT NULL AND NOT a.journal_opted_out
           AND r.email_enabled AND n.category='news' AND n.email_enabled
           AND ($2::bigint IS NULL OR d.account_id IS NOT NULL)
         FOR SHARE OF a,r,n",
    )
    .bind(account)
    .bind(queued_week)
    .fetch_optional(&mut **tx)
    .await?)
}
