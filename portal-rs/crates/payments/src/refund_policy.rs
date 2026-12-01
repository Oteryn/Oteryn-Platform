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
use sqlx::{PgConnection, PgPool, Postgres, Transaction};

use uuid::Uuid;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("purchase refunds are disabled")]
    Disabled,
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

pub const JOB_KIND: &str = "payments.coin_refund";
pub const RECOVERY_JOB: &str = "payments.coin_refund_recovery";
pub(crate) const QUEUED_CODE: &str = "COIN_ORDER_REFUND_QUEUED";
pub(crate) const REFUSED_CODE: &str = "COIN_ORDER_REFUND_REFUSED";
pub(crate) const PARTIAL_CODE: &str = "COIN_ORDER_PARTIALLY_REFUNDED";

#[derive(Clone, Debug)]
pub struct Dispatch {
    pool: PgPool,
    environment: String,
    stripe: Option<StripeProvider>,
}

enum StripePosting {
    Retry,
    FirstAttempt,
    ReadOnly,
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
        }
    }

    pub fn configured(pool: PgPool, lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        if lookup("OTERYN_REFUNDS_ENABLED").as_deref() != Some("true") {
            return None;
        }
        let sandbox = CoinSettings::from_lookup(&lookup);
        if sandbox.enabled {
            return Some(Self {
                pool,
                environment: sandbox.environment,
                stripe: None,
            });
        }
        Self::configured_stripe(pool, lookup)
    }

    /// Stripe readback remains available for existing obligations. The refund
    /// flag also permits an initial POST for an undispatched wallet booking.
    pub fn configured_recovery(
        pool: PgPool,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Option<impl outbox::Cleanup> {
        if CoinSettings::from_lookup(&lookup).enabled {
            return None;
        }
        let allow_initial_post = lookup("OTERYN_REFUNDS_ENABLED").as_deref() == Some("true");
        Self::configured_stripe(pool, lookup).map(|dispatch| dispatch.recovery(allow_initial_post))
    }

    pub(crate) fn recovery(self, allow_initial_post: bool) -> impl outbox::Cleanup {
        Recovery {
            dispatch: self,
            allow_initial_post,
        }
    }

    fn configured_stripe(pool: PgPool, lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let (settings, stripe) = StripeProvider::configured(pool.clone(), lookup)?;
        Some(Self {
            pool,
            environment: settings.environment,
            stripe: Some(stripe),
        })
    }

    /// Staff authorization and four-eyes approval belong to Commerce.
    pub async fn preview_in(
        &self,
        tx: &mut PgConnection,
        intent: Uuid,
        coins: Option<i64>,
    ) -> Result<Refund, Refusal> {
        self.prepare_in(tx, intent, Uuid::nil(), coins, None).await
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
            .prepare_in(tx, intent, request_id, coins, payer)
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
            10,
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
            json!({"coins":refund.coins,"amount":refund.amount}),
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
    ) -> Result<Refund, Refusal> {
        let provider = if self.stripe.is_some() {
            "stripe"
        } else {
            "test"
        };
        let (state, account, captured_minor, captured_currency): (String, Uuid, i64, String) =
            sqlx::query_as(
                "SELECT state,account_id,amount,currency FROM payment_intents
             WHERE id=$1 AND provider=$2 AND ($3::uuid IS NULL OR account_id=$3) FOR UPDATE",
            )
            .bind(intent)
            .bind(provider)
            .bind(payer)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Refusal::UnavailablePurchase)?;
        let purchase: Purchase = sqlx::query_as(
            "SELECT id,payer_account_id,coins,minor_units,currency,state,review_required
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
        if let Some(merchant) = self.stripe.as_ref().and_then(StripeProvider::merchant)
            && payer.is_none()
            && coins.is_none()
        {
            let booked = pre_credit_booking_in(tx, purchase.id).await?;
            if booked == Some(request_id)
                || (booked.is_none()
                    && state == "succeeded"
                    && verified_pre_credit(tx, purchase.id, merchant).await?)
            {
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
        }
        let coins = coins.unwrap_or(purchase.coins);
        if coins <= 0 {
            return Err(Refusal::InvalidAmount);
        }
        match booked_in(tx, purchase.id).await? {
            Some(binding) if binding == (request_id, coins) => (),
            Some(_) => return Err(Refusal::AlreadyRequested),
            None => {
                if state != "succeeded" || purchase.state != "paid" || purchase.review_required {
                    return Err(Refusal::UnavailablePurchase);
                }
                check_in(tx, purchase.payer_account_id, purchase.id, coins).await?;
            }
        }
        let minor_units = proportional_amount(purchase.coins, purchase.minor_units, coins)?;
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
        if job.kind != JOB_KIND {
            return Err(Error::InvalidInput);
        }
        let refund = Refund::from_payload(&job.payload)?;
        self.deliver_refund(&refund, StripePosting::Retry).await
    }

    async fn deliver_refund(&self, refund: &Refund, posting: StripePosting) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let purchase = lock_delivery_in(&mut tx, refund, &self.environment).await?;
        let pre_credit = refund.coins == 0;
        if payout_in(&mut tx, refund.order, refund.request_id, pre_credit)
            .await?
            .is_some()
        {
            return Ok(());
        }
        // A historical same-purchase collision also shares the Stripe intent
        // key. Without a disposition, either POST or readback could use the
        // other booking's provider evidence.
        let overlapping_booking = if pre_credit {
            booked_in(&mut tx, refund.order)
                .await?
                .is_some_and(|(request, _)| request == refund.request_id)
        } else {
            pre_credit_booking_in(&mut tx, refund.order).await? == Some(refund.request_id)
        };
        if overlapping_booking {
            return Err(Error::Unavailable);
        }
        let send = match (&posting, refund.coins) {
            (StripePosting::ReadOnly, _) => false,
            (_, 0) => {
                let merchant = self
                    .stripe
                    .as_ref()
                    .and_then(StripeProvider::merchant)
                    .ok_or(Error::Disabled)?;
                verified_pre_credit(&mut tx, refund.order, merchant).await?
            }
            _ => purchase.state == "paid" && !purchase.review_required,
        };
        let mut tagged = true;
        let mut may_post = send;
        if self.stripe.is_some() {
            // Preserve the exact POST for attempts created before tagging was
            // introduced. An expired key authorizes only provider reads.
            let attempted = attempt_in(&mut tx, refund.order, refund.request_id).await?;
            match attempted {
                Some((within_window, recorded_tag)) => {
                    may_post &= within_window && matches!(posting, StripePosting::Retry);
                    tagged = recorded_tag;
                }
                None if may_post => {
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
                None => (),
            }
        }
        tx.commit().await?;

        let outcome = match &self.stripe {
            Some(stripe) if may_post => {
                match stripe
                    .refund_outcome(
                        refund.intent,
                        &refund.amount,
                        tagged.then_some(refund.request_id),
                    )
                    .await
                {
                    Ok(outcome) => outcome,
                    Err(_) => return self.recover_stripe(stripe, refund, tagged).await,
                }
            }
            Some(stripe) => return self.recover_stripe(stripe, refund, tagged).await,
            None if send => RefundOutcome::Paid(crate::TestProvider::refund_reference(
                refund.intent,
                &refund.amount,
            )?),
            None => return Err(Error::IllegalTransition),
        };
        self.finish(refund, outcome).await
    }

    async fn recover_stripe(
        &self,
        stripe: &StripeProvider,
        refund: &Refund,
        tagged: bool,
    ) -> Result<(), Error> {
        let capture: RefundReadback = sqlx::query_as(
            "SELECT c.capture_id,c.payment_intent,c.minor_units AS principal
             FROM stripe_capture_evidence c
             JOIN stripe_checkouts s USING(order_id)
             JOIN coin_purchase_orders o ON o.id=c.order_id
             JOIN payment_intents i ON i.id=o.payment_intent_id
             WHERE c.order_id=$1 AND i.id=$2 AND i.provider='stripe'
               AND i.provider_reference=s.session_id AND c.payment_intent=s.payment_intent
               AND c.environment=$3 AND o.environment=$3 AND c.merchant=$4
               AND i.currency=c.currency AND i.amount=c.minor_units",
        )
        .bind(refund.order)
        .bind(refund.intent)
        .bind(&self.environment)
        .bind(stripe.merchant())
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::Unavailable)?;
        let (refunded, outcome) = stripe.read_refund(&capture, refund, tagged).await?;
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
            if payout_in(&mut connection, refund.order, refund.request_id, false)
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
        let purchase = lock_delivery_in(&mut tx, refund, &self.environment).await?;
        let pre_credit = refund.coins == 0;
        if payout_in(&mut tx, refund.order, refund.request_id, pre_credit)
            .await?
            .is_none()
        {
            if pre_credit {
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

async fn lock_delivery_in(
    tx: &mut PgConnection,
    refund: &Refund,
    environment: &str,
) -> Result<Purchase, Error> {
    let intent: Uuid = sqlx::query_scalar("SELECT id FROM payment_intents WHERE id=$1 FOR UPDATE")
        .bind(refund.intent)
        .fetch_one(&mut *tx)
        .await?;
    let purchase: Purchase = sqlx::query_as(
        "SELECT id,payer_account_id,coins,minor_units,currency,state,review_required
         FROM coin_purchase_orders WHERE id=$1 AND payment_intent_id=$2 AND environment=$3 FOR UPDATE",
    ).bind(refund.order).bind(intent).bind(environment).fetch_one(&mut *tx).await?;
    let expected_minor = if refund.coins == 0 {
        if pre_credit_booking_in(tx, purchase.id).await? != Some(refund.request_id) {
            return Err(Error::InvalidInput);
        }
        purchase.minor_units
    } else {
        if booked_in(tx, purchase.id).await? != Some((refund.request_id, refund.coins)) {
            return Err(Error::InvalidInput);
        }
        proportional_amount(purchase.coins, purchase.minor_units, refund.coins)
            .map_err(|_| Error::InvalidInput)?
    };
    if refund.amount.currency != purchase.currency || expected_minor != refund.amount.minor_units {
        return Err(Error::InvalidInput);
    }
    Ok(purchase)
}

async fn verified_pre_credit(
    tx: &mut PgConnection,
    order: Uuid,
    merchant: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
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
               AND NOT EXISTS (SELECT FROM coin_capture_reversals
                               WHERE order_id=o.id AND phase IN ('refund','open','lost'))
               AND NOT EXISTS (SELECT FROM stripe_dispute_revisions
                               WHERE order_id=o.id AND status IN ('open','inquiry','lost'))
         )",
    )
    .bind(order)
    .bind(merchant)
    .fetch_one(tx)
    .await
}

async fn settle_pre_credit_in(
    tx: &mut PgConnection,
    purchase: &Purchase,
    refund: &Refund,
    outcome: RefundOutcome,
) -> Result<(), Error> {
    let (reference, disposition, action) = match outcome {
        RefundOutcome::Paid(reference) => (reference, "paid", "coin_purchase.refund_dispatched"),
        RefundOutcome::Refused(reference) => (reference, "refused", "coin_purchase.refund_refused"),
        RefundOutcome::Superseded(reference) => {
            (reference, "superseded", "coin_purchase.refund_superseded")
        }
    };
    if disposition != "refused" {
        let updated = sqlx::query(
            "UPDATE coin_purchase_orders SET state='refunded',review_required=false,
                 code='COIN_ORDER_REFUNDED_BEFORE_CREDIT',revision=revision+1,updated_at=now()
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
    } else {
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

async fn pre_credit_booking_in(
    tx: &mut PgConnection,
    order: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar("SELECT request_id FROM stripe_pre_credit_refunds WHERE order_id=$1")
        .bind(order)
        .fetch_optional(tx)
        .await
}

async fn attempt_in(
    tx: &mut PgConnection,
    order: Uuid,
    request: Uuid,
) -> Result<Option<(bool, bool)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT created_at > clock_timestamp() - interval '23 hours',
                COALESCE((after->>'tagged')::bool,false)
         FROM audit_log WHERE request_id=$1 AND target=$2
           AND action='coin_purchase.refund_attempted'",
    )
    .bind(request)
    .bind(order.to_string())
    .fetch_optional(tx)
    .await
}

#[derive(sqlx::FromRow)]
struct Payout {
    paid: bool,
    absorbed: bool,
    prior_capture_refunded_minor: i64,
}

async fn payout_in(
    tx: &mut PgConnection,
    order: Uuid,
    request: Uuid,
    pre_credit: bool,
) -> Result<Option<Payout>, sqlx::Error> {
    // Pre-credit payouts have always carried the pre_credit marker.
    sqlx::query_as(
        "SELECT action='coin_purchase.refund_dispatched' AS paid,
                action='coin_purchase.refund_superseded' AS absorbed,
                COALESCE((after->>'prior_capture_refunded_minor')::bigint,0) AS prior_capture_refunded_minor
         FROM audit_log WHERE request_id=$1 AND target=$2
         AND action IN ('coin_purchase.refund_dispatched','coin_purchase.refund_refused','coin_purchase.refund_superseded')
         AND (after @> '{\"pre_credit\":true}'::jsonb)=$3",
    )
    .bind(request)
    .bind(order.to_string())
    .bind(pre_credit)
    .fetch_optional(tx)
    .await
}

async fn settle_in(
    tx: &mut Transaction<'_, Postgres>,
    purchase: &Purchase,
    refund: &Refund,
    outcome: RefundOutcome,
) -> Result<(), Error> {
    let (reference, action, restore) = match outcome {
        RefundOutcome::Paid(reference) => (reference, "coin_purchase.refund_dispatched", false),
        RefundOutcome::Refused(reference) => (reference, "coin_purchase.refund_refused", true),
        RefundOutcome::Superseded(reference) => {
            (reference, "coin_purchase.refund_superseded", false)
        }
    };
    let paid = action == "coin_purchase.refund_dispatched";
    // Reversal routing shares the intent lock. A cumulative provider notice
    // after this payout includes these previously recorded capture refunds.
    let prior_capture_refunded_minor: i64 = sqlx::query_scalar(
        "SELECT COALESCE(max(minor_units),0) FROM coin_capture_reversals
         WHERE order_id=$1 AND phase='refund'",
    )
    .bind(refund.order)
    .fetch_one(&mut **tx)
    .await?;
    oteryn_wallet::finish_purchase_refund_in(
        tx,
        purchase.payer_account_id,
        refund.request_id,
        refund.coins,
        restore,
    )
    .await
    .map_err(|_| Error::Unavailable)?;
    let full = paid && purchase.coins == refund.coins;
    if full {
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
        sqlx::query("UPDATE payment_intents SET state='refunded',updated_at=now() WHERE id=$1")
            .bind(refund.intent)
            .execute(&mut **tx)
            .await?;
    }
    sqlx::query("UPDATE coin_purchase_orders SET state=$2,code=$3,revision=revision+1,updated_at=now() WHERE id=$1")
        .bind(refund.order).bind(if full {"refunded"} else {"paid"})
        .bind(match (full, paid) {
            (true, _) => "COIN_ORDER_REFUNDED",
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
    pub absorbed: bool,
    pub prior_capture_refunded_minor: i64,
}

pub(crate) async fn paid_refund_in(
    tx: &mut PgConnection,
    order: Uuid,
) -> Result<PaidRefund, Error> {
    let Some((request, coins)) = booked_in(tx, order).await? else {
        return Ok(PaidRefund::default());
    };
    match payout_in(tx, order, request, false).await? {
        Some(payout) if payout.paid || payout.absorbed => Ok(PaidRefund {
            coins,
            absorbed: payout.absorbed,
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
    let (coins, paid): (i64, i64) = sqlx::query_as(
        "SELECT coins,minor_units FROM coin_purchase_orders WHERE id=$1 AND payment_intent_id=$2 FOR UPDATE",
    ).bind(order).bind(intent).fetch_one(&mut *tx).await?;
    let returned = returned_coins_in(tx, order).await?;
    proportional_amount(coins, paid, returned).map_err(|_| Error::InvalidInput)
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
) -> Result<bool, Error> {
    let Some((request_id, coins)) = booked_in(tx, order).await? else {
        return Ok(false);
    };
    let (original_coins, principal, currency, environment): (i64, i64, String, String) =
        sqlx::query_as(
            "SELECT coins,minor_units,currency,environment FROM coin_purchase_orders WHERE id=$1",
        )
        .bind(order)
        .fetch_one(&mut **tx)
        .await?;
    let amount = Amount {
        minor_units: proportional_amount(original_coins, principal, coins)
            .map_err(|_| Error::InvalidInput)?,
        currency,
    };
    let outcome = if let Some((reviewed_request, outcome)) = payout {
        if *reviewed_request != request_id {
            return Err(Error::InvalidInput);
        }
        outcome.clone()
    } else {
        if attempt_in(tx, order, request_id).await?.is_some() {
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
    let purchase = lock_delivery_in(tx, &refund, &environment).await?;
    settle_in(tx, &purchase, &refund, outcome).await?;
    Ok(true)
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
    async fn recover_dead(&self, allow_initial_post: bool) -> Result<(), Error> {
        let Some(stripe) = &self.stripe else {
            return Ok(());
        };
        // Throttle recovery on the original job while preserving its attempt
        // count and provider idempotency key.
        let job: Option<(Uuid, String)> = sqlx::query_as(
            "WITH due AS (
                 SELECT j.id FROM outbox j
                 JOIN coin_purchase_orders o ON o.id::text=j.idempotency_key
                 JOIN stripe_capture_evidence c ON c.order_id=o.id
                 WHERE j.kind=$1 AND j.state='dead' AND j.run_after<=clock_timestamp()
                   AND j.payload->>'order'=j.idempotency_key
                   AND o.environment=$2 AND c.environment=$2 AND c.merchant=$3
                   AND j.payload->>'intent'=o.payment_intent_id::text
                   AND ((j.payload->>'coins'<>'0' AND EXISTS (
                            SELECT FROM wallet_incoming_capacity w
                            JOIN wallet_operations debit ON debit.id=w.id
                            JOIN wallet_lot_allocations a ON a.operation_id=debit.id AND a.purchase_id=o.id
                            WHERE w.id::text=j.payload->>'request_id' AND w.account_id=o.payer_account_id
                              AND debit.reference_id=o.id AND debit.account_id=o.payer_account_id
                              AND debit.reason='coin-purchase-refund' AND debit.amount=-a.coins
                              AND w.amount=a.coins AND a.coins::text=j.payload->>'coins'))
                        OR (j.payload->>'coins'='0' AND EXISTS (
                            SELECT FROM stripe_pre_credit_refunds p WHERE p.order_id=o.id
                              AND p.request_id::text=j.payload->>'request_id' AND p.outcome IS NULL)))
                 ORDER BY j.run_after,j.id LIMIT 1 FOR UPDATE OF j SKIP LOCKED
             )
             UPDATE outbox j SET run_after=clock_timestamp()+interval '5 minutes'
             FROM due WHERE j.id=due.id RETURNING j.id,j.payload::text",
        )
        .bind(JOB_KIND)
        .bind(&self.environment)
        .bind(stripe.merchant())
        .fetch_optional(&self.pool)
        .await?;
        let Some((job, payload)) = job else {
            return Ok(());
        };
        let refund = Refund::from_payload(&payload)?;
        // The locked dispatch path records a first attempt before sending.
        // Once that record exists, exhausted jobs recover through readback.
        let posting = if allow_initial_post && refund.coins > 0 {
            StripePosting::FirstAttempt
        } else {
            StripePosting::ReadOnly
        };
        self.deliver_refund(&refund, posting).await?;
        sqlx::query("UPDATE outbox SET state='done',last_error=NULL,updated_at=now() WHERE id=$1 AND state='dead'")
            .bind(job).execute(&self.pool).await?;
        Ok(())
    }
}
