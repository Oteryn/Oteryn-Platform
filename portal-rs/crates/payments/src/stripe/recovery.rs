mod readback;

use std::{sync::Arc, time::Duration};

use oteryn_db::outbox::{Cleanup, OffsetDateTime};
use serde::Deserialize;
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{StripeProvider, webhook::Service};
use crate::{Amount, Error, coin::REVIEW_CODE, coin_store::CoinPurchases};
use oteryn_web::session::BrowserSession;

#[derive(sqlx::FromRow)]
struct CheckoutRequest {
    order_id: Uuid,
    request_key: Uuid,
    request_body: String,
    status: String,
    minor_units: i64,
    currency: String,
    session_id: Option<String>,
    created_at: OffsetDateTime,
    maturity_policy: Option<String>,
}

impl StripeProvider {
    pub(super) async fn verify_merchant(&self, merchant: &str) -> Result<(), Error> {
        #[derive(Deserialize)]
        struct Account {
            id: String,
        }
        if self.get::<Account>("account").await?.id != merchant {
            return Err(Error::InvalidInput);
        }
        Ok(())
    }

    pub(super) async fn ensure_checkout(
        &self,
        merchant: &str,
        operation: Uuid,
        amount: &Amount,
        session: Option<&BrowserSession>,
    ) -> Result<String, Error> {
        if !self.checkout_ready {
            return Err(Error::Disabled);
        }
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let (order, coins, started, policy): (Uuid, i64, bool, Option<String>) = sqlx::query_as(
            "SELECT o.id,o.coins,o.stripe_checkout_started_at IS NOT NULL,q.maturity_policy::text
             FROM coin_purchase_orders o JOIN coin_purchase_quotes q ON q.id=o.quote_id
             WHERE o.payment_intent_id=$1 AND o.environment=$2 AND o.state='awaiting_payment'
               AND o.minor_units=$3 AND o.currency=$4 AND o.exponent=2 FOR UPDATE OF o",
        )
        .bind(operation)
        .bind(&self.environment)
        .bind(amount.minor_units)
        .bind(&amount.currency)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::NotFound)?;
        if !started {
            let started_at = crate::order_expiry::payment_admission_time(&mut *tx, order)
                .await?
                .ok_or(Error::IllegalTransition)?;
            if !policy.as_deref().is_some_and(|policy| {
                crate::coin_store::MaturityQuote::matches_stripe(policy, merchant)
            }) {
                return Err(Error::InvalidInput);
            }
            sqlx::query("INSERT INTO stripe_checkouts(order_id) VALUES($1) ON CONFLICT DO NOTHING")
                .bind(order)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "INSERT INTO stripe_checkout_requests
                    (order_id,environment,merchant,request_key,minor_units,currency,request_body)
                 VALUES($1,$2,$3,$4,$5,$6,$7)",
            )
            .bind(order)
            .bind(&self.environment)
            .bind(merchant)
            .bind(operation)
            .bind(amount.minor_units)
            .bind(&amount.currency)
            .bind(self.checkout_body(order, amount, coins))
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE coin_purchase_orders SET stripe_checkout_started_at=$2
                 WHERE id=$1",
            )
            .bind(order)
            .bind(started_at)
            .execute(&mut *tx)
            .await?;
        }
        if let Some(session) = session
            && !session.live_in(&mut tx).await?
        {
            return Err(Error::SessionExpired);
        }
        tx.commit().await?;
        self.recover_checkout(merchant, order, session).await
    }

    async fn recover_checkout(
        &self,
        merchant: &str,
        order: Uuid,
        browser: Option<&BrowserSession>,
    ) -> Result<String, Error> {
        let row: CheckoutRequest = sqlx::query_as(
            "SELECT r.order_id,r.request_key,r.request_body,r.status,r.minor_units,r.currency,
                    r.created_at,s.session_id,q.maturity_policy::text AS maturity_policy
             FROM stripe_checkout_requests r JOIN stripe_checkouts s USING(order_id)
             JOIN coin_purchase_orders o ON o.id=r.order_id
             JOIN coin_purchase_quotes q ON q.id=o.quote_id
             WHERE r.order_id=$1 AND r.environment=$2 AND r.merchant=$3",
        )
        .bind(order)
        .bind(&self.environment)
        .bind(merchant)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::Unavailable)?;
        if row.status == "bound" {
            return row.session_id.ok_or(Error::Unavailable);
        }
        if row.status == "review" {
            return Err(Error::Unavailable);
        }
        if !row.maturity_policy.as_deref().is_some_and(|policy| {
            crate::coin_store::MaturityQuote::matches_stripe(policy, merchant)
        }) {
            self.review_checkout(order, "purchase_requote_required", browser)
                .await?;
            return Err(Error::InvalidInput);
        }
        let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&self.pool)
            .await?;
        if now - row.created_at >= time::Duration::hours(23) {
            self.review_checkout(order, "provider_key_expiring", browser)
                .await?;
            return Err(Error::Unavailable);
        }

        // Recreate the exact POST, including its original return URLs, while Stripe
        // still guarantees retention. A new request is never sent after that window.
        if let Err(error) = self.verify_merchant(merchant).await {
            if matches!(error, Error::InvalidInput) {
                self.review_checkout(order, "merchant_mismatch", browser)
                    .await?;
            }
            return Err(error);
        }
        let session = self.send_session(row.request_key, row.request_body).await?;
        if session.client_reference_id.as_deref() != Some(&row.order_id.to_string())
            || session.amount_total != Some(row.minor_units)
            || !session
                .currency
                .as_deref()
                .is_some_and(|currency| currency.eq_ignore_ascii_case(&row.currency))
        {
            self.review_checkout(order, "session_binding_mismatch", browser)
                .await?;
            return Err(Error::InvalidInput);
        }
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let status: String = sqlx::query_scalar(
            "SELECT status FROM stripe_checkout_requests WHERE order_id=$1 FOR UPDATE",
        )
        .bind(order)
        .fetch_one(&mut *tx)
        .await?;
        if status == "bound" {
            let bound: Option<String> =
                sqlx::query_scalar("SELECT session_id FROM stripe_checkouts WHERE order_id=$1")
                    .bind(order)
                    .fetch_one(&mut *tx)
                    .await?;
            return bound.ok_or(Error::Unavailable);
        }
        if status == "review" {
            return Err(Error::Unavailable);
        }
        let payer: Uuid =
            sqlx::query_scalar("SELECT payer_account_id FROM coin_purchase_orders WHERE id=$1")
                .bind(order)
                .fetch_one(&mut *tx)
                .await?;
        sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE")
            .bind(payer)
            .execute(&mut *tx)
            .await?;
        let other_session: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM stripe_checkouts WHERE session_id=$1 AND order_id<>$2)",
        )
        .bind(&session.id)
        .bind(order)
        .fetch_one(&mut *tx)
        .await?;
        if other_session {
            flag_checkout(&mut tx, order, "conflicting_reference").await?;
            if let Some(session) = browser
                && !session.live_in(&mut tx).await?
            {
                return Err(Error::SessionExpired);
            }
            tx.commit().await?;
            return Err(Error::InvalidInput);
        }
        let inserted = sqlx::query(
            "INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
             VALUES($1,$2,'stripe',$3,$4,$5,'pending') ON CONFLICT DO NOTHING",
        )
        .bind(row.request_key)
        .bind(payer)
        .bind(&session.id)
        .bind(row.minor_units)
        .bind(&row.currency)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let exact = inserted == 1 || sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM payment_intents WHERE id=$1 AND account_id=$2
                           AND provider='stripe' AND provider_reference=$3 AND amount=$4 AND currency=$5)",
        )
        .bind(row.request_key)
        .bind(payer)
        .bind(&session.id)
        .bind(row.minor_units)
        .bind(&row.currency)
        .fetch_one(&mut *tx)
        .await?;
        if !exact {
            flag_checkout(&mut tx, order, "conflicting_reference").await?;
            if let Some(session) = browser
                && !session.live_in(&mut tx).await?
            {
                return Err(Error::SessionExpired);
            }
            tx.commit().await?;
            return Err(Error::InvalidInput);
        }
        sqlx::query("UPDATE stripe_checkouts SET session_id=$2,checkout_url=$3 WHERE order_id=$1")
            .bind(order)
            .bind(&session.id)
            .bind(session.url)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE stripe_checkout_requests SET status='bound' WHERE order_id=$1")
            .bind(order)
            .execute(&mut *tx)
            .await?;
        if let Some(session) = browser
            && !session.live_in(&mut tx).await?
        {
            return Err(Error::SessionExpired);
        }
        tx.commit().await?;
        Ok(session.id)
    }

    async fn review_checkout(
        &self,
        order: Uuid,
        reason: &str,
        session: Option<&BrowserSession>,
    ) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        flag_checkout(&mut tx, order, reason).await?;
        if let Some(session) = session
            && !session.live_in(&mut tx).await?
        {
            return Err(Error::SessionExpired);
        }
        tx.commit().await?;
        Ok(())
    }
}

