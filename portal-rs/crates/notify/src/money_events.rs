//! Periodic delivery of mandatory Bazaar, Wallet and sandbox payment notices from committed records.
use crate::{EMAIL_JOB, Locale, Rendered, Result, service};
use fluent_bundle::FluentArgs;
use oteryn_db::outbox::{self, Cleanup, CleanupFuture, OffsetDateTime, PgPool, Uuid};

pub const SCAN_JOB: &str = "notify.money-events";
pub const ENABLED_ENV: &str = "OTERYN_NOTIFY_MONEY_EVENTS";

#[derive(Debug)]
pub struct Worker {
    pool: PgPool,
    enabled: bool,
    hold_hours: i32,
}

type Event = (
    Uuid,
    String,
    Uuid,
    String,
    String,
    Option<Uuid>,
    Option<i64>,
    Option<String>,
);

impl Worker {
    pub fn configured(pool: PgPool) -> Self {
        Self::from_lookup(pool, |key| std::env::var(key).ok())
    }

    pub fn from_lookup(pool: PgPool, lookup: impl Fn(&str) -> Option<String>) -> Self {
        Self {
            pool,
            enabled: lookup(ENABLED_ENV).as_deref() == Some("true"),
            hold_hours: lookup("OTERYN_WALLET_SENSITIVE_HOLD_HOURS")
                .and_then(|value| value.parse::<u32>().ok())
                .unwrap_or(24)
                .try_into()
                .unwrap_or(i32::MAX),
        }
    }

    /// Queue one bounded batch, using the database clock for payment deadlines.
    pub async fn scan(&self) -> Result<usize> {
        self.scan_at(None).await
    }

    pub(crate) async fn scan_at(&self, as_of: Option<OffsetDateTime>) -> Result<usize> {
        if !self.enabled {
            return Ok(0);
        }
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let events: Vec<Event> = outbox::query_as(include_str!("money_events.sql"))
            .bind(as_of)
            .bind(self.hold_hours)
            .fetch_all(&mut *tx)
            .await?;
        let mut queued = 0;
        for (id, kind, account, recipient, language, listing, amount, deadline) in events {
            let payment_listing = listing.filter(|_| {
                matches!(
                    kind.as_str(),
                    "auction-payment-due" | "auction-payment-reminder"
                )
            });
            if let Some(listing) = payment_listing
                && !payment_open(&mut tx, listing, as_of).await?
            {
                continue;
            }
            let locale = if language == "pl" {
                Locale::Pl
            } else {
                Locale::En
            };
            let mut args = FluentArgs::new();
            if let Some(listing) = listing {
                args.set(
                    if kind.starts_with("payment-") {
                        "payment"
                    } else {
                        "listing"
                    },
                    listing.to_string(),
                );
            }
            if let Some(amount) = amount {
                args.set("amount", amount.to_string());
            }
            if let Some(deadline) = deadline {
                args.set("deadline", deadline);
            }
            let subject = service::translate(locale, &format!("money-{kind}-subject"))?;
            let body =
                service::translate_with_args(locale, &format!("money-{kind}-body"), Some(&args))?;
            let rendered = Rendered::message(locale, subject, body, None)?;

            // The mail row is the durable event claim. Only the transaction that
            // inserts it can write the notice and queue SMTP for this recipient.
            let inserted = outbox::query(
                "INSERT INTO email_outbox (id,account_id,category,recipient,subject,text_body,html_body,bazaar_payment_listing)
                 VALUES ($1,$2,'security',$3,$4,$5,$6,$7) ON CONFLICT (id) DO NOTHING",
            )
            .bind(id)
            .bind(account)
            .bind(recipient)
            .bind(&rendered.subject)
            .bind(&rendered.text)
            .bind(&rendered.html)
            .bind(payment_listing)
            .execute(&mut *tx)
            .await?;
            if inserted.rows_affected() == 0 {
                continue;
            }
            outbox::query(
                "INSERT INTO notifications (id,account_id,category,subject,body)
                 VALUES ($1,$2,'security',$3,$4)",
            )
            .bind(id)
            .bind(account)
            .bind(rendered.subject)
            .bind(rendered.text)
            .execute(&mut *tx)
            .await?;
            // As with operational mail, an SMTP timeout can mean acceptance.
            outbox::enqueue(
                &mut tx,
                EMAIL_JOB,
                &serde_json::to_string(&id)?,
                &id.to_string(),
                OffsetDateTime::now_utc(),
                1,
            )
            .await?;
            queued += 1;
        }
        tx.commit().await?;
        Ok(queued)
    }
}

impl Cleanup for Worker {
    fn clean(&self) -> CleanupFuture<'_> {
        Box::pin(async move {
            self.scan()
                .await
                .map(|_| ())
                .map_err(|_| "money event notification scan failed".into())
        })
    }
}

pub(crate) async fn payment_delivery(pool: &PgPool, mail: Uuid) -> Result<bool> {
    // A payment may cross dispatch. Release the connection before contacting SMTP.
    Ok(outbox::query_scalar(
        "SELECT m.bazaar_payment_listing IS NULL OR EXISTS (
            SELECT FROM bazaar_open_payment_windows p
            WHERE p.listing_id=m.bazaar_payment_listing
              AND p.ends_at<=statement_timestamp() AND statement_timestamp()<p.deadline
         ) FROM email_outbox m WHERE m.id=$1",
    )
    .bind(mail)
    .fetch_one(pool)
    .await?)
}

async fn payment_open(
    tx: &mut outbox::Transaction<'_, outbox::Postgres>,
    listing: Uuid,
    as_of: Option<OffsetDateTime>,
) -> Result<bool> {
    // Serialize the scanner’s notification inserts with payment.
    outbox::query("SELECT id FROM bazaar_listings WHERE id=$1 FOR SHARE")
        .bind(listing)
        .fetch_one(&mut **tx)
        .await?;
    Ok(outbox::query_scalar(
        "SELECT EXISTS(SELECT FROM bazaar_open_payment_windows
        WHERE listing_id=$1 AND COALESCE($2,statement_timestamp()) >= ends_at
          AND COALESCE($2,statement_timestamp()) < deadline)",
    )
    .bind(listing)
    .bind(as_of)
    .fetch_one(&mut **tx)
    .await?)
}
