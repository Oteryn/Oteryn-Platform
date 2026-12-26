use super::{
    Account, AccountState, CaptureSender, Locale, Notifications, NotifyFuture, Result, Unsubscribe,
};
use crate::money_events::Worker;
use oteryn_db::outbox::{self, Cleanup, OffsetDateTime, PgPool, Uuid};
use std::{future::Future, sync::Arc, time::Duration};

async fn in_database<F: Future<Output = Result<()>>>(
    exercise: impl FnOnce(PgPool) -> F,
) -> Result<()> {
    let admin = outbox::PgPoolOptions::new()
        .connect(&std::env::var("PORTAL_TEST_DATABASE_URL")?)
        .await?;
    let schema = format!("money_notify_{}", Uuid::now_v7().simple());
    outbox::query(outbox::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let path = schema.clone();
    let pool = outbox::PgPoolOptions::new()
        .after_connect(move |connection, _| {
            let path = path.clone();
            Box::pin(async move {
                outbox::query("SELECT set_config('search_path',$1,false)")
                    .bind(path)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect_with(admin.connect_options().as_ref().clone())
        .await?;
    let result = async {
        oteryn_db::migrate(&pool).await?;
        exercise(pool.clone()).await
    }
    .await;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
    result
}

async fn account(
    pool: &PgPool,
    email: &str,
    locale: &str,
    mail_locale: Option<&str>,
) -> Result<Uuid> {
    Ok(outbox::query_scalar(
        "INSERT INTO accounts (email,email_verified_at,password_hash,status,locale,mail_locale)
         VALUES ($1,now(),'test','active',$2,$3) RETURNING id",
    )
    .bind(email)
    .bind(locale)
    .bind(mail_locale)
    .fetch_one(pool)
    .await?)
}

async fn auction(
    pool: &PgPool,
    buyer: Uuid,
    seller: Uuid,
    deadline: OffsetDateTime,
) -> Result<Uuid> {
    let id = Uuid::now_v7();
    let reserve = Uuid::now_v7();
    let mut tx = pool.begin().await?;
    outbox::query(
        "INSERT INTO bazaar_listings
            (id,owner,kind,form,currency,price,accept_offers,state,ends_at,leader,leader_max,
             reservation,tibia_funding,listing_deposit_tc)
         VALUES ($1,$2,'character','auction','coins',101,false,'active',$3,$4,200,$5,true,50)",
    )
    .bind(id)
    .bind(seller)
    .bind(deadline - Duration::from_secs(72 * 3600))
    .bind(buyer)
    .bind(reserve)
    .execute(&mut *tx)
    .await?;
    outbox::query(
        "INSERT INTO bazaar_auction_payment_windows
            (listing_id,buyer,reservation,price,original_reserve,deadline,forfeit_key)
         VALUES ($1,$2,$3,101,20,$4,uuidv7())",
    )
    .bind(id)
    .bind(buyer)
    .bind(reserve)
    .bind(deadline)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

async fn annul(pool: &PgPool, listing: Uuid, seller: Uuid) -> Result<()> {
    let mut tx = pool.begin().await?;
    outbox::query("INSERT INTO wallet_accounts (account_id) VALUES ($1)")
        .bind(seller)
        .execute(&mut *tx)
        .await?;
    let refund: Uuid = outbox::query_scalar(
        "INSERT INTO wallet_operations (id,kind,account_id,amount,reference_id,reason)
         VALUES (uuidv7(),'adjustment',$1,50,$2,'bazaar-listing-deposit-refund') RETURNING id",
    )
    .bind(seller)
    .bind(listing)
    .fetch_one(&mut *tx)
    .await?;
    outbox::query(
        "INSERT INTO wallet_operations (id,kind,account_id,amount)
         SELECT forfeit_key,'adjustment','00000000-0000-0000-0000-000000000000',20
         FROM bazaar_auction_payment_windows WHERE listing_id=$1",
    )
    .bind(listing)
    .execute(&mut *tx)
    .await?;
    outbox::query(
        "INSERT INTO bazaar_auction_annulments
            (listing_id,forfeited,forfeit_operation,refund_operation,return_operation)
         SELECT listing_id,20,forfeit_key,$2,uuidv7()
         FROM bazaar_auction_payment_windows WHERE listing_id=$1",
    )
    .bind(listing)
    .bind(refund)
    .execute(&mut *tx)
    .await?;
    outbox::query("UPDATE bazaar_listings SET state='annulled' WHERE id=$1")
        .bind(listing)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

#[derive(Debug)]
struct Recipients(PgPool);

impl AccountState for Recipients {
    fn active_verified(&self, id: Uuid) -> NotifyFuture<'_, Option<Account>> {
        Box::pin(async move {
            let row: Option<(String, String)> = outbox::query_as(
                "SELECT email,locale FROM accounts WHERE id=$1 AND status='active'
                 AND email_verified_at IS NOT NULL",
            )
            .bind(id)
            .fetch_optional(&self.0)
            .await?;
            Ok(row.map(|(email, locale)| Account {
                email,
                locale: if locale == "pl" {
                    Locale::Pl
                } else {
                    Locale::En
                },
            }))
        })
    }
}

#[tokio::test]
async fn money_events_send_both_channels_once_in_the_recipient_locale() -> Result<()> {
    in_database(|pool| async move {
        let now = OffsetDateTime::now_utc();
        let buyer = account(&pool, "buyer@example.invalid", "en", Some("pl")).await?;
        let seller = account(&pool, "seller@example.invalid", "en", None).await?;
        let deadline = now + Duration::from_secs(72 * 3600);
        auction(&pool, buyer, seller, deadline).await?;
        let annulled = auction(&pool, buyer, seller, now).await?;
        annul(&pool, annulled, seller).await?;
        let event: Uuid = outbox::query_scalar(
            "INSERT INTO account_recovery_key_events (account_id,kind,created_at)
             VALUES ($1,'used',$2) RETURNING id",
        )
        .bind(buyer)
        .bind(now - Duration::from_secs(60))
        .fetch_one(&pool)
        .await?;
        outbox::query(
            "INSERT INTO wallet_lifted_credential_events VALUES ($1,'recovery-key:' || $2::uuid)",
        )
        .bind(buyer)
        .bind(event)
        .execute(&pool)
        .await?;
        outbox::query(
            r#"INSERT INTO audit_log (actor,action,target,before,after,request_id,created_at)
             SELECT $2,action,$1::uuid::text,prior::jsonb,changed::jsonb,uuidv7(),$3
             FROM (VALUES
                ('wallet.outgoing_frozen','null','{"frozen_at":"now","unfrozen_at":null}'),
                ('wallet.outgoing_unfrozen','{"unfrozen_at":null}','{"unfrozen_at":"now"}'),
                ('wallet.outgoing_unfrozen','{"unfrozen_at":"now"}','{"unfrozen_at":"now","reason":"ignored"}'),
                ('wallet.recovery_hold_lifted','null','{"credential_events_lifted":1}'),
                ('wallet.recovery_hold_lifted','null','{"credential_events_lifted":0}')
             ) AS events(action,prior,changed)"#,
        )
        .bind(buyer)
        .bind(seller)
        .bind(now)
        .execute(&pool)
        .await?;

        let disabled = Worker::from_lookup(pool.clone(), |_| None);
        disabled.clean().await?;
        assert!(outbox::claim(&pool, 32, 60).await?.is_empty());
        let count: i64 = outbox::query_scalar("SELECT count(*) FROM notifications")
            .fetch_one(&pool)
            .await?;
        assert_eq!(count, 0);

        let worker = Worker::from_lookup(pool.clone(), |key| {
            (key == "OTERYN_NOTIFY_MONEY_EVENTS").then(|| "true".to_owned())
        });
        let (first, concurrent) = tokio::join!(worker.scan_at(Some(now)), worker.scan_at(Some(now)));
        assert_eq!(first? + concurrent?, 7);
        let reminder_at = deadline - Duration::from_secs(24 * 3600);
        assert_eq!(worker.scan_at(Some(reminder_at)).await?, 1);

        let service = Notifications {
            pool: pool.clone(),
            accounts: Arc::new(Recipients(pool.clone())),
            unsubscribe: Unsubscribe::new(vec![42; 32], "https://example.invalid/unsubscribe".into())?,
        };
        let expected = [
            ("buyer@example.invalid", "pl", "Wygrana aukcja — płatność wymagana", "81 TC"),
            ("buyer@example.invalid", "pl", "Przypomnienie o płatności za aukcję", "81 TC"),
            ("buyer@example.invalid", "pl", "Aukcja unieważniona z powodu braku płatności", "20 TC"),
            ("seller@example.invalid", "en", "Auction annulled for non-payment", "50 TC"),
            ("buyer@example.invalid", "pl", "Zablokowano wychodzące operacje na monetach", "zablokowane"),
            ("buyer@example.invalid", "pl", "Zniesiono blokadę wychodzących operacji na monetach", "zniesiona"),
            ("buyer@example.invalid", "pl", "Rozpoczęto blokadę po odzyskaniu konta", "Pierwotny termin"),
            ("buyer@example.invalid", "pl", "Zniesiono blokadę po odzyskaniu konta", "przed terminem"),
        ];
        let capture = CaptureSender::default();
        let jobs = outbox::claim(&pool, 32, 60).await?;
        assert_eq!(jobs.len(), expected.len());
        for job in &jobs {
            service.deliver(job, &capture).await?;
            service.deliver(job, &capture).await?;
            outbox::finish(&pool, job, None, false).await?;
        }
        let buyer_notices = Notifications::list_for(&pool, service.accounts.as_ref(), buyer, false, 32).await?;
        let seller_notices = Notifications::list_for(&pool, service.accounts.as_ref(), seller, false, 32).await?;
        assert_eq!(buyer_notices.len() + seller_notices.len(), expected.len());
        let date: String = outbox::query_scalar(
            "SELECT to_char($1::timestamptz AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI:SS')",
        )
        .bind(deadline)
        .fetch_one(&pool)
        .await?;
        {
            let mail = capture.emails.lock().map_err(|_| "capture lock poisoned")?;
            assert_eq!(mail.len(), expected.len());
            for (recipient, locale, subject, fragment) in expected {
                let email = mail.iter().find(|email| email.subject == subject && email.recipient == recipient)
                    .ok_or_else(|| format!("missing email for {subject}"))?;
                let rendered_text = email.text.replace(['\u{2068}', '\u{2069}'], "");
                assert!(rendered_text.contains(fragment), "{}", email.text);
                assert!(email.html.contains(&format!("<html lang=\"{locale}\">")));
                let notices = if locale == "pl" { &buyer_notices } else { &seller_notices };
                let notice = notices.iter().find(|notice| notice.subject == subject)
                    .ok_or_else(|| format!("missing portal notice for {subject}"))?;
                assert_eq!(notice.body, email.text);
                if fragment == "81 TC" {
                    assert!(rendered_text.contains(&format!("{date} UTC")));
                }
            }
        }
        assert_eq!(worker.scan_at(Some(reminder_at)).await?, 0);
        assert!(outbox::claim(&pool, 32, 60).await?.is_empty());
        Ok(())
    })
    .await
}

#[tokio::test]
async fn reminder_includes_exactly_twenty_four_hours_and_excludes_the_deadline() -> Result<()> {
    in_database(|pool| async move {
        let now = OffsetDateTime::from_unix_timestamp(1_800_000_000)?;
        let buyer = account(&pool, "buyer@example.invalid", "en", None).await?;
        let seller = account(&pool, "seller@example.invalid", "en", None).await?;
        let day = Duration::from_secs(24 * 3600);
        let tick = Duration::from_micros(1);
        let before_window = auction(&pool, buyer, seller, now + day + tick).await?;
        let window_start = auction(&pool, buyer, seller, now + day).await?;
        let just_before_deadline = auction(&pool, buyer, seller, now + tick).await?;
        let deadline = auction(&pool, buyer, seller, now).await?;
        let worker = Worker::from_lookup(pool.clone(), |_| Some("true".into()));
        assert_eq!(worker.scan_at(Some(now)).await?, 5);
        let reminders: Vec<String> = outbox::query_scalar(
            "SELECT body FROM notifications WHERE subject='Auction payment reminder'",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(reminders.len(), 2);
        for id in [window_start, just_before_deadline] {
            assert!(reminders.iter().any(|body| body.contains(&id.to_string())));
        }
        for id in [before_window, deadline] {
            assert!(reminders.iter().all(|body| !body.contains(&id.to_string())));
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn paid_auction_suppresses_queued_payment_mail() -> Result<()> {
    in_database(|pool| async move {
        let now = OffsetDateTime::now_utc();
        let buyer = account(&pool, "buyer@example.invalid", "en", None).await?;
        let seller = account(&pool, "seller@example.invalid", "en", None).await?;
        let listing = auction(&pool, buyer, seller, now + Duration::from_secs(3600)).await?;
        let failed = auction(&pool, buyer, seller, now+Duration::from_secs(3600)).await?;
        outbox::query("INSERT INTO bazaar_auction_funding_failures(listing_id,buyer,reservation,reason,deadline)
            SELECT listing_id,buyer,reservation,'window_unavailable',deadline FROM bazaar_auction_payment_windows WHERE listing_id=$1")
            .bind(failed).execute(&pool).await?;
        let worker = Worker::from_lookup(pool.clone(), |_| Some("true".into()));
        assert_eq!(worker.scan_at(Some(now)).await?, 2);
        outbox::query("UPDATE bazaar_listings SET state='awaiting_delivery' WHERE id=$1")
            .bind(listing)
            .execute(&pool)
            .await?;
        let service = Notifications {
            pool: pool.clone(),
            accounts: Arc::new(Recipients(pool.clone())),
            unsubscribe: Unsubscribe::new(
                vec![42; 32],
                "https://example.invalid/unsubscribe".into(),
            )?,
        };
        let capture = CaptureSender::default();
        let jobs = outbox::claim(&pool, 32, 60).await?;
        assert_eq!(jobs.len(), 2);
        for job in jobs {
            service.deliver(&job, &capture).await?;
        }
        assert!(
            capture
                .emails
                .lock()
                .map_err(|_| "capture lock")?
                .is_empty()
        );
        assert_eq!(worker.scan_at(Some(now)).await?, 0);
        Ok(())
    })
    .await
}

#[derive(Debug)]
struct PayDuringSend {
    pool: PgPool,
    listing: Uuid,
}

impl crate::EmailSender for PayDuringSend {
    fn send<'a>(&'a self, _: &'a crate::Email) -> NotifyFuture<'a, ()> {
        Box::pin(async move {
            let mut tx = self.pool.begin().await?;
            outbox::query("SELECT id FROM bazaar_listings WHERE id=$1 FOR UPDATE NOWAIT")
                .bind(self.listing)
                .fetch_one(&mut *tx)
                .await?;
            let paid = outbox::query("UPDATE bazaar_listings SET state='awaiting_delivery' WHERE id=$1 AND state='active'")
                .bind(self.listing).execute(&mut *tx).await?;
            assert_eq!(paid.rows_affected(), 1);
            tx.commit().await?;
            Ok(())
        })
    }
}

#[tokio::test]
async fn payment_commits_during_mail_dispatch() -> Result<()> {
    in_database(|pool| async move {
        let now = OffsetDateTime::now_utc();
        let buyer = account(&pool, "buyer@example.invalid", "en", None).await?;
        let seller = account(&pool, "seller@example.invalid", "en", None).await?;
        let listing = auction(&pool, buyer, seller, now + Duration::from_secs(3600)).await?;
        let worker = Worker::from_lookup(pool.clone(), |_| Some("true".into()));
        assert_eq!(worker.scan_at(Some(now)).await?, 2);
        let service = Notifications {
            pool: pool.clone(),
            accounts: Arc::new(Recipients(pool.clone())),
            unsubscribe: Unsubscribe::new(vec![42;32], "https://example.invalid/unsubscribe".into())?,
        };
        let jobs = outbox::claim(&pool, 32, 60).await?;
        assert_eq!(jobs.len(), 2);
        let sender = PayDuringSend {pool: pool.clone(), listing};
        for job in jobs {
            service.deliver(&job, &sender).await?;
        }
        let sent: i64 = outbox::query_scalar("SELECT count(*) FROM email_outbox WHERE bazaar_payment_listing=$1 AND delivered_at IS NOT NULL")
            .bind(listing).fetch_one(&pool).await?;
        assert_eq!(sent,1);
        Ok(())
    }).await
}

#[test]
fn sandbox_payment_notices_use_only_the_payment_reference() -> Result<()> {
    let payment = Uuid::now_v7().to_string();
    let mut args = fluent_bundle::FluentArgs::new();
    args.set("payment", payment.clone());
    for locale in [Locale::Pl, Locale::En] {
        for result in ["paid", "failed", "held", "refunded"] {
            let key = format!("money-payment-{result}");
            assert!(!crate::service::translate(locale, &format!("{key}-subject"))?.is_empty());
            let body =
                crate::service::translate_with_args(locale, &format!("{key}-body"), Some(&args))?;
            assert!(body.contains(&payment));
        }
    }
    Ok(())
}

#[tokio::test]
async fn postgres_sandbox_payment_notices_claim_each_result_once() -> Result<()> {
    in_database(|pool| async move {
        let owner=account(&pool,"payer@example.invalid","pl",None).await?;
        let paid=Uuid::now_v7();
        let held=Uuid::now_v7();
        outbox::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state) VALUES
            ($1,$3,'test','private-paid',250,'PLN','refunded'),
            ($2,$3,'test','private-held',250,'PLN','succeeded'),
            (uuidv7(),$3,'test','private-decline',250,'PLN','failed'),
            (uuidv7(),$3,'stripe','private-other',250,'PLN','failed'),
            (uuidv7(),$3,'test','private-pending',250,'PLN','pending')")
            .bind(paid).bind(held).bind(owner).execute(&pool).await?;
        outbox::query("INSERT INTO invoices(id,intent_id,account_id,amount,currency) VALUES(uuidv7(),$1,$2,250,'PLN')")
            .bind(paid).bind(owner).execute(&pool).await?;
        outbox::query("INSERT INTO audit_log(action,target,request_id,before,after)
            VALUES ('coin_purchase.payment_held',$1,$2,'null','{}')")
            .bind(owner.to_string()).bind(held).execute(&pool).await?;
        outbox::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state,created_at,updated_at)
            VALUES(uuidv7(),$1,'test','private-old',250,'PLN','failed',now()-interval '8 days',now()-interval '8 days')")
            .bind(owner).execute(&pool).await?;
        // A refund that already advanced to a chargeback still gets its notice.
        let reversed=Uuid::now_v7();
        outbox::query("INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
            VALUES($1,$2,'test','private-reversed',250,'PLN','chargeback')")
            .bind(reversed).bind(owner).execute(&pool).await?;
        outbox::query("INSERT INTO payment_events(id,provider,provider_event_id,intent_id,state,browser_reversal_digest)
            VALUES(uuidv7(),'test','private-refund-event',$1,'refunded',sha256('refund'))")
            .bind(reversed).execute(&pool).await?;
        let disabled=Worker::from_lookup(pool.clone(), |_|None);
        assert_eq!(disabled.scan().await?,0);
        let worker=Worker::from_lookup(pool.clone(),|k|(k=="OTERYN_NOTIFY_MONEY_EVENTS").then(||"true".into()));
        let (a,b)=tokio::join!(worker.scan(),worker.scan());
        assert_eq!(a?+b?,5);
        assert_eq!(worker.scan().await?,0);
        let counts:(i64,i64,i64)=outbox::query_as(
            "SELECT count(*),count(DISTINCT n.subject),count(*) FILTER (WHERE n.body LIKE '%private-%')
             FROM notifications n JOIN email_outbox e USING(id,account_id) WHERE n.account_id=$1")
            .bind(owner).fetch_one(&pool).await?;
        assert_eq!(counts,(5,4,0));
        Ok(())
    }).await
}
