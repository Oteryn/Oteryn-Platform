#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use oteryn_db::outbox::{self, OffsetDateTime, Uuid};
use oteryn_notify::*;
use std::sync::Arc;

#[derive(Debug)]
struct Accounts;
impl AccountState for Accounts {
    fn active_verified(&self, id: Uuid) -> NotifyFuture<'_, Option<Account>> {
        Box::pin(async move {
            Ok((!id.is_nil()).then(|| Account {
                email: "reader@example.invalid".into(),
                locale: Locale::En,
            }))
        })
    }
}
fn signer() -> Unsubscribe {
    Unsubscribe::new(
        vec![42; 32],
        "https://portal.example.invalid/unsubscribe".into(),
    )
    .unwrap()
}
/// A password change also revokes passkeys and the recovery key, so the
/// owner's notice says so plainly in both languages.
#[test]
fn password_changed_notice_states_revoked_credentials() {
    for (locale, passkeys, recovery) in [
        (Locale::En, "passkeys", "recovery key were revoked"),
        (
            Locale::Pl,
            "klucze dostępu",
            "klucz odzyskiwania zostały unieważnione",
        ),
    ] {
        let rendered = EmailTemplate::PasswordChanged.render(locale).unwrap();
        assert!(rendered.text.contains(passkeys), "{}", rendered.text);
        assert!(rendered.text.contains(recovery), "{}", rendered.text);
    }
}
#[test]
fn templates_and_tokens() {
    let id = Uuid::now_v7();
    let signer = signer();
    let token = signer.token(id, Category::News, 100).unwrap();
    assert_eq!(signer.verify(&token, 99).unwrap(), (id, Category::News));
    assert!(signer.verify(&token, 100).is_err());
    assert!(signer.verify(&(token + "0"), 99).is_err());
    assert!(signer.token(id, Category::Security, 100).is_err());
    assert!(Unsubscribe::new(vec![0; 2], "http://invalid".into()).is_err());
    for locale in [Locale::Pl, Locale::En] {
        for template in [
            EmailTemplate::PasswordChanged,
            EmailTemplate::NewDevice {
                device: "<script>".into(),
            },
            EmailTemplate::News {
                title: "News".into(),
                body: "<script>".into(),
            },
            EmailTemplate::Support {
                body: "Hello".into(),
            },
        ] {
            let rendered = template.render(locale).unwrap();
            assert!(!rendered.html.contains("<script>"));
            assert!(!rendered.text.is_empty());
        }
    }
    assert!(
        EmailTemplate::News {
            title: "\r\nheader".into(),
            body: "ok".into()
        }
        .render(Locale::En)
        .is_err()
    );
}

