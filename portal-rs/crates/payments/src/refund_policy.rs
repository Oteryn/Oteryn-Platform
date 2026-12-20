//! Exact-lot eligibility, durable dispatch and settlement for voluntary refunds.
use crate::{
    Amount, Error,
    coin::CoinSettings,
    coin_store::audit_order,
    stripe::{RefundOutcome, RefundReadback, StripeProvider},
};
use oteryn_db::outbox::{self, Job};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Transaction};

use uuid::Uuid;

mod operator;
pub(crate) use operator::UNPAID_CODE;
pub use operator::{ExpiredRefund, validate_evidence_reference};

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("purchase refunds are disabled")]
    Disabled,
    #[error("browser session expired or was revoked")]
    SessionExpired,
    #[error("refund coin amount must be positive")]
    InvalidAmount,
    #[error("purchase is unavailable for refund")]
    UnavailablePurchase,
    #[error("refund exceeds the unspent coins from this purchase ({available} available)")]
    ExceedsUnspent { available: i64 },
    #[error("a refund has already been requested for this purchase")]
    AlreadyRequested,
    #[error("the refund is below one currency minor unit")]
    BelowMinorUnit,
    #[error("could not verify purchase coin allocations")]
    Unavailable,
}

impl From<sqlx::Error> for Refusal {
    fn from(_: sqlx::Error) -> Self {
        Self::Unavailable
    }
}

/// Validate under the wallet lock. The caller must authorize the actor and
/// retain the transaction through an exact-lot debit or reservation. A signed
/// provider reversal follows its own recovery rules.
pub async fn check_in(
    db: &mut PgConnection,
    payer: Uuid,
    purchase: Uuid,
    coins: i64,
) -> Result<(), Refusal> {
    if coins <= 0 {
        return Err(Refusal::InvalidAmount);
    }
    let intent: Uuid = sqlx::query_scalar(
        "SELECT payment_intent_id FROM coin_purchase_orders
         WHERE id=$1 AND payer_account_id=$2 AND state='paid' AND NOT review_required
         FOR UPDATE",
    )
    .bind(purchase)
    .bind(payer)
    .fetch_optional(&mut *db)
    .await
    .map_err(|_| Refusal::Unavailable)?
    .ok_or(Refusal::UnavailablePurchase)?;

    let available = oteryn_wallet::unspent_purchase_coins_in(db, payer, purchase, intent)
        .await
        .map_err(|_| Refusal::Unavailable)?;
    if coins > available {
        return Err(Refusal::ExceedsUnspent { available });
    }
    Ok(())
}

pub(crate) fn booking_enabled(lookup: impl Fn(&str) -> Option<String>) -> bool {
    lookup("OTERYN_PAYMENTS_ENABLED").as_deref() == Some("true")
        && lookup("OTERYN_REFUNDS_ENABLED").as_deref() == Some("true")
}

pub const JOB_KIND: &str = "payments.coin_refund";
pub(crate) const DELIVERY_ATTEMPTS: i32 = 10;
pub(crate) const CAPTURE_RECONCILED: &str = "coin_purchase.refund_capture_reconciled";
pub const RECOVERY_JOB: &str = "payments.coin_refund_recovery";
const PAYOUT_VERIFIED: &str = "coin_purchase.refund_payout_verified";
pub(crate) const QUEUED_CODE: &str = "COIN_ORDER_REFUND_QUEUED";
pub(crate) const REFUSED_CODE: &str = "COIN_ORDER_REFUND_REFUSED";
pub(crate) const PARTIAL_CODE: &str = "COIN_ORDER_PARTIALLY_REFUNDED";
/// Payer-facing projection of a queued refund whose delivery is exhausted.
pub(crate) const EXHAUSTED_CODE: &str = "COIN_ORDER_REFUND_EXHAUSTED";

// Settlement replaces the queued code in the same transaction as the payout
// disposition, so the outbox supplies the current delivery state of a queued
// refund, including for orders booked before this projection.
macro_rules! refund_delivery_exhausted {
    ($order:literal) => {
        concat!(
            $order,
            ".code='COIN_ORDER_REFUND_QUEUED' AND EXISTS (
            SELECT FROM outbox j WHERE j.kind='payments.coin_refund'
                AND j.idempotency_key=",
            $order,
            ".id::text
                AND j.payload->>'order'=",
            $order,
            ".id::text
                AND j.payload->>'intent'=",
            $order,
            ".payment_intent_id::text
                AND (j.state='dead' OR (j.state='running' AND j.attempts>=j.max_attempts
                                       AND j.leased_until<=statement_timestamp()))
        )"
        )
    };
}
pub(crate) use refund_delivery_exhausted;

#[derive(Clone, Debug)]
pub struct Dispatch {
    pool: PgPool,
    environment: String,
    stripe: Option<StripeProvider>,
    post_enabled: bool,
}

/// A deferred delivery waits for a verified merchant key without spending an attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    Complete,
    Deferred,
}

const DISPUTE_PAYOUT_EVIDENCE: &str = "coin_purchase.dispute_refund_readback";

/// Whether `prepare_in` asks the provider which merchant owns the key.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MerchantCheck {
    Skip,
    Verify,
}

enum StripePosting {
    Retry,
    FirstAttempt,
}

#[derive(Debug)]
struct Recovery {
    dispatch: Dispatch,
    allow_initial_post: bool,
}

#[derive(Debug, sqlx::FromRow)]
struct Purchase {
    id: Uuid,
    payer_account_id: Uuid,
    coins: i64,
    minor_units: i64,
    currency: String,
    state: String,
    review_required: bool,
    receipt_id: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Refund {
    pub request_id: Uuid,
    pub intent: Uuid,
    pub order: Uuid,
    pub coins: i64,
    pub amount: Amount,
}

impl Refund {
    fn from_payload(payload: &str) -> Result<Self, Error> {
        if payload.len() > 1024 {
            return Err(Error::InvalidInput);
        }
        serde_json::from_str(payload).map_err(|_| Error::InvalidInput)
    }
}

impl Dispatch {
    pub(crate) fn for_checkout(
        pool: PgPool,
        environment: String,
        stripe: Option<StripeProvider>,
    ) -> Self {
        Self {
            pool,
            environment,
            stripe,
            post_enabled: true,
        }
    }

    pub fn configured(pool: PgPool, lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        if !booking_enabled(&lookup) {
            return None;
        }
        Self::configured_delivery(pool, lookup)
    }

    pub fn configured_delivery(
        pool: PgPool,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Option<Self> {
        if lookup("OTERYN_REFUNDS_ENABLED").as_deref() != Some("true") {
            return None;
        }
        let sandbox = CoinSettings::from_lookup(&lookup);
        if sandbox.enabled {
            return Some(Self::for_checkout(pool, sandbox.environment, None));
        }
        Self::configured_stripe(pool, lookup)
    }

    pub fn claim_scope(&self) -> outbox::CoinRefundScope {
        outbox::CoinRefundScope {
            environment: self.environment.clone(),
            merchant: self
                .stripe
                .as_ref()
                .and_then(StripeProvider::merchant)
                .map(str::to_owned),
        }
    }

    /// Stripe readback for existing obligations remains available when new
    /// voluntary refunds are disabled.
    pub fn configured_recovery(
        pool: PgPool,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Option<impl outbox::Cleanup> {
        let allow_initial_post = lookup("OTERYN_REFUNDS_ENABLED").as_deref() == Some("true");
        let sandbox = CoinSettings::from_lookup(&lookup);
        let dispatch = if sandbox.enabled {
            Self::for_checkout(pool, sandbox.environment, None)
        } else {
            Self::configured_stripe(pool, lookup)?
        };
        Some(dispatch.recovery(allow_initial_post))
    }

    pub(crate) fn recovery(self, allow_initial_post: bool) -> impl outbox::Cleanup {
        Recovery {
            dispatch: self,
            allow_initial_post,
        }
    }

    fn configured_stripe(pool: PgPool, lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let post_enabled = lookup("OTERYN_REFUNDS_ENABLED").as_deref() == Some("true");
        let (settings, stripe) = StripeProvider::configured_settlement(pool.clone(), lookup)?;
        Some(Self {
            pool,
            environment: settings.environment,
            stripe: Some(stripe),
            post_enabled,
        })
    }

    pub(crate) async fn bound_orders<'e>(
        &self,
        db: impl sqlx::PgExecutor<'e>,
        orders: &[Uuid],
    ) -> Result<Vec<Uuid>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT o.id FROM coin_purchase_orders o
             JOIN payment_intents i ON i.id=o.payment_intent_id AND i.account_id=o.payer_account_id
             WHERE o.id=ANY($1) AND o.environment=$2 AND i.provider=$3
               AND i.amount=o.minor_units AND i.currency=o.currency
               AND ($3='test' OR EXISTS (
                   SELECT FROM stripe_checkouts s
                   WHERE s.order_id=o.id AND s.captured_at IS NOT NULL AND i.provider_reference=s.session_id
                     AND ($4::text IS NULL OR EXISTS (
                         SELECT FROM stripe_capture_evidence c JOIN stripe_checkout_requests q USING(order_id)
                         WHERE c.order_id=o.id AND c.environment=o.environment AND c.merchant=$4
                           AND q.environment=c.environment AND q.merchant=c.merchant AND q.request_key=i.id
                           AND c.payment_intent=s.payment_intent AND c.minor_units=i.amount AND c.currency=i.currency
                     ))
               ))",
        )
        .bind(orders)
        .bind(&self.environment)
        .bind(self.provider_name())
        .bind(self.stripe.as_ref().and_then(StripeProvider::merchant))
        .fetch_all(db)
        .await
    }

