use super::*;
use oteryn_db::outbox::{self, Cleanup, Job};
use oteryn_notify::{CaptureSender, Email, EmailSender, NotifyFuture, Unsubscribe};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::sync::Notify;

const ORIGIN: &str = "https://portal.example.invalid";

pub(super) fn worker(
    reports: Reports,
    sender: Arc<dyn EmailSender>,
) -> std::result::Result<weekly::WeeklyEmail, Box<dyn std::error::Error>> {
    Ok(weekly::WeeklyEmail::new(
        reports,
        sender,
        Unsubscribe::new(vec![7; 32], format!("{ORIGIN}/en/unsubscribe"))
            .map_err(|e| e.to_string())?,
        ORIGIN.into(),
    )?)
}

pub(super) async fn claim(pool: &PgPool) -> std::result::Result<Job, Box<dyn std::error::Error>> {
    let mut jobs = outbox::claim(pool, 10, 60).await?;
    assert_eq!(jobs.len(), 1);
    Ok(jobs.remove(0))
}

async fn enable(reports: &Reports) -> TestResult {
    reports.email_preference(id(1), true).await?;
    sqlx::query(
        "INSERT INTO account_notification_prefs(account_id,category,email_enabled)
                 VALUES($1,'news',true)",
    )
    .bind(id(1))
    .execute(&reports.pool)
    .await?;
    Ok(())
}

#[derive(Debug, Default)]
struct GatedSender {
    entered: Notify,
    release: Notify,
    capture: CaptureSender,
}
impl EmailSender for GatedSender {
    fn send<'a>(&'a self, email: &'a Email) -> NotifyFuture<'a, ()> {
        Box::pin(async move {
            self.entered.notify_one();
            self.release.notified().await;
            self.capture.send(email).await
        })
    }
}

#[tokio::test]
async fn postgres_weekly_smtp_serializes_address_and_consents() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (reports, _) = db.service();
    enable(&reports).await?;
    let sender = Arc::new(GatedSender::default());
    let worker = worker(reports.clone(), sender.clone())?;
    worker.clean().await?;
    let job = claim(&db.pool).await?;
    let app = http::router(reports);
    let form = format!("_csrf={}", "c".repeat(64));

    let (delivery, changes) = tokio::join!(worker.deliver(&job), async {
        tokio::time::timeout(Duration::from_secs(2), sender.entered.notified()).await?;
        // Address replacement and news withdrawal have to wait on the rows
        // held by this delivery, even when they arrive during SMTP itself.
        for sql in [
            "UPDATE accounts SET email='new@example.invalid' WHERE id=$1",
            "UPDATE account_notification_prefs SET email_enabled=false WHERE account_id=$1 AND category='news'",
        ] {
            let mut tx = db.pool.begin().await?;
            sqlx::query("SET LOCAL lock_timeout='100ms'")
                .execute(&mut *tx)
                .await?;
            let result = sqlx::query(sql).bind(id(1)).execute(&mut *tx).await;
            assert!(
                matches!(
                    result,
                    Err(sqlx::Error::Database(ref e)) if e.code().as_deref() == Some("55P03")
                ),
                "writer must wait on the SMTP handoff: {sql}"
            );
            tx.rollback().await?;
        }

        let (withdrawal, observed) = tokio::join!(
            journal_request(&app, "/en/account/journal/reports/email", "a", Some(&form)),
            async {
                let result = tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        let waiting: bool = sqlx::query_scalar(
                            "SELECT EXISTS(SELECT 1 FROM pg_stat_activity
                             WHERE query LIKE 'INSERT INTO pd_report_preferences%'
                               AND cardinality(pg_blocking_pids(pid)) > 0)",
                        )
                        .fetch_one(&db.pool)
                        .await?;
                        if waiting {
                            break Ok::<_, sqlx::Error>(());
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await;
                sender.release.notify_one();
                result??;
                Ok::<_, Box<dyn std::error::Error>>(())
            }
        );
        observed?;
        assert_eq!(withdrawal?.0, StatusCode::NO_CONTENT);
        Ok::<_, Box<dyn std::error::Error>>(())
    });
    changes?;
    delivery?;
    assert!(outbox::finish(&db.pool, &job, None, false).await?);
    let enabled: bool =
        sqlx::query_scalar("SELECT email_enabled FROM pd_report_preferences WHERE account_id=$1")
            .bind(id(1))
            .fetch_one(&db.pool)
            .await?;
    assert!(!enabled);
    {
        let emails = sender
            .capture
            .emails
            .lock()
            .map_err(|error| error.to_string())?;
        assert_eq!(emails.len(), 1);
        assert_eq!(emails[0].recipient, "reports-owner@example.invalid");
        assert!(
            emails[0]
                .text
                .contains(&format!("{ORIGIN}/en/account/journal/reports?week="))
        );
    }
    db.close().await
}