async fn flag_checkout(db: &mut PgConnection, order: Uuid, reason: &str) -> Result<(), Error> {
    let changed = sqlx::query(
        "UPDATE stripe_checkout_requests SET status='review' WHERE order_id=$1 AND status='pending'",
    )
    .bind(order)
    .execute(&mut *db)
    .await?
    .rows_affected();
    if changed == 1 {
        sqlx::query(
            "UPDATE coin_purchase_orders SET state='processing',review_required=true,
                 checkout_url=NULL,code=$2,revision=revision+1,updated_at=now()
             WHERE id=$1 AND state='awaiting_payment'",
        )
        .bind(order)
        .bind(REVIEW_CODE)
        .execute(&mut *db)
        .await?;
        review(db, &order.to_string(), json!({"reason": reason})).await?;
    }
    Ok(())
}

pub(super) async fn review(
    db: &mut PgConnection,
    target: &str,
    details: serde_json::Value,
) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
         VALUES(NULL,'stripe.payment_review',$1,'null'::jsonb,$2,$3)",
    )
    .bind(target)
    .bind(details)
    .bind(oteryn_core::new_id())
    .execute(db)
    .await?;
    Ok(())
}

/// One bounded worker job handles Stripe checkout and settlement recovery.
/// Only the same qualified configuration that mounts the Stripe route registers it.
#[derive(Debug)]
pub struct Recovery(pub(super) Service);