    fn provider_name(&self) -> &'static str {
        if self.stripe.is_some() {
            crate::stripe::NAME
        } else {
            "test"
        }
    }

    /// Keep booked refunds for other provider environments off this worker.
    /// Use the order key and its stored intent, including for older jobs.
    /// Orphaned or malformed jobs still go through normal delivery validation.
    pub fn restrict_claim(&self, query: &mut QueryBuilder<Postgres>) {
        self.claim_scope().restrict_claim(query);
        query
            .push(" AND (outbox.kind <> ")
            .push_bind(JOB_KIND)
            .push(
                " OR NOT EXISTS (
                    SELECT FROM coin_purchase_orders o
                    JOIN payment_intents i ON i.id=o.payment_intent_id
                    WHERE o.id=CASE WHEN pg_input_is_valid(outbox.idempotency_key,'uuid')
                                    THEN outbox.idempotency_key::uuid END
                      AND (i.provider <> ",
            )
            .push_bind(self.provider_name())
            .push(" OR o.environment <> ")
            .push_bind(&self.environment)
            .push(")))");
    }

    /// Staff authorization and four-eyes approval belong to Commerce. A
    /// preview renders a page while holding row locks, so it never calls the
    /// provider; the booking in `queue_in` verifies the merchant.
    pub async fn preview_in(
        &self,
        tx: &mut PgConnection,
        intent: Uuid,
        coins: Option<i64>,
    ) -> Result<Refund, Refusal> {
        self.prepare_in(tx, intent, Uuid::nil(), coins, None, MerchantCheck::Skip)
            .await
    }

    /// A checkout caller supplies the authenticated payer. Commerce supplies
    /// the author of the approved operation for the audit row.
    pub async fn queue_in(
        &self,
        tx: &mut PgConnection,
        intent: Uuid,
        request_id: Uuid,
        coins: Option<i64>,
        actor: Uuid,
        payer: Option<Uuid>,
    ) -> Result<Refund, Refusal> {
        if request_id.get_version_num() != 7 {
            return Err(Refusal::InvalidAmount);
        }
        let refund = self
            .prepare_in(tx, intent, request_id, coins, payer, MerchantCheck::Verify)
            .await?;
        // Serialize request IDs across both booking tables. The purchase lock
        // alone cannot exclude a concurrent booking on a different purchase.
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended('coin-refund:' || $1::uuid::text, 0))",
        )
        .bind(request_id)
        .execute(&mut *tx)
        .await?;
        let pre_credit = refund.coins == 0;
        let conflicts: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT FROM stripe_pre_credit_refunds
                 WHERE request_id=$1 AND (order_id<>$2 OR NOT $3)
             ) OR EXISTS (
                 SELECT FROM wallet_operations WHERE id=$1 AND reason='coin-purchase-refund'
                   AND (reference_id IS DISTINCT FROM $2 OR $3)
             )",
        )
        .bind(request_id)
        .bind(refund.order)
        .bind(pre_credit)
        .fetch_one(&mut *tx)
        .await?;
        if conflicts {
            return Err(Refusal::AlreadyRequested);
        }
        if booked_in(tx, refund.order).await?.is_some() {
            return Ok(refund);
        }
        if pre_credit {
            let inserted = sqlx::query(
                "INSERT INTO stripe_pre_credit_refunds(order_id,request_id) VALUES($1,$2)
                 ON CONFLICT (order_id) DO NOTHING",
            )
            .bind(refund.order)
            .bind(request_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if inserted == 0 {
                return Ok(refund);
            }
        } else {
            // Claims and recovery require the active job to use the locked order's ID.
            // Retire only a completed pre-credit refusal. A worker may still be
            // acknowledging it, in which case the payer can retry without a debit.
            let existing: Option<(Uuid, Option<Uuid>)> = sqlx::query_as(
                "SELECT j.id, p.request_id FROM outbox j
                 LEFT JOIN stripe_pre_credit_refunds p ON p.order_id=$1 AND p.outcome='refused'
                   AND j.state='done' AND j.payload->>'request_id'=p.request_id::text
                   AND j.payload->>'order'=p.order_id::text AND j.payload->>'coins'='0'
                 WHERE j.kind=$2 AND j.idempotency_key=$1::uuid::text FOR UPDATE OF j",
            )
            .bind(refund.order)
            .bind(JOB_KIND)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some((job, prior)) = existing {
                let prior = prior
                    .filter(|id| *id != request_id)
                    .ok_or(Refusal::Unavailable)?;
                sqlx::query("UPDATE outbox SET idempotency_key=$2 WHERE id=$1")
                    .bind(job)
                    .bind(format!("pre-credit:{prior}"))
                    .execute(&mut *tx)
                    .await?;
            }
            let account = sqlx::query_scalar("SELECT account_id FROM payment_intents WHERE id=$1")
                .bind(intent)
                .fetch_one(&mut *tx)
                .await?;
            oteryn_wallet::debit_purchase_refund_in(
                tx,
                request_id,
                account,
                refund.order,
                intent,
                refund.coins,
            )
            .await
            .map_err(|_| Refusal::Unavailable)?;
        }
        let payload = serde_json::to_string(&refund).map_err(|_| Refusal::Unavailable)?;
        outbox::enqueue_on(
            tx,
            JOB_KIND,
            &payload,
            &refund.order.to_string(),
            outbox::OffsetDateTime::now_utc(),
            DELIVERY_ATTEMPTS,
        )
        .await?;
        sqlx::query("UPDATE coin_purchase_orders SET code=$2,revision=revision+1,updated_at=now() WHERE id=$1")
            .bind(refund.order).bind(QUEUED_CODE).execute(&mut *tx).await?;
        audit_order(
            tx,
            Some(actor),
            "coin_purchase.refund_queued",
            &refund.order.to_string(),
            request_id,
            Value::Null,
            json!({"coins":refund.coins,"amount":refund.amount,"stripe_refund_tagged":self.stripe.is_some()}),
        )
        .await?;
        Ok(refund)
    }

    async fn prepare_in(
        &self,
        tx: &mut PgConnection,
        intent: Uuid,
        request_id: Uuid,
        coins: Option<i64>,
        payer: Option<Uuid>,
        merchant_check: MerchantCheck,
    ) -> Result<Refund, Refusal> {
        let (state, account, captured_minor, captured_currency): (String, Uuid, i64, String) =
            sqlx::query_as(
                "SELECT state,account_id,amount,currency FROM payment_intents
             WHERE id=$1 AND provider=$2 AND ($3::uuid IS NULL OR account_id=$3) FOR UPDATE",
            )
            .bind(intent)
            .bind(self.provider_name())
            .bind(payer)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Refusal::UnavailablePurchase)?;
        let purchase: Purchase = sqlx::query_as(
            "SELECT id,payer_account_id,coins,minor_units,currency,state,review_required,receipt_id
             FROM coin_purchase_orders WHERE payment_intent_id=$1 AND environment=$2 FOR UPDATE",
        )
        .bind(intent)
        .bind(&self.environment)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Refusal::UnavailablePurchase)?;
        if purchase.payer_account_id != account
            || purchase.minor_units != captured_minor
            || purchase.currency != captured_currency
        {
            return Err(Refusal::UnavailablePurchase);
        }
        let pre_credit_request: Option<Uuid> = sqlx::query_scalar(
            "SELECT request_id FROM stripe_pre_credit_refunds WHERE order_id=$1",
        )
        .bind(purchase.id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(merchant) = self.stripe.as_ref().and_then(StripeProvider::merchant)
            && payer.is_none()
            && coins.is_none()
            && (pre_credit_request == Some(request_id)
                || (pre_credit_request.is_none()
                    && state == "succeeded"
                    && verified_pre_credit(tx, &purchase, merchant).await?))
        {
            if pre_credit_request.is_none() && merchant_check == MerchantCheck::Verify {
                self.verify_booking_merchant().await?;
            }
            return Ok(Refund {
                request_id,
                intent,
                order: purchase.id,
                coins: 0,
                amount: Amount {
                    minor_units: purchase.minor_units,
                    currency: purchase.currency,
                },
            });
        }
        let coins = coins.unwrap_or(purchase.coins);
        if coins <= 0 {
            return Err(Refusal::InvalidAmount);
        }
        let booked = match booked_in(tx, purchase.id).await? {
            Some(binding) if binding == (request_id, coins) => true,
            Some(_) => return Err(Refusal::AlreadyRequested),
            None => {
                if state != "succeeded" || purchase.state != "paid" || purchase.review_required {
                    return Err(Refusal::UnavailablePurchase);
                }
                check_in(tx, purchase.payer_account_id, purchase.id, coins).await?;
                if let Some(merchant) = self.stripe.as_ref().and_then(StripeProvider::merchant)
                    && capture_dispute_blocks_refund(tx, &purchase, merchant, false).await?
                {
                    return Err(Refusal::UnavailablePurchase);
                }
                if merchant_check == MerchantCheck::Verify {
                    self.verify_booking_merchant().await?;
                }
                false
            }
        };
        let minor_units = if booked {
            booked_amount_in(tx, purchase.id, request_id, coins)
                .await?
                .ok_or(Refusal::UnavailablePurchase)?
        } else {
            let (_, _, covered) =
                crate::coin_store::capture_principal_in(tx, purchase.id, purchase.minor_units)
                    .await
                    .map_err(|_| Refusal::Unavailable)?;
            refund_price(purchase.coins, purchase.minor_units, coins, covered)?
        };
        if minor_units <= 0 {
            return Err(Refusal::BelowMinorUnit);
        }
        Ok(Refund {
            request_id,
            intent,
            order: purchase.id,
            coins,
            amount: Amount {
                minor_units,
                currency: purchase.currency,
            },
        })
    }

    pub async fn deliver(&self, job: &Job) -> Result<(), Error> {
        match self.deliver_job(job).await? {
            Delivery::Complete => Ok(()),
            Delivery::Deferred => Err(Error::Unavailable),
        }
    }

    /// Defer delivery while the configured key cannot be verified for the
    /// configured merchant, before any attempt is recorded or posted.
    pub async fn deliver_job(&self, job: &Job) -> Result<Delivery, Error> {
        if job.kind != JOB_KIND {
            return Err(Error::InvalidInput);
        }
        let refund = Refund::from_payload(&job.payload)?;
        if let Some(stripe) = &self.stripe
            && stripe.verify_refund_merchant().await.is_err()
        {
            return Ok(Delivery::Deferred);
        }
        self.deliver_refund(&refund, StripePosting::Retry).await?;
        Ok(Delivery::Complete)
    }

    /// Bound orders are offered for refund only while the configured key
    /// belongs to the configured merchant.
    pub(crate) async fn offerable_orders(&self, orders: &[Uuid]) -> Result<Vec<Uuid>, sqlx::Error> {
        if orders.is_empty() {
            return Ok(Vec::new());
        }
        let bound = self.bound_orders(&self.pool, orders).await?;
        if bound.is_empty() {
            return Ok(bound);
        }
        if let Some(stripe) = &self.stripe
            && stripe.verify_refund_merchant().await.is_err()
        {
            return Ok(Vec::new());
        }
        Ok(bound)
    }

    async fn verify_booking_merchant(&self) -> Result<(), Refusal> {
        if let Some(stripe) = &self.stripe {
            stripe
                .verify_refund_merchant()
                .await
                .map_err(|error| match error {
                    Error::InvalidInput => Refusal::UnavailablePurchase,
                    _ => Refusal::Unavailable,
                })?;
        }
        Ok(())
    }

    async fn deliver_refund(&self, refund: &Refund, posting: StripePosting) -> Result<(), Error> {
        let mut history_checked = false;
        let (send, may_post, tagged, post_before) = loop {
            let attempted_at = std::time::Instant::now();
            let mut tx = self.pool.begin().await?;
            oteryn_db::mutation_budget(&mut tx).await?;
            let purchase = lock_delivery_in(
                &mut tx,
                refund,
                &self.environment,
                Some(self.provider_name()),
            )
            .await?;
            let capture = match &self.stripe {
                Some(stripe) if stripe.merchant().is_some() => {
                    Some(self.bound_capture(&mut tx, stripe, refund).await?)
                }
                _ => None,
            };
            if payout_in(&mut tx, refund.order, refund.request_id)
                .await?
                .is_some()
            {
                return Ok(());
            }
            let merchant = self.stripe.as_ref().and_then(StripeProvider::merchant);
            let send = self.post_enabled
                && if refund.coins == 0 {
                    verified_pre_credit(&mut tx, &purchase, merchant.ok_or(Error::Disabled)?)
                        .await?
                } else {
                    let dispute_open = if let Some(merchant) = merchant {
                        capture_dispute_blocks_refund(&mut tx, &purchase, merchant, false).await?
                    } else {
                        false
                    };
                    !dispute_open && purchase.state == "paid" && !purchase.review_required
                };
            let mut tagged = true;
            let mut may_post = send;
            let mut post_before = None;
            if let Some(stripe) = &self.stripe {
                if may_post && merchant.is_some() {
                    may_post = !stripe
                        .pending_dispute_loss_in(&mut tx, refund.order)
                        .await?
                        .is_some_and(|loss| loss.full_debit);
                }
                // Preserve the exact POST for attempts created before tagging was
                // introduced. An expired key authorizes only provider reads.
                let attempted = provider_attempt_in(&mut tx, refund).await?;
                match attempted {
                    Some((remaining_ms, recorded_tag)) => {
                        post_before = u64::try_from(remaining_ms)
                            .ok()
                            .filter(|ms| *ms > 0)
                            .and_then(|ms| {
                                attempted_at.checked_add(std::time::Duration::from_millis(ms))
                            });
                        may_post &=
                            post_before.is_some() && matches!(posting, StripePosting::Retry);
                        if may_post {
                            let read_only: bool = sqlx::query_scalar(
                                "SELECT EXISTS (SELECT FROM audit_log
                                 WHERE request_id=$1 AND target=$2 AND action=$3
                                   AND after->>'read_only'='true')",
                            )
                            .bind(refund.request_id)
                            .bind(refund.order.to_string())
                            .bind(CAPTURE_RECONCILED)
                            .fetch_one(&mut *tx)
                            .await?;
                            may_post = !read_only;
                        }
                        tagged = recorded_tag;
                    }
                    None if may_post => {
                        // The booking can outlive a restored database's attempt marker.
                        // Read all provider refunds before starting a fresh POST clock.
                        if let Some(capture) = capture.filter(|_| !history_checked) {
                            let booking_tagged = booking_uses_tag(&mut tx, refund).await?;
                            tx.commit().await?;
                            let (refunded, outcome) = stripe
                                .read_refund(&capture, refund, booking_tagged, None)
                                .await?;
                            if let Some(outcome) = outcome {
                                return self
                                    .settle_stripe_readback(
                                        stripe, capture, refund, refunded, outcome,
                                    )
                                    .await;
                            }
                            history_checked = true;
                            continue;
                        }
                        audit_order(
                            &mut tx,
                            None,
                            "coin_purchase.refund_attempted",
                            &refund.order.to_string(),
                            refund.request_id,
                            Value::Null,
                            json!({"tagged": tagged}),
                        )
                        .await?;
                    }
                    None => tagged = booking_uses_tag(&mut tx, refund).await?,
                }
            }
            tx.commit().await?;

            break (send, may_post, tagged, post_before);
        };

        let outcome = match &self.stripe {
            Some(stripe) if may_post => {
                match stripe
                    .refund_outcome(
                        refund.intent,
                        &refund.amount,
                        Some(refund.request_id),
                        tagged,
                        post_before,
                    )
                    .await
                {
                    Ok(RefundOutcome::Paid(reference)) if stripe.merchant().is_some() => {
                        if !self.record_verified_payout(refund, &reference).await? {
                            return Ok(());
                        }
                        RefundOutcome::Paid(reference)
                    }
                    Ok(outcome) => outcome,
                    Err(error) => {
                        return self
                            .recover_stripe(
                                stripe,
                                refund,
                                tagged,
                                matches!(error, Error::StripeChargeDisputed),
                            )
                            .await;
                    }
                }
            }
            Some(stripe) => return self.recover_stripe(stripe, refund, tagged, false).await,
            None if send => RefundOutcome::Paid(crate::TestProvider::refund_reference(
                refund.intent,
                &refund.amount,
            )?),
            None => return Err(Error::IllegalTransition),
        };
        self.finish(refund, outcome).await
    }

    /// Commit the payout ID returned by the authenticated POST before
    /// settlement, so a later readback can attribute it by ID even if the
    /// refund's metadata changes. Returns false when the booking is settled.
    async fn record_verified_payout(
        &self,
        refund: &Refund,
        reference: &str,
    ) -> Result<bool, Error> {
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        lock_delivery_in(
            &mut tx,
            refund,
            &self.environment,
            Some(self.provider_name()),
        )
        .await?;
        if payout_in(&mut tx, refund.order, refund.request_id)
            .await?
            .is_some()
        {
            return Ok(false);
        }
        match verified_payout_in(&mut tx, refund.order, refund.request_id).await? {
            Some(existing) if existing != reference => return Err(Error::Unavailable),
            Some(_) => (),
            None => {
                audit_order(
                    &mut tx,
                    None,
                    PAYOUT_VERIFIED,
                    &refund.order.to_string(),
                    refund.request_id,
                    Value::Null,
                    json!({"provider_reference": reference}),
                )
                .await?;
            }
        }
        tx.commit().await?;
        Ok(true)
    }

    async fn recover_stripe(
        &self,
        stripe: &StripeProvider,
        refund: &Refund,
        tagged: bool,
        disputed_refusal: bool,
    ) -> Result<(), Error> {
        let mut db = self.pool.acquire().await?;
        let capture = self.bound_capture(&mut db, stripe, refund).await?;
        drop(db);
        let loss = stripe.pending_dispute_loss(refund.order).await?;
        let no_payout = match &loss {
            Some(loss) if loss.full_debit => Some(RefundOutcome::Superseded(loss.event_id.clone())),
            _ if disputed_refusal => Some(RefundOutcome::Refused("stripe:charge_disputed".into())),
            _ => None,
        };
        let (refunded, outcome) = stripe
            .read_refund(&capture, refund, tagged, no_payout.as_ref())
            .await?;
        if let (Some(loss), Some(outcome)) = (&loss, &outcome)
            && refunded == 0
            && !matches!(outcome, RefundOutcome::Paid(_))
        {
            stripe
                .apply_dispute_refund_readback(&loss.event_id, refund, outcome.clone())
                .await?;
            let mut connection = self.pool.acquire().await?;
            return if payout_in(&mut connection, refund.order, refund.request_id)
                .await?
                .is_some()
            {
                Ok(())
            } else {
                Err(Error::Unavailable)
            };
        }
        let outcome = outcome.ok_or(Error::Unavailable)?;
        self.settle_stripe_readback(stripe, capture, refund, refunded, outcome)
            .await
    }

    async fn bound_capture(
        &self,
        db: &mut PgConnection,
        stripe: &StripeProvider,
        refund: &Refund,
    ) -> Result<RefundReadback, Error> {
        sqlx::query_as(
            "SELECT c.capture_id,c.payment_intent,c.minor_units AS principal
             FROM stripe_capture_evidence c
             JOIN stripe_checkouts s USING(order_id)
             JOIN coin_purchase_orders o ON o.id=c.order_id
             JOIN payment_intents i ON i.id=o.payment_intent_id
             WHERE c.order_id=$1 AND i.id=$2 AND i.provider='stripe'
               AND i.provider_reference=s.session_id AND c.payment_intent=s.payment_intent
               AND c.environment=$3 AND o.environment=$3 AND c.merchant=$4
               AND i.account_id=o.payer_account_id AND i.currency=c.currency AND i.amount=c.minor_units
               AND s.captured_at IS NOT NULL",
        )
        .bind(refund.order)
        .bind(refund.intent)
        .bind(&self.environment)
        .bind(stripe.merchant())
        .fetch_optional(db)
        .await?
        .ok_or(Error::Unavailable)
    }

    async fn settle_stripe_readback(
        &self,
        stripe: &StripeProvider,
        capture: RefundReadback,
        refund: &Refund,
        refunded: i64,
        outcome: RefundOutcome,
    ) -> Result<(), Error> {
        let payout_minor = if matches!(outcome, RefundOutcome::Paid(_)) {
            refund.amount.minor_units
        } else {
            0
        };
        // Readback includes every successful refund on the capture. Settle the
        // booking through the reversal journal when it also proves another loss.
        if refunded == capture.principal || refunded > payout_minor {
            stripe
                .apply_refund_readback(capture, refunded, refund, outcome.clone())
                .await?;
            // A replay may have been acknowledged after another delivery
            // settled the order. The booking still needs a durable disposition.
            if refund.coins == 0 {
                return self.finish(refund, outcome).await;
            }
            let mut connection = self.pool.acquire().await?;
            if payout_in(&mut connection, refund.order, refund.request_id)
                .await?
                .is_none()
            {
                return Err(Error::Unavailable);
            }
            return Ok(());
        }
        self.finish(refund, outcome).await
    }

    async fn finish(&self, refund: &Refund, outcome: RefundOutcome) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let purchase = lock_delivery_in(
            &mut tx,
            refund,
            &self.environment,
            Some(self.provider_name()),
        )
        .await?;
        if payout_in(&mut tx, refund.order, refund.request_id)
            .await?
            .is_none()
        {
            if refund.coins == 0 {
                settle_pre_credit_in(&mut tx, &purchase, refund, outcome).await?;
            } else {
                settle_in(&mut tx, &purchase, refund, outcome).await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }
}