struct Database {
    pool: outbox::PgPool,
    admin: outbox::PgPool,
    schema: String,
}
impl Database {
    async fn new() -> Result<Option<Self>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = outbox::PgPoolOptions::new().connect(&url).await?;
        let schema = format!("t36_{}", Uuid::now_v7().simple());
        outbox::query(outbox::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let path = schema.clone();
        let pool = outbox::PgPoolOptions::new()
            .after_connect(move |c, _| {
                let path = path.clone();
                Box::pin(async move {
                    outbox::query("SELECT set_config('search_path',$1,false)")
                        .bind(path)
                        .execute(c)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        Ok(Some(Self {
            pool,
            admin,
            schema,
        }))
    }
    fn service(&self) -> Notifications {
        Notifications {
            pool: self.pool.clone(),
            accounts: Arc::new(Accounts),
            unsubscribe: signer(),
        }
    }
    async fn close(self) -> Result<()> {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
}
#[tokio::test]
async fn transaction_preferences_security_and_read_state() -> Result<()> {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let service = db.service();
    let account = Uuid::now_v7();
    let mut tx = db.pool.begin().await?;
    assert!(
        service
            .enqueue(&mut tx, Uuid::nil(), &EmailTemplate::PasswordChanged)
            .await
            .is_err()
    );
    assert!(
        service
            .preferences(&mut tx, account, Category::Security, false, true)
            .await
            .is_err()
    );
    service
        .enqueue(&mut tx, account, &EmailTemplate::PasswordChanged)
        .await?;
    tx.rollback().await?;
    assert_eq!(outbox::counts(&db.pool).await?.pending, 0);
    assert!(service.list(account, false, 10).await?.is_empty());
    let mut tx = db.pool.begin().await?;
    let news = EmailTemplate::News {
        title: "News".into(),
        body: "Hello".into(),
    };
    assert!(service.enqueue(&mut tx, account, &news).await?.is_none());
    service
        .preferences(&mut tx, account, Category::News, true, true)
        .await?;
    service.enqueue(&mut tx, account, &news).await?;
    service
        .enqueue(&mut tx, account, &EmailTemplate::PasswordChanged)
        .await?;
    tx.commit().await?;
    let jobs = outbox::claim(&db.pool, 10, 60).await?;
    let mut tx = db.pool.begin().await?;
    let token = signer().token(
        account,
        Category::News,
        OffsetDateTime::now_utc().unix_timestamp() + 60,
    )?;
    assert!(
        service
            .unsubscribe(&mut tx, &(token.clone() + "x"))
            .await
            .is_err()
    );
    service.unsubscribe(&mut tx, &token).await?;
    tx.commit().await?;
    let capture = CaptureSender::default();
    for job in &jobs {
        service.deliver(job, &capture).await?;
        service.deliver(job, &capture).await?;
        outbox::finish(&db.pool, job, None, false).await?;
    }
    let emails = capture.emails.lock().unwrap().clone();
    assert_eq!(emails.len(), 1);
    assert!(emails[0].unsubscribe.is_none());
    let notifications = service.list(account, true, 10).await?;
    assert_eq!(notifications.len(), 3);
    assert!(
        !service
            .mark_read(Uuid::now_v7(), notifications[0].id, true)
            .await?
    );
    assert!(
        service
            .mark_read(account, notifications[0].id, true)
            .await?
    );
    assert_eq!(service.list(account, true, 10).await?.len(), 2);
    assert!(
        service
            .mark_read(account, notifications[0].id, false)
            .await?
    );
    assert!(service.list(account, false, 0).await.is_err());
    db.close().await
}
#[derive(Debug)]
struct Failure;
impl EmailSender for Failure {
    fn send<'a>(&'a self, _: &'a Email) -> NotifyFuture<'a, ()> {
        Box::pin(async { Err("temporary SMTP failure".into()) })
    }
}
#[tokio::test]
async fn delivery_retry_then_dead_and_deny() -> Result<()> {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let service = db.service();
    let account = Uuid::now_v7();
    let mut tx = db.pool.begin().await?;
    service
        .enqueue(
            &mut tx,
            account,
            &EmailTemplate::NewDevice {
                device: "Browser".into(),
            },
        )
        .await?;
    tx.commit().await?;
    outbox::query("UPDATE outbox SET max_attempts=2")
        .execute(&db.pool)
        .await?;
    for attempt in 1..=2 {
        let job = outbox::claim(&db.pool, 1, 60).await?.remove(0);
        assert_eq!(job.attempts, attempt);
        assert!(service.deliver(&job, &Failure).await.is_err());
        let deny = Notifications {
            pool: db.pool.clone(),
            accounts: Arc::new(DenyAccounts),
            unsubscribe: signer(),
        };
        assert!(deny.deliver(&job, &CaptureSender::default()).await.is_err());
        assert!(outbox::finish(&db.pool, &job, Some("SMTP failure"), false).await?);
        if attempt == 1 {
            assert_eq!(outbox::counts(&db.pool).await?.pending, 1);
            outbox::query("UPDATE outbox SET run_after=now()")
                .execute(&db.pool)
                .await?;
        }
    }
    assert_eq!(outbox::counts(&db.pool).await?.dead, 1);
    let bad = outbox::Job {
        id: Uuid::now_v7(),
        kind: EMAIL_JOB.into(),
        payload: "invalid".into(),
        attempts: 1,
    };
    assert!(
        service
            .deliver(&bad, &CaptureSender::default())
            .await
            .is_err()
    );
    db.close().await
}

#[tokio::test]
async fn opted_in_email_delivery_and_expired_unsubscribe() -> Result<()> {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let service = db.service();
    let account = Uuid::now_v7();
    assert_eq!(
        service.preference(account, Category::News).await?,
        (false, true)
    );
    assert_eq!(
        service.preference(account, Category::Security).await?,
        (true, true)
    );
    let mut tx = db.pool.begin().await?;
    service
        .preferences(&mut tx, account, Category::News, true, false)
        .await?;
    service
        .enqueue(
            &mut tx,
            account,
            &EmailTemplate::News {
                title: "News".into(),
                body: "Hello <friend>".into(),
            },
        )
        .await?;
    let expired = signer().token(account, Category::News, 1)?;
    assert!(service.unsubscribe(&mut tx, &expired).await.is_err());
    tx.commit().await?;
    let job = outbox::claim(&db.pool, 1, 60).await?.remove(0);
    let capture = CaptureSender::default();
    service.deliver(&job, &capture).await?;
    let email = capture.emails.lock().unwrap()[0].clone();
    assert_eq!(email.text, "News\n\nHello <friend>\n");
    assert!(!email.html.contains("<friend>"));
    assert!(email.html.contains("&#60;friend&#62;") || email.html.contains("&lt;friend&gt;"));
    let url = email.unsubscribe.unwrap();
    let token = url.split_once("?token=").unwrap().1;
    assert_eq!(
        signer().verify(token, OffsetDateTime::now_utc().unix_timestamp())?,
        (account, Category::News)
    );
    assert!(service.list(account, false, 10).await?.is_empty());
    outbox::finish(&db.pool, &job, None, false).await?;
    db.close().await
}

#[derive(Debug)]
struct ConcurrentOptOut {
    service: Notifications,
    account: Uuid,
    token: String,
    category: Category,
    capture: CaptureSender,
}

impl EmailSender for ConcurrentOptOut {
    fn send<'a>(&'a self, email: &'a Email) -> NotifyFuture<'a, ()> {
        Box::pin(async move {
            for thread_only in [false, true] {
                if thread_only && self.category != Category::Forum {
                    continue;
                }
                let mut withdrawal = self.service.pool.begin().await?;
                outbox::query("SET LOCAL lock_timeout = '100ms'")
                    .execute(&mut *withdrawal)
                    .await?;
                let result: Result<()> = async {
                    if thread_only {
                        outbox::query(
                            "DELETE FROM forum_subscriptions s USING forum_mail_batches m
                             WHERE m.email_id=$1 AND s.account_id=m.account_id AND s.thread_id=m.thread_id",
                        )
                            .bind(email.id)
                            .execute(&mut *withdrawal)
                            .await?;
                    } else {
                        // Match the signed HTTP route's account lock and withdrawal.
                        outbox::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
                            .bind(self.account)
                            .execute(&mut *withdrawal)
                            .await?;
                        self.service
                            .unsubscribe(&mut withdrawal, &self.token)
                            .await?;
                    }
                    Ok(())
                }
                .await;
                let Err(error) = result else {
                    withdrawal.commit().await?;
                    return Err("withdrawal committed before SMTP started".into());
                };
                assert_eq!(
                    error
                        .downcast_ref::<outbox::Error>()
                        .and_then(outbox::Error::as_database_error)
                        .and_then(|e| e.code())
                        .as_deref(),
                    Some("55P03")
                );
                withdrawal.rollback().await?;
            }
            self.capture.send(email).await
        })
    }
}

#[tokio::test]
async fn optional_dispatch_serializes_signed_opt_out() -> Result<()> {
    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    let service = db.service();
    let account = Uuid::now_v7();
    outbox::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
         VALUES($1,'reader@example.invalid','fixture','active','en',now())",
    )
    .bind(account)
    .execute(&db.pool)
    .await?;
    for (category, template) in [
        (
            Category::News,
            Some(EmailTemplate::News {
                title: "News".into(),
                body: "A news update".into(),
            }),
        ),
        (
            Category::Support,
            Some(EmailTemplate::Support {
                body: "A support update".into(),
            }),
        ),
        (Category::Forum, None),
    ] {
        let mut tx = db.pool.begin().await?;
        service
            .preferences(&mut tx, account, category, true, false)
            .await?;
        for _ in 0..2 {
            if let Some(template) = &template {
                service.enqueue(&mut tx, account, template).await?;
            } else {
                enqueue_forum_fixture(&mut tx, account).await?;
            }
        }
        tx.commit().await?;
        exercise_optional_dispatch(&db, account, category).await?;
    }
    db.close().await
}

async fn enqueue_forum_fixture(
    tx: &mut outbox::Transaction<'_, outbox::Postgres>,
    account: Uuid,
) -> Result<()> {
    let id: Uuid = outbox::query_scalar(
        "WITH author AS (
             INSERT INTO accounts(email,password_hash,status,locale)
             VALUES(uuidv7()::text || '@example.invalid','fixture','active','en') RETURNING id
         ), board AS (
             INSERT INTO forum_boards(name_pl,name_en,position,visibility)
             VALUES('Forum','Forum',100,'public') RETURNING id
         ), thread AS (
             INSERT INTO forum_threads(board_id,author_id,title)
             SELECT board.id,author.id,'Thread' FROM board,author RETURNING id,author_id
         ), subscription AS (
             INSERT INTO forum_subscriptions(thread_id,account_id,subscribed_at)
             SELECT id,$1,now() FROM thread
         ), reply AS (
             INSERT INTO forum_posts(thread_id,author_id,position,body,created_at)
             SELECT id,author_id,1,'Reply',now()+interval '1 second' FROM thread
         ), mail AS (
             INSERT INTO email_outbox(account_id,category,recipient,subject,text_body,html_body)
             VALUES($1,'forum','reader@example.invalid','Forum','Reply','Reply') RETURNING id
         )
         INSERT INTO forum_mail_batches(thread_id,account_id,window_starts,email_id,visibility)
         SELECT thread.id,$1,now(),mail.id,'public' FROM thread,mail RETURNING email_id",
    )
    .bind(account)
    .fetch_one(&mut **tx)
    .await?;
    outbox::enqueue(
        tx,
        EMAIL_JOB,
        &serde_json::to_string(&id)?,
        &id.to_string(),
        OffsetDateTime::now_utc(),
        5,
    )
    .await?;
    Ok(())
}

async fn exercise_optional_dispatch(
    db: &Database,
    account: Uuid,
    category: Category,
) -> Result<()> {
    let service = db.service();
    let token = service.unsubscribe.token(
        account,
        category,
        OffsetDateTime::now_utc().unix_timestamp() + 60,
    )?;
    let sender = ConcurrentOptOut {
        service: db.service(),
        account,
        token,
        category,
        capture: CaptureSender::default(),
    };
    let claimed = outbox::claim(&db.pool, 1, 60)
        .await?
        .pop()
        .ok_or("missing queued mail job")?;
    let mail_id: Uuid = serde_json::from_str(&claimed.payload)?;
    service.deliver(&claimed, &sender).await?;
    assert!(outbox::finish(&db.pool, &claimed, None, false).await?);
    assert!(
        outbox::query_scalar::<_, bool>(
            "SELECT delivered_at IS NOT NULL FROM email_outbox WHERE id=$1"
        )
        .bind(mail_id)
        .fetch_one(&db.pool)
        .await?,
        "{category:?} send did not record delivery"
    );
    let mut tx = db.pool.begin().await?;
    assert!(
        service
            .unsubscribe(&mut tx, &format!("{}0", sender.token))
            .await
            .is_err()
    );
    service.unsubscribe(&mut tx, &sender.token).await?;
    service.unsubscribe(&mut tx, &sender.token).await?;
    tx.commit().await?;
    assert!(!service.preference(account, category).await?.0);
    let restarted = db.service();
    restarted.deliver(&claimed, &sender).await?;
    let queued = outbox::claim(&db.pool, 1, 60)
        .await?
        .pop()
        .ok_or("missing queued mail job")?;
    restarted.deliver(&queued, &sender).await?;
    assert!(outbox::finish(&db.pool, &queued, None, false).await?);
    let suppressed_id: Uuid = serde_json::from_str(&queued.payload)?;
    assert!(
        !outbox::query_scalar::<_, bool>(
            "SELECT delivered_at IS NOT NULL FROM email_outbox WHERE id=$1"
        )
        .bind(suppressed_id)
        .fetch_one(&db.pool)
        .await?
    );
    assert_eq!(
        sender
            .capture
            .emails
            .lock()
            .map_err(|_| "mail capture unavailable")?
            .len(),
        1
    );
    Ok(())
}

#[test]
fn password_changed_notice_names_revoked_credentials() {
    for (locale, revoked) in [
        (
            Locale::En,
            ["other sign-ins were ended", "passkeys", "recovery key"],
        ),
        (
            Locale::Pl,
            [
                "Zakończono wszystkie inne logowania",
                "klucze dostępu",
                "klucz odzyskiwania",
            ],
        ),
    ] {
        let rendered = EmailTemplate::PasswordChanged.render(locale).unwrap();
        for phrase in revoked {
            assert!(rendered.text.contains(phrase), "{phrase}");
        }
    }
}

#[test]
fn account_and_journal_templates_render_in_the_selected_language() {
    for (template, en, pl) in [
        (
            EmailTemplate::RecoveryKeyConfirmed,
            "Recovery key set up",
            "Utworzono klucz odzyskiwania",
        ),
        (
            EmailTemplate::TotpConfirmed,
            "Authenticator app set up",
            "Skonfigurowano aplikację uwierzytelniającą",
        ),
        (
            EmailTemplate::JournalReminder {
                intent: Uuid::now_v7(),
            },
            "Oteryn journal reminder",
            "Przypomnienie z dziennika Oteryn",
        ),
    ] {
        for (locale, lang, subject) in [(Locale::En, "en", en), (Locale::Pl, "pl", pl)] {
            let message = template.render(locale).unwrap();
            assert_eq!(message.subject, subject);
            assert!(message.text.starts_with(&format!("{subject}\n\n")));
            assert!(message.html.contains(&format!("lang=\"{lang}\"")));
            assert!(message.html.contains(subject));
        }
    }
}

#[tokio::test]
async fn security_mail_retry_delivers_once_after_restart() -> Result<()> {
    let db = Database::new().await?.ok_or("PostgreSQL is required")?;
    let mut tx = db.pool.begin().await?;
    let id = db
        .service()
        .enqueue(&mut tx, Uuid::now_v7(), &EmailTemplate::TotpConfirmed)
        .await?
        .ok_or("expected security email")?;
    tx.commit().await?;
    let first = outbox::claim(&db.pool, 1, 60)
        .await?
        .pop()
        .ok_or("expected first attempt")?;
    assert!(db.service().deliver(&first, &Failure).await.is_err());
    assert!(outbox::finish(&db.pool, &first, Some("temporary mail failure"), false).await?);
    outbox::query("UPDATE outbox SET run_after=now() WHERE id=$1")
        .bind(first.id)
        .execute(&db.pool)
        .await?;
    let (left, right) = tokio::try_join!(
        outbox::claim(&db.pool, 1, 60),
        outbox::claim(&db.pool, 1, 60)
    )?;
    let mut claimed = left.into_iter().chain(right);
    let retry = claimed.next().ok_or("expected retry")?;
    assert!(claimed.next().is_none());
    assert_eq!(retry.id, first.id);
    assert_eq!(retry.attempts, 2);
    let capture = Arc::new(CaptureSender::default());
    for _ in 0..2 {
        let worker = Delivery::new(db.service(), capture.clone(), None)?;
        assert_eq!(worker.deliver(&retry).await?, Dispatch::Complete);
    }
    assert!(outbox::finish(&db.pool, &retry, None, false).await?);
    let emails = capture.emails.lock().unwrap().clone();
    assert_eq!(emails.len(), 1);
    assert_eq!(emails[0].id, id);
    assert_eq!(emails[0].subject, "Authenticator app set up");
    assert!(emails[0].unsubscribe.is_none());
    db.close().await
}