// One merchant read and one idempotent POST, plus database acquire and bind.
pub(super) const RECOVERY_BUDGET: Duration =
    Duration::from_secs(2 * super::transport::DEADLINE.as_secs() + 8);

impl Recovery {
    pub const JOB: &str = "stripe.checkout-recovery";

    pub fn configured(pool: PgPool) -> Option<Self> {
        Self::configured_with(pool, |key| std::env::var(key).ok())
    }

    pub(super) fn configured_with(
        pool: PgPool,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Option<Self> {
        let (settings, provider) = StripeProvider::configured_settlement(pool.clone(), lookup)?;
        let host = Arc::new(super::settlement::Host(pool.clone()));
        let coins = Arc::new(CoinPurchases::with_stripe(
            pool,
            settings,
            provider.clone(),
            host,
        ));
        Some(Self(Service { provider, coins }))
    }

    pub(super) async fn run(&self) -> Result<(), Error> {
        let merchant = self.0.provider.merchant.as_deref().ok_or(Error::Disabled)?;
        // Independent claims share the worker deadline. A slow create retry
        // must leave the inbox its own full readback and apply budget.
        let (checkout, event, readback, refund) = tokio::join!(
            self.recover_checkout(merchant),
            self.0.recover_event(merchant),
            self.review_readback(merchant),
            sqlx::__rt::timeout(
                Duration::from_secs(10),
                self.0.reconcile_booked_refund(merchant),
            ),
        );
        checkout?;
        event?;
        readback?;
        // A timed-out readback retains its scheduled retry.
        if let Ok(result) = refund {
            result?;
        }
        Ok(())
    }

    /// A checkout reviewed at its key deadline can release its unpaid slot
    /// only after a complete provider readback. A failed or inconclusive read
    /// keeps review and is retried later.
    async fn review_readback(&self, merchant: &str) -> Result<(), Error> {
        let readback = self.0.provider.review_checkout_readback(merchant);
        match sqlx::__rt::timeout(RECOVERY_BUDGET, readback).await {
            Ok(Ok(()) | Err(Error::InvalidInput | Error::Unavailable)) | Err(_) => Ok(()),
            Ok(Err(error)) => Err(error),
        }
    }

    async fn recover_checkout(&self, merchant: &str) -> Result<(), Error> {
        let provider = &self.0.provider;
        let order: Option<Uuid> = sqlx::query_scalar(
            "WITH due AS (
                SELECT order_id FROM stripe_checkout_requests
                WHERE environment=$1 AND merchant=$2 AND status='pending' AND retry_at<=clock_timestamp()
                ORDER BY retry_at,order_id LIMIT 1 FOR UPDATE SKIP LOCKED
             )
             UPDATE stripe_checkout_requests r SET retry_at=clock_timestamp()+interval '30 seconds'
             FROM due WHERE r.order_id=due.order_id RETURNING r.order_id",
        )
        .bind(&provider.environment)
        .bind(merchant)
        .fetch_optional(&provider.pool)
        .await?;
        if let Some(order) = order {
            let recovery = provider.recover_checkout(merchant, order, None);
            match sqlx::__rt::timeout(RECOVERY_BUDGET, recovery).await {
                Ok(Ok(_) | Err(Error::InvalidInput | Error::Unavailable)) | Err(_) => {}
                Ok(Err(error)) => return Err(error),
            }
        }
        Ok(())
    }
}

impl Cleanup for Recovery {
    fn clean(&self) -> std::pin::Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async { self.run().await.map_err(|error| error.to_string()) })
    }
}