pub(crate) fn proportional_amount(
    total_coins: i64,
    total_minor: i64,
    coins: i64,
) -> Result<i64, Refusal> {
    i64::try_from(i128::from(total_minor) * i128::from(coins) / i128::from(total_coins))
        .map_err(|_| Refusal::InvalidAmount)
}

fn refund_price(
    total_coins: i64,
    principal: i64,
    coins: i64,
    covered: i64,
) -> Result<i64, Refusal> {
    let remaining_minor = principal - covered;
    let remaining_coins = total_coins - proportional_amount(principal, total_coins, covered)?;
    if !(1..=remaining_coins).contains(&coins) {
        return Err(Refusal::InvalidAmount);
    }
    if coins == remaining_coins {
        Ok(remaining_minor)
    } else {
        proportional_amount(total_coins, principal, coins)
    }
}

async fn booked_amount_in(
    tx: &mut PgConnection,
    order: Uuid,
    request: Uuid,
    coins: i64,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT (after->'amount'->>'minor_units')::bigint FROM audit_log
         WHERE target=$1 AND request_id=$2 AND action='coin_purchase.refund_queued'
           AND (after->>'coins')::bigint=$3",
    )
    .bind(order.to_string())
    .bind(request)
    .bind(coins)
    .fetch_optional(tx)
    .await
}