#[derive(Debug, Default)]
struct RetrySender {
    fail: AtomicBool,
    capture: CaptureSender,
}
impl EmailSender for RetrySender {
    fn send<'a>(&'a self, email: &'a Email) -> NotifyFuture<'a, ()> {
        Box::pin(async move {
            if self.fail.swap(false, Ordering::SeqCst) {
                return Err(std::io::Error::other("fixture SMTP rejection").into());
            }
            self.capture.send(email).await
        })
    }
}

async fn expire(pool: &PgPool, job: &Job) -> TestResult {
    sqlx::query("UPDATE outbox SET leased_until=clock_timestamp()-interval '1 second' WHERE id=$1")
        .bind(job.id)
        .execute(pool)
        .await?;
    Ok(())
}

#[tokio::test]
async fn postgres_weekly_smtp_claim_expiry_retry_and_restart() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let (reports, _) = db.service();
    enable(&reports).await?;
    let sender = Arc::new(RetrySender::default());
    let initial = worker(reports.clone(), sender.clone())?;
    initial.clean().await?;
    initial.clean().await?;
    let old = claim(&db.pool).await?;
    let mut writer = db.pool.begin().await?;
    sqlx::query("SELECT 1 FROM pd_report_preferences WHERE account_id=$1 FOR UPDATE")
        .bind(id(1))
        .execute(&mut *writer)
        .await?;
    let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await?;
    let (delivery, expired) = tokio::join!(initial.deliver(&old), async {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
                ).bind(writer_pid).fetch_one(&db.pool).await?;
                if waiting {
                    break Ok::<_, sqlx::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await??;
        expire(&db.pool, &old).await?;
        writer.rollback().await?;
        Ok::<_, Box<dyn std::error::Error>>(())
    });
    expired?;
    delivery?;
    let current = claim(&db.pool).await?;
    initial.deliver(&old).await?;
    assert!(
        sender
            .capture
            .emails
            .lock()
            .map_err(|error| error.to_string())?
            .is_empty()
    );
    let mut malformed = current.clone();
    malformed.payload = "{}".into();
    assert_eq!(initial.deliver(&malformed).await, Err(Error::Invalid));

    sender.fail.store(true, Ordering::SeqCst);
    assert_eq!(initial.deliver(&current).await, Err(Error::Unavailable));
    let handed_off = || async {
        sqlx::query_scalar::<_, bool>(
            "SELECT handed_off_at IS NOT NULL FROM pd_report_deliveries WHERE account_id=$1",
        )
        .bind(id(1))
        .fetch_one(&db.pool)
        .await
    };
    assert!(!handed_off().await?);
    assert!(outbox::finish(&db.pool, &current, Some("fixture SMTP rejection"), false).await?);
    sqlx::query("UPDATE outbox SET run_after=clock_timestamp() WHERE id=$1")
        .bind(old.id)
        .execute(&db.pool)
        .await?;
    let retry = claim(&db.pool).await?;

    let mut off = reports.clone();
    off.flags.weekly_email = false;
    worker(off, sender.clone())?.deliver(&retry).await?;
    let restarted = worker(reports.clone(), sender.clone())?;
    reports.email_preference(id(1), false).await?;
    restarted.deliver(&retry).await?;
    reports.email_preference(id(1), true).await?;
    sqlx::query("UPDATE account_notification_prefs SET email_enabled=false WHERE account_id=$1 AND category='news'")
        .bind(id(1)).execute(&db.pool).await?;
    restarted.deliver(&retry).await?;
    assert!(
        sender
            .capture
            .emails
            .lock()
            .map_err(|error| error.to_string())?
            .is_empty()
    );
    assert!(!handed_off().await?);

    sqlx::query("UPDATE account_notification_prefs SET email_enabled=true WHERE account_id=$1 AND category='news'")
        .bind(id(1)).execute(&db.pool).await?;
    // The source snapshot may predate the global journal opt-out.
    sqlx::query("UPDATE accounts SET journal_opted_out=true WHERE id=$1")
        .bind(id(1))
        .execute(&db.pool)
        .await?;
    restarted.deliver(&retry).await?;
    assert!(
        sender
            .capture
            .emails
            .lock()
            .map_err(|error| error.to_string())?
            .is_empty()
    );
    assert!(!handed_off().await?);

    sqlx::query("UPDATE accounts SET email='new@example.invalid',locale='pl',journal_opted_out=false WHERE id=$1")
        .bind(id(1))
        .execute(&db.pool)
        .await?;
    restarted.deliver(&retry).await?;
    assert!(handed_off().await?);
    expire(&db.pool, &retry).await?;
    let after_restart = claim(&db.pool).await?;
    worker(reports, sender.clone())?
        .deliver(&after_restart)
        .await?;
    assert!(outbox::finish(&db.pool, &after_restart, None, false).await?);
    {
        let emails = sender
            .capture
            .emails
            .lock()
            .map_err(|error| error.to_string())?;
        assert_eq!(emails.len(), 1);
        assert_eq!(emails[0].id, old.id);
        assert_eq!(emails[0].recipient, "new@example.invalid");
        assert!(
            emails[0]
                .text
                .contains(&format!("{ORIGIN}/pl/account/journal/reports?week="))
        );
        assert!(!emails[0].text.contains("item:ruby"));
    }
    db.close().await
}