async fn provider_attempt_in(
    tx: &mut PgConnection,
    refund: &Refund,
) -> Result<Option<(i64, bool)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT floor(extract(epoch FROM
                    (created_at + interval '23 hours' - clock_timestamp())) * 1000)::bigint,
                COALESCE((after->>'tagged')::bool,false)
         FROM audit_log WHERE request_id=$1 AND target=$2
           AND action='coin_purchase.refund_attempted'",
    )
    .bind(refund.request_id)
    .bind(refund.order.to_string())
    .fetch_optional(tx)
    .await
}

async fn booking_uses_tag(tx: &mut PgConnection, refund: &Refund) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COALESCE((after->>'stripe_refund_tagged')::bool,false) FROM audit_log
         WHERE request_id=$1 AND target=$2 AND action='coin_purchase.refund_queued'",
    )
    .bind(refund.request_id)
    .bind(refund.order.to_string())
    .fetch_one(tx)
    .await
}

async fn lock_delivery_in(
    tx: &mut PgConnection,
    refund: &Refund,
    environment: &str,
    provider: Option<&str>,
) -> Result<Purchase, Error> {
    let intent: Uuid = sqlx::query_scalar(
        "SELECT id FROM payment_intents WHERE id=$1 AND ($2::text IS NULL OR provider=$2) FOR UPDATE",
    )
    .bind(refund.intent)
    .bind(provider)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::InvalidInput)?;
    let purchase: Purchase = sqlx::query_as(
        "SELECT id,payer_account_id,coins,minor_units,currency,state,review_required,receipt_id
         FROM coin_purchase_orders WHERE id=$1 AND payment_intent_id=$2 AND environment=$3 FOR UPDATE",
    ).bind(refund.order).bind(intent).bind(environment).fetch_optional(&mut *tx).await?.ok_or(Error::InvalidInput)?;
    let expected_minor = if refund.coins == 0 {
        let booked: Option<Uuid> = sqlx::query_scalar(
            "SELECT request_id FROM stripe_pre_credit_refunds WHERE order_id=$1",
        )
        .bind(purchase.id)
        .fetch_optional(&mut *tx)
        .await?;
        if booked != Some(refund.request_id) {
            return Err(Error::InvalidInput);
        }
        purchase.minor_units
    } else {
        if booked_in(tx, purchase.id).await? != Some((refund.request_id, refund.coins)) {
            return Err(Error::InvalidInput);
        }
        booked_amount_in(tx, purchase.id, refund.request_id, refund.coins)
            .await?
            .ok_or(Error::InvalidInput)?
    };
    if refund.amount.currency != purchase.currency || expected_minor != refund.amount.minor_units {
        return Err(Error::InvalidInput);
    }
    Ok(purchase)
}

/// Confirm that the original booking still holds its exact reserved Wallet debit.
pub(crate) async fn verify_booked_debit_in(
    tx: &mut PgConnection,
    refund: &Refund,
    environment: &str,
) -> Result<bool, Error> {
    if refund.coins <= 0 || refund.request_id.get_version_num() != 7 {
        return Ok(false);
    }
    refund.amount.validate()?;
    let purchase = lock_delivery_in(tx, refund, environment, Some("stripe")).await?;
    if payout_in(tx, refund.order, refund.request_id)
        .await?
        .is_some()
    {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT FROM wallet_incoming_capacity c
             JOIN wallet_operations w ON w.id=c.id AND w.account_id=c.account_id
             JOIN wallet_purchase_lots l ON l.purchase_id=$4 AND l.account_id=c.account_id
             WHERE c.id=$1 AND c.account_id=$2 AND c.amount=$3 AND w.amount=-c.amount
               AND w.kind='adjustment' AND w.reference_id=$4 AND w.reason='coin-purchase-refund'
               AND l.credit_operation_id=$5
         )",
    )
    .bind(refund.request_id)
    .bind(purchase.payer_account_id)
    .bind(refund.coins)
    .bind(refund.order)
    .bind(refund.intent)
    .fetch_one(tx)
    .await?)
}

/// The payer Wallet lock precedes the financial evidence fence, as in intake.
async fn capture_dispute_blocks_refund(
    tx: &mut PgConnection,
    purchase: &Purchase,
    merchant: &str,
    pre_credit: bool,
) -> Result<bool, sqlx::Error> {
    sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
        .bind(purchase.payer_account_id)
        .execute(&mut *tx)
        .await?;
    let capture: Option<(String, String, String, String, i64)> = sqlx::query_as(
        "SELECT payment_intent,capture_id,environment,currency,minor_units
         FROM stripe_capture_evidence WHERE order_id=$1 AND merchant=$2",
    )
    .bind(purchase.id)
    .bind(merchant)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((intent, capture, environment, currency, principal)) = capture else {
        return Ok(true);
    };
    crate::stripe::lock_financial_evidence(tx, &intent).await?;
    // Before credit, every capture's latest dispute revision counts, and an
    // open capture reversal counts as open until a later revision closes it.
    // An unapplied dispute event counts while it is pending or set aside for review.
    sqlx::query_scalar(
        "WITH revisions AS (
             SELECT dispute_id,capture_id,status,provider_time,event_id
             FROM stripe_dispute_revisions
             WHERE order_id=$1 AND environment=$3 AND merchant=$4 AND (capture_id=$2 OR $8)
             UNION ALL
             SELECT dispute_id,$2,'open','-infinity'::timestamptz,event_id
             FROM coin_capture_reversals WHERE order_id=$1 AND phase='open' AND $8
             UNION ALL
             SELECT d->>'id',d->>'capture',d->>'status',
                    to_timestamp((d->>'timestamp')::double precision),e.event_id
             FROM stripe_verified_events e
             CROSS JOIN LATERAL (SELECT e.effect->'action'->'Dispute' AS d) effect
             WHERE e.environment=$3 AND e.merchant=$4 AND e.outcome IN ('pending','review')
               AND e.effect->>'payment_intent'=$5 AND d->>'capture'=$2
               AND (d->>'status' IN ('open','inquiry') OR ($8 AND d->>'status'='lost'))
               AND e.effect->'amount'->>'currency'=$6
               AND (e.effect->'amount'->>'minor_units')::bigint BETWEEN 1 AND $7
         ), latest AS (
             SELECT DISTINCT ON (dispute_id,capture_id) status FROM revisions
             ORDER BY dispute_id,capture_id,provider_time DESC,
                      (status IN ('won','lost','withdrawn','prevented')) DESC,event_id
         )
         SELECT EXISTS (SELECT FROM latest
                        WHERE status IN ('open','inquiry') OR ($8 AND status='lost'))",
    )
    .bind(purchase.id)
    .bind(capture)
    .bind(environment)
    .bind(merchant)
    .bind(intent)
    .bind(currency)
    .bind(principal)
    .bind(pre_credit)
    .fetch_one(tx)
    .await
}

async fn verified_pre_credit(
    tx: &mut PgConnection,
    purchase: &Purchase,
    merchant: &str,
) -> Result<bool, sqlx::Error> {
    let verified: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT FROM coin_purchase_orders o JOIN payment_intents i ON i.id=o.payment_intent_id
             JOIN stripe_checkouts s ON s.order_id=o.id
             JOIN stripe_capture_evidence c ON c.order_id=o.id
             WHERE o.id=$1 AND o.state='processing' AND o.review_required AND o.receipt_id IS NULL
               AND i.provider='stripe' AND i.state='succeeded' AND i.account_id=o.payer_account_id
               AND i.amount=o.minor_units AND i.currency=o.currency
               AND s.session_id=i.provider_reference AND s.payment_intent=c.payment_intent
               AND c.environment=o.environment AND c.merchant=$2
               AND c.minor_units=i.amount AND c.currency=i.currency
               AND EXISTS (SELECT FROM payment_events e
                           WHERE e.intent_id=i.id AND e.provider='stripe' AND e.state='succeeded')
               AND NOT EXISTS (SELECT FROM invoices WHERE intent_id=i.id)
               AND NOT EXISTS (SELECT FROM wallet_operations WHERE id=i.id)
               AND NOT EXISTS (SELECT FROM wallet_purchase_lots WHERE purchase_id=o.id)
               AND NOT EXISTS (SELECT FROM coin_purchase_reversals WHERE order_id=o.id)
         )",
    )
    .bind(purchase.id)
    .bind(merchant)
    .fetch_one(&mut *tx)
    .await?;
    if !verified || capture_dispute_blocks_refund(tx, purchase, merchant, true).await? {
        return Ok(false);
    }
    // A full refund requires the entire principal. A closed dispute does not
    // erase a recorded loss unless the reinstatement itself is durable.
    sqlx::query_scalar(
        "SELECT NOT EXISTS (
             SELECT FROM coin_capture_reversals r
             WHERE r.order_id=$1 AND (r.phase='refund' OR (r.phase='lost' AND NOT EXISTS (
                 SELECT FROM stripe_dispute_reinstatements w
                 WHERE w.order_id=r.order_id AND w.reversal_id=r.id)))
         )",
    )
    .bind(purchase.id)
    .fetch_one(tx)
    .await
}

async fn settle_pre_credit_in(
    tx: &mut PgConnection,
    purchase: &Purchase,
    refund: &Refund,
    outcome: RefundOutcome,
) -> Result<(), Error> {
    ensure_verified_payout_in(tx, refund, &outcome).await?;
    let (reference, disposition, action) = match outcome {
        RefundOutcome::Paid(reference) => (reference, "paid", "coin_purchase.refund_dispatched"),
        RefundOutcome::Refused(reference) => (reference, "refused", "coin_purchase.refund_refused"),
        RefundOutcome::Superseded(reference) => {
            (reference, "superseded", "coin_purchase.refund_superseded")
        }
    };
    if disposition != "refused" && purchase.receipt_id.is_some() {
        return Err(Error::IllegalTransition);
    }
    // A signed reversal or a dispute loss can close the order before the
    // booking's payout is known. The reversal journal keeps the closed state.
    if disposition != "refused" && purchase.state == "chargeback" {
        let closed: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM payment_intents WHERE id=$1 AND state='chargeback')",
        )
        .bind(refund.intent)
        .fetch_one(&mut *tx)
        .await?;
        if !closed {
            return Err(Error::IllegalTransition);
        }
    } else if disposition != "refused" && purchase.state != "refunded" {
        let updated = sqlx::query(
            "UPDATE coin_purchase_orders SET state='refunded',review_required=false,
                 code='COIN_ORDER_REFUNDED_BEFORE_CREDIT',checkout_url=NULL,
                 revision=revision+1,updated_at=now()
             WHERE id=$1 AND state='processing' AND receipt_id IS NULL",
        )
        .bind(refund.order)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if updated != 1 {
            return Err(Error::IllegalTransition);
        }
        sqlx::query(
            "UPDATE payment_intents SET state='refunded',updated_at=now()
             WHERE id=$1 AND state='succeeded'",
        )
        .bind(refund.intent)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO coin_purchase_reversals(id,order_id,payer_account_id,kind,provider,
                 provider_event_id,coins,debited,outcome)
             VALUES ($1,$2,$3,'refund','stripe',$4,$5,0,'fenced')
             ON CONFLICT (order_id) DO NOTHING",
        )
        .bind(oteryn_core::new_id())
        .bind(refund.order)
        .bind(purchase.payer_account_id)
        .bind(format!(
            "refund-policy:{}:{}",
            refund.order, refund.request_id
        ))
        .bind(purchase.coins)
        .execute(&mut *tx)
        .await?;
    } else if disposition == "refused" {
        // The signed full refund may have fenced the purchase while the
        // provider POST was in flight. Preserve the recorded terminal state.
        let closed = sqlx::query(
            "UPDATE coin_purchase_orders o
             SET state=i.state,
                 code=CASE WHEN i.state='chargeback' THEN 'COIN_ORDER_CHARGEBACK_BEFORE_CREDIT'
                           ELSE 'COIN_ORDER_REFUNDED_BEFORE_CREDIT' END,
                 checkout_url=NULL,review_required=false,revision=o.revision+1,updated_at=now()
             FROM payment_intents i
             JOIN stripe_capture_evidence c ON c.order_id=$1
             WHERE o.id=$1 AND c.environment=o.environment
               AND c.minor_units=i.amount AND c.currency=i.currency AND i.id=o.payment_intent_id AND i.provider='stripe'
               AND i.state IN ('refunded','chargeback') AND o.state='processing' AND o.receipt_id IS NULL
               AND o.code=$2
               AND EXISTS (
                   SELECT FROM coin_purchase_reversals r JOIN payment_events e
                     ON e.provider=r.provider AND e.provider_event_id=r.provider_event_id
                   WHERE r.order_id=o.id AND r.provider=i.provider AND r.kind='refund'
                     AND r.outcome='fenced' AND NOT r.partial AND r.debited=0
                     AND r.payer_account_id=o.payer_account_id AND r.coins=o.coins
                     AND e.intent_id=i.id AND e.state='refunded'
               )",
        )
        .bind(refund.order)
        .bind(crate::coin::REVERSAL_REVIEW_CODE)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if closed == 0 {
            sqlx::query(
                "UPDATE coin_purchase_orders SET code=$2,revision=revision+1,updated_at=now()
                 WHERE id=$1 AND code=$3",
            )
            .bind(refund.order)
            .bind(REFUSED_CODE)
            .bind(QUEUED_CODE)
            .execute(&mut *tx)
            .await?;
        }
    }
    sqlx::query(
        "UPDATE stripe_pre_credit_refunds SET outcome=$3 WHERE order_id=$1 AND request_id=$2",
    )
    .bind(refund.order)
    .bind(refund.request_id)
    .bind(disposition)
    .execute(&mut *tx)
    .await?;
    audit_order(
        tx,
        None,
        action,
        &refund.order.to_string(),
        refund.request_id,
        Value::Null,
        json!({"coins":0,"amount":refund.amount,"provider_reference":reference,"pre_credit":true}),
    )
    .await?;
    Ok(())
}

async fn booked_in(tx: &mut PgConnection, order: Uuid) -> Result<Option<(Uuid, i64)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT w.id,a.coins FROM wallet_lot_allocations a
         JOIN wallet_operations w ON w.id=a.operation_id
         WHERE a.purchase_id=$1 AND w.reference_id=$1 AND w.reason='coin-purchase-refund'
           AND w.amount=-a.coins",
    )
    .bind(order)
    .fetch_optional(tx)
    .await
}

#[derive(sqlx::FromRow)]
struct Payout {
    paid: bool,
    prior_capture_refunded_minor: i64,
    minor_units: i64,
}

async fn payout_in(
    tx: &mut PgConnection,
    order: Uuid,
    request: Uuid,
) -> Result<Option<Payout>, sqlx::Error> {
    sqlx::query_as(
        "SELECT action='coin_purchase.refund_dispatched' AS paid,
                COALESCE((after->>'prior_capture_refunded_minor')::bigint,0) AS prior_capture_refunded_minor,
                (after->'amount'->>'minor_units')::bigint AS minor_units
         FROM audit_log WHERE request_id=$1 AND target=$2
         AND action IN ('coin_purchase.refund_dispatched','coin_purchase.refund_refused','coin_purchase.refund_superseded')",
    )
    .bind(request)
    .bind(order.to_string())
    .fetch_optional(tx)
    .await
}

pub(crate) async fn verified_payout_in(
    tx: &mut PgConnection,
    order: Uuid,
    request: Uuid,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT after->>'provider_reference' FROM audit_log
         WHERE request_id=$1 AND target=$2 AND action=$3",
    )
    .bind(request)
    .bind(order.to_string())
    .bind(PAYOUT_VERIFIED)
    .fetch_optional(tx)
    .await
}

/// A readback fetched before the payout proof committed can be stale.
/// Recheck under the intent lock before settling a disposition.
async fn ensure_verified_payout_in(
    tx: &mut PgConnection,
    refund: &Refund,
    outcome: &RefundOutcome,
) -> Result<(), Error> {
    match verified_payout_in(tx, refund.order, refund.request_id).await? {
        Some(expected) if !matches!(outcome, RefundOutcome::Paid(reference) if *reference == expected) => {
            Err(Error::Unavailable)
        }
        _ => Ok(()),
    }
}

async fn settle_in(
    tx: &mut Transaction<'_, Postgres>,
    purchase: &Purchase,
    refund: &Refund,
    outcome: RefundOutcome,
) -> Result<(), Error> {
    ensure_verified_payout_in(tx, refund, &outcome).await?;
    let (reference, action, restore) = match outcome {
        RefundOutcome::Paid(reference) => (reference, "coin_purchase.refund_dispatched", false),
        RefundOutcome::Refused(reference) => (reference, "coin_purchase.refund_refused", true),
        RefundOutcome::Superseded(reference) => {
            // Return the booking to its lot before the same transaction debits the full loss.
            (reference, "coin_purchase.refund_superseded", true)
        }
    };
    let paid = action == "coin_purchase.refund_dispatched";
    // Reversal routing shares the intent lock. A cumulative provider notice
    // after this payout includes these previously recorded capture refunds.
    let (prior_capture_refunded_minor, disputed, covered) =
        crate::coin_store::capture_principal_in(tx, refund.order, purchase.minor_units).await?;
    oteryn_wallet::finish_purchase_refund_in(
        tx,
        purchase.payer_account_id,
        refund.request_id,
        refund.coins,
        restore,
    )
    .await
    .map_err(|_| Error::Unavailable)?;
    let full = paid && covered.checked_add(refund.amount.minor_units) == Some(purchase.minor_units);
    let target = if disputed > 0 {
        crate::coin::OrderState::Chargeback
    } else {
        crate::coin::OrderState::Refunded
    };
    if full && covered == 0 {
        // Older pre-credit reversals used the request UUID as their primary key.
        sqlx::query(
            "INSERT INTO coin_purchase_reversals(id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,outcome)
             SELECT CASE WHEN EXISTS (
                 SELECT FROM coin_purchase_reversals r JOIN stripe_pre_credit_refunds p USING(order_id)
                 WHERE r.id=$2 AND p.request_id=$2 AND r.order_id<>$3
                   AND r.kind='refund' AND r.outcome='fenced'
             ) THEN uuidv7() ELSE $2 END, $3,$4,'refund',provider,$5,$6,$6,'debited'
             FROM payment_intents WHERE id=$1",
        ).bind(refund.intent).bind(refund.request_id).bind(refund.order).bind(purchase.payer_account_id)
            .bind(format!("refund-policy:{}:{}", refund.order, refund.request_id))
            .bind(refund.coins).execute(&mut **tx).await?;
    }
    if full {
        sqlx::query("UPDATE payment_intents SET state=$2,updated_at=now() WHERE id=$1 AND state='succeeded'")
            .bind(refund.intent).bind(target.as_str())
            .execute(&mut **tx)
            .await?;
    }
    sqlx::query("UPDATE coin_purchase_orders SET state=$2,code=$3,revision=revision+1,updated_at=now() WHERE id=$1 AND state='paid'")
        .bind(refund.order).bind(if full {target.as_str()} else {"paid"})
        .bind(match (full, paid) {
            (true, _) => target.code(),
            (false, true) => PARTIAL_CODE,
            (false, false) => REFUSED_CODE,
        }).execute(&mut **tx).await?;
    audit_order(
        tx,
        None,
        action,
        &refund.order.to_string(),
        refund.request_id,
        Value::Null,
        json!({"coins":refund.coins,"amount":refund.amount,"provider_reference":reference,
               "prior_capture_refunded_minor":prior_capture_refunded_minor}),
    )
    .await?;
    Ok(())
}

/// Called under the payment intent and purchase locks, before an unrelated
/// verified reversal can mutate the same purchase.
pub(crate) async fn returned_coins_in(tx: &mut PgConnection, order: Uuid) -> Result<i64, Error> {
    Ok(paid_refund_in(tx, order).await?.coins)
}

#[derive(Default)]
pub(crate) struct PaidRefund {
    pub coins: i64,
    pub minor_units: i64,
    pub prior_capture_refunded_minor: i64,
}

pub(crate) async fn paid_refund_in(
    tx: &mut PgConnection,
    order: Uuid,
) -> Result<PaidRefund, Error> {
    let Some((request, coins)) = booked_in(tx, order).await? else {
        return Ok(PaidRefund::default());
    };
    match payout_in(tx, order, request).await? {
        Some(payout) if payout.paid => Ok(PaidRefund {
            coins,
            minor_units: payout.minor_units,
            prior_capture_refunded_minor: payout.prior_capture_refunded_minor,
        }),
        Some(_) => Ok(PaidRefund::default()),
        None => Err(Error::Unavailable),
    }
}

/// Distinguish the cumulative Stripe notification for a voluntary payout
/// from an independent full provider reversal.
pub(crate) async fn stripe_refunded_minor_in(
    tx: &mut PgConnection,
    order: Uuid,
    intent: Uuid,
) -> Result<i64, Error> {
    crate::coin_store::lock_gate(tx).await?;
    crate::storage::prepare_intent_account(tx, intent, "stripe").await?;
    sqlx::query("SELECT id FROM payment_intents WHERE id=$1 FOR UPDATE")
        .bind(intent)
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query(
        "SELECT id FROM coin_purchase_orders WHERE id=$1 AND payment_intent_id=$2 FOR UPDATE",
    )
    .bind(order)
    .bind(intent)
    .fetch_one(&mut *tx)
    .await?;
    Ok(paid_refund_in(tx, order).await?.minor_units)
}

pub(crate) async fn record_dispute_refund_readback(
    pool: &PgPool,
    environment: &str,
    refund: &Refund,
    event: &str,
    outcome: RefundOutcome,
) -> Result<(), Error> {
    if matches!(outcome, RefundOutcome::Paid(_)) {
        return Err(Error::InvalidInput);
    }
    let mut tx = pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    lock_delivery_in(&mut tx, refund, environment, Some("stripe")).await?;
    if payout_in(&mut tx, refund.order, refund.request_id)
        .await?
        .is_none()
        && dispute_refund_readback_in(&mut tx, refund.request_id, event)
            .await?
            .is_none()
    {
        audit_order(
            &mut tx,
            None,
            DISPUTE_PAYOUT_EVIDENCE,
            &refund.order.to_string(),
            refund.request_id,
            Value::Null,
            json!({"event":event,"outcome":outcome}),
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn dispute_refund_readback_in(
    tx: &mut PgConnection,
    request: Uuid,
    event: &str,
) -> Result<Option<RefundOutcome>, Error> {
    let outcome: Option<sqlx::types::Json<RefundOutcome>> = sqlx::query_scalar(
        "SELECT after->'outcome' FROM audit_log
         WHERE request_id=$1 AND action=$2 AND after->>'event'=$3",
    )
    .bind(request)
    .bind(DISPUTE_PAYOUT_EVIDENCE)
    .bind(event)
    .fetch_optional(tx)
    .await?;
    Ok(outcome.map(|outcome| outcome.0))
}

/// Resolve the booking under the intent, order and Wallet locks. A full
/// independent reversal can count the exact reserved debit toward its clawback.
/// For a partial refusal, the ordinary restoration precedes the clawback in
/// the same transaction.
pub(crate) async fn resolve_reversal_refund_in(
    tx: &mut Transaction<'_, Postgres>,
    order: Uuid,
    intent: Uuid,
    evidence: &str,
    payout: Option<&(Uuid, RefundOutcome)>,
    full_loss: bool,
) -> Result<bool, Error> {
    let Some((request_id, coins)) = booked_in(tx, order).await? else {
        return Ok(false);
    };
    let (currency, environment): (String, String) =
        sqlx::query_as("SELECT currency,environment FROM coin_purchase_orders WHERE id=$1")
            .bind(order)
            .fetch_one(&mut **tx)
            .await?;
    let amount = Amount {
        minor_units: booked_amount_in(tx, order, request_id, coins)
            .await?
            .ok_or(Error::InvalidInput)?,
        currency,
    };
    let outcome = if let Some((reviewed_request, outcome)) = payout {
        if *reviewed_request != request_id {
            return Err(Error::InvalidInput);
        }
        outcome.clone()
    } else if let Some(outcome) = dispute_refund_readback_in(tx, request_id, evidence).await? {
        outcome
    } else {
        if !full_loss {
            return Ok(false);
        }
        let attempted: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM audit_log WHERE request_id=$1 AND target=$2
                           AND action='coin_purchase.refund_attempted')",
        )
        .bind(request_id)
        .bind(order.to_string())
        .fetch_one(&mut **tx)
        .await?;
        if attempted {
            return Ok(false);
        }
        RefundOutcome::Superseded(evidence.to_owned())
    };
    let refund = Refund {
        request_id,
        intent,
        order,
        coins,
        amount,
    };
    let purchase = lock_delivery_in(tx, &refund, &environment, None).await?;
    settle_in(tx, &purchase, &refund, outcome).await?;
    Ok(true)
}

impl outbox::Cleanup for Dispatch {
    fn clean(&self) -> outbox::CleanupFuture<'_> {
        Box::pin(async {
            self.recover_dead(self.post_enabled)
                .await
                .map_err(|error| error.to_string())
        })
    }
}

impl outbox::Cleanup for Recovery {
    fn clean(&self) -> outbox::CleanupFuture<'_> {
        Box::pin(async {
            self.dispatch
                .recover_dead(self.allow_initial_post)
                .await
                .map_err(|error| error.to_string())
        })
    }
}

impl Dispatch {
    async fn closed_dispute_for_dead_refund(
        &self,
        db: &mut PgConnection,
        refund: &Refund,
        merchant: &str,
        capture: &RefundReadback,
    ) -> Result<Option<String>, Error> {
        Ok(sqlx::query_scalar(
            "WITH latest AS (
                 SELECT DISTINCT ON (dispute_id) dispute_id,status,provider_time
                 FROM stripe_dispute_revisions
                 WHERE order_id=$1 AND environment=$2 AND merchant=$3 AND capture_id=$4
                 ORDER BY dispute_id,provider_time DESC,
                          (status IN ('won','lost','withdrawn','prevented')) DESC,event_id
             )
             SELECT dispute_id FROM latest l WHERE l.status='won'
               AND NOT EXISTS (SELECT FROM latest WHERE status IN ('open','inquiry','lost'))
               AND EXISTS (
                   SELECT FROM stripe_dispute_revisions d WHERE d.order_id=$1
                     AND d.environment=$2 AND d.merchant=$3 AND d.capture_id=$4
                     AND d.dispute_id=l.dispute_id AND d.status='open'
                     AND d.provider_time<=l.provider_time
               )
               AND EXISTS (
                   SELECT FROM outbox j WHERE j.kind=$5 AND j.state='dead'
                     AND j.idempotency_key=$1::uuid::text AND j.payload->>'request_id'=$6::uuid::text
               )
               AND NOT EXISTS (
                   SELECT FROM audit_log WHERE request_id=$6
                     AND action='coin_purchase.refund_attempted'
                     AND created_at > clock_timestamp() - interval '24 hours'
               )
             ORDER BY dispute_id LIMIT 1",
        )
        .bind(refund.order)
        .bind(&self.environment)
        .bind(merchant)
        .bind(&capture.capture_id)
        .bind(JOB_KIND)
        .bind(refund.request_id)
        .fetch_optional(db)
        .await?)
    }

    async fn recover_dead(&self, allow_initial_post: bool) -> Result<(), Error> {
        // Claim a bounded read-only recovery attempt. Never reset the POST
        // budget or use a new provider key after an exhausted delivery.
        let job: Option<(Uuid, String, String, i32, time::OffsetDateTime)> = sqlx::query_as(
            "WITH due AS (
                 SELECT j.id,o.id AS order_id FROM outbox j
                 JOIN coin_purchase_orders o ON o.id::text=j.idempotency_key
                 JOIN payment_intents i ON i.id=o.payment_intent_id AND i.account_id=o.payer_account_id
                 WHERE j.kind=$1 AND j.run_after<=clock_timestamp()
                   AND (j.state='dead' OR (NOT $4 AND (j.state='pending'
                         OR (j.state='running' AND j.leased_until<=clock_timestamp())))
                       OR (i.provider='test' AND j.state='running' AND j.attempts>=j.max_attempts
                           AND j.leased_until<=clock_timestamp()
                           AND EXISTS (SELECT FROM audit_log a WHERE a.target=o.id::text
                               AND a.request_id=CASE WHEN pg_input_is_valid(j.payload->>'request_id','uuid')
                                   THEN (j.payload->>'request_id')::uuid END
                               AND a.action IN ('coin_purchase.refund_dispatched',
                                   'coin_purchase.refund_refused','coin_purchase.refund_superseded'))))
                   AND j.payload->>'order'=j.idempotency_key
                   AND j.payload->>'intent'=o.payment_intent_id::text
                   AND o.environment=$2 AND i.provider=$5
                   AND (i.provider='test' OR (EXISTS (
                           SELECT FROM stripe_capture_evidence c
                           WHERE c.order_id=o.id AND c.environment=$2 AND c.merchant=$3)
                        AND (EXISTS (SELECT FROM audit_log a WHERE a.target=o.id::text
                               AND a.request_id=CASE WHEN pg_input_is_valid(j.payload->>'request_id','uuid')
                                   THEN (j.payload->>'request_id')::uuid END
                               AND a.action IN ('coin_purchase.refund_dispatched',
                                   'coin_purchase.refund_refused','coin_purchase.refund_superseded'))
                        OR EXISTS (SELECT FROM wallet_incoming_capacity w
                               WHERE w.id::text=j.payload->>'request_id'
                                 AND w.account_id=o.payer_account_id)
                        OR EXISTS (SELECT FROM stripe_pre_credit_refunds p
                                   WHERE p.order_id=o.id AND p.outcome IS NULL
                                     AND p.request_id::text=j.payload->>'request_id'))))
                 ORDER BY j.run_after,j.id LIMIT 1 FOR UPDATE OF j SKIP LOCKED
             )
             UPDATE outbox j SET run_after=clock_timestamp()+interval '5 minutes',
                 state=CASE WHEN j.attempts>=j.max_attempts THEN 'dead'
                            WHEN j.state='running' THEN 'pending' ELSE j.state END,
                 leased_until=NULL,updated_at=now()
             FROM due WHERE j.id=due.id RETURNING j.id,j.idempotency_key,j.payload::text,j.attempts,j.run_after",
        )
        .bind(JOB_KIND)
        .bind(&self.environment)
        .bind(self.stripe.as_ref().and_then(StripeProvider::merchant))
        .bind(allow_initial_post)
        .bind(self.provider_name())
        .fetch_optional(&self.pool)
        .await?;
        let Some((job, order_key, payload, attempts, retry_at)) = job else {
            return Ok(());
        };
        let refund = Refund::from_payload(&payload)?;
        if order_key != refund.order.to_string() {
            return Err(Error::InvalidInput);
        }
        let settled = if let Some(stripe) = &self.stripe {
            self.recover_claimed_stripe(stripe, &refund, allow_initial_post)
                .await?
        } else {
            self.deliver_refund(&refund, StripePosting::Retry).await?;
            true
        };
        if settled {
            sqlx::query("UPDATE outbox SET state='done',last_error=NULL,leased_until=NULL,updated_at=now() WHERE id=$1 AND state IN ('dead','pending') AND run_after=$2 AND attempts=$3")
                .bind(job).bind(retry_at).bind(attempts).execute(&self.pool).await?;
        } else {
            sqlx::query("UPDATE outbox SET last_error='Stripe refund unconfirmed after idempotency window',updated_at=now() WHERE id=$1 AND state='dead' AND run_after=$2 AND attempts=$3 AND last_error IS DISTINCT FROM 'Stripe refund unconfirmed after idempotency window'")
                .bind(job).bind(retry_at).bind(attempts).execute(&self.pool).await?;
        }
        Ok(())
    }

    async fn recover_claimed_stripe(
        &self,
        stripe: &StripeProvider,
        refund: &Refund,
        allow_initial_post: bool,
    ) -> Result<bool, Error> {
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let purchase = lock_delivery_in(
            &mut tx,
            refund,
            &self.environment,
            Some(self.provider_name()),
        )
        .await?;
        let capture = self.bound_capture(&mut tx, stripe, refund).await?;
        let settled = payout_in(&mut tx, refund.order, refund.request_id)
            .await?
            .is_some();
        if !settled {
            let merchant = stripe.merchant().ok_or(Error::Unavailable)?;
            let dispute_open =
                capture_dispute_blocks_refund(&mut tx, &purchase, merchant, false).await?;
            let attempt = provider_attempt_in(&mut tx, refund).await?;
            let tagged = match attempt {
                Some((_, tagged)) => tagged,
                None => booking_uses_tag(&mut tx, refund).await?,
            };
            let closed_dispute = if dispute_open {
                None
            } else {
                self.closed_dispute_for_dead_refund(&mut tx, refund, merchant, &capture)
                    .await?
            };
            if allow_initial_post
                && attempt.is_none()
                && !dispute_open
                && closed_dispute.is_none()
                && (refund.coins > 0 || verified_pre_credit(&mut tx, &purchase, merchant).await?)
            {
                tx.commit().await?;
                self.deliver_refund(refund, StripePosting::FirstAttempt)
                    .await?;
            } else {
                tx.commit().await?;
                let no_payout = closed_dispute.map(RefundOutcome::Refused);
                let (refunded, outcome) = stripe
                    .read_refund(&capture, refund, tagged, no_payout.as_ref())
                    .await?;
                if let Some(outcome) = outcome {
                    self.settle_stripe_readback(stripe, capture, refund, refunded, outcome)
                        .await?;
                } else if dispute_open {
                    return Err(Error::Unavailable);
                } else if refunded == 0
                    && allow_initial_post
                    && attempt.is_some_and(|(remaining_ms, _)| remaining_ms > 0)
                {
                    self.deliver_refund(refund, StripePosting::Retry).await?;
                } else if stripe.pending_dispute_loss(refund.order).await?.is_some() {
                    match self.recover_stripe(stripe, refund, tagged, false).await {
                        Err(Error::Unavailable) if attempt.is_some_and(|(left, _)| left <= 0) => {
                            return Ok(false);
                        }
                        outcome => outcome?,
                    }
                } else if attempt.is_some_and(|(left, _)| left <= 0) {
                    return Ok(false);
                } else {
                    return Err(Error::Unavailable);
                }
            }
        } else {
            tx.commit().await?;
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::{Refusal, refund_price};

    #[test]
    fn round_three_refund_price_respects_the_remaining_principal() -> Result<(), Refusal> {
        assert_eq!(refund_price(100, 499, 75, 125)?, 374);
        assert_eq!(refund_price(100, 499, 75, 126)?, 373);
        assert_eq!(refund_price(100, 499, 74, 126)?, 369);
        assert_eq!(refund_price(100, 499, 76, 126), Err(Refusal::InvalidAmount));
        assert_eq!(refund_price(100, 499, 0, 126), Err(Refusal::InvalidAmount));
        Ok(())
    }
}
