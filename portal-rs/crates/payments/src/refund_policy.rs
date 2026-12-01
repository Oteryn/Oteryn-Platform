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

// Shared by checkout eligibility, dispatch and authoritative readback.
pub(crate) const STRIPE_CAPTURE_BINDING: &str = "s.order_id=o.id AND c.order_id=o.id
    AND s.captured_at IS NOT NULL AND p.provider_reference=s.session_id
    AND c.payment_intent=s.payment_intent AND c.environment=o.environment
    AND c.minor_units=p.amount AND c.currency=p.currency";

const JOB_ORDER: &str = "o.id=CASE WHEN pg_input_is_valid(j.idempotency_key,'uuid')
                                  THEN j.idempotency_key::uuid END";

#[derive(Clone, Debug)]
pub struct Dispatch {
    pool: PgPool,
    environment: String,
    stripe: Option<StripeProvider>,
    recovery_post_enabled: bool,
}

enum StripePost {
    Retry,
    FirstAttempt,
    ReadOnly,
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
            recovery_post_enabled: false,
        }
    }

    pub fn configured(pool: PgPool, lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        if lookup("OTERYN_REFUNDS_ENABLED").as_deref() != Some("true") {
            return None;
        }
        let sandbox = CoinSettings::from_lookup(&lookup);
        if sandbox.enabled {
            return Some(Self::for_checkout(pool, sandbox.environment, None));
        }
        Self::configured_stripe(pool, lookup)
    }

    pub(crate) fn with_recovery_flags(mut self, lookup: impl Fn(&str) -> Option<String>) -> Self {
        self.recovery_post_enabled = lookup("OTERYN_REFUNDS_ENABLED").as_deref() == Some("true");
        self
    }

    /// Stripe readback for existing obligations remains available when new
    /// voluntary refunds are disabled.
    pub fn configured_recovery(
        pool: PgPool,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Option<impl outbox::Cleanup> {
        let sandbox = CoinSettings::from_lookup(&lookup);
        let enabled = lookup("OTERYN_REFUNDS_ENABLED").as_deref() == Some("true");
        if sandbox.enabled {
            return enabled.then(|| {
                Self::for_checkout(pool, sandbox.environment, None).with_recovery_flags(lookup)
            });
        }
        Self::configured_stripe(pool, &lookup).map(|dispatch| dispatch.with_recovery_flags(lookup))
    }

    fn configured_stripe(pool: PgPool, lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let (settings, stripe) = StripeProvider::configured(pool.clone(), lookup)?;
        Some(Self::for_checkout(pool, settings.environment, Some(stripe)))
    }

    fn provider(&self) -> &'static str {
        if self.stripe.is_some() {
            "stripe"
        } else {
            "test"
        }
    }

    /// Requires the caller's order and payment intent aliases `o` and `p`.
    fn push_binding(&self, query: &mut QueryBuilder<Postgres>) {
        query.push(" AND o.environment=").push_bind(&self.environment)
            .push(" AND p.provider=").push_bind(self.provider())
            .push(" AND p.account_id=o.payer_account_id AND p.amount=o.minor_units AND p.currency=o.currency");
        if let Some(stripe) = &self.stripe {
            query
                .push(
                    " AND EXISTS (SELECT FROM stripe_capture_evidence c
                         JOIN stripe_checkouts s USING (order_id) WHERE ",
                )
                .push(STRIPE_CAPTURE_BINDING)
                .push(" AND c.merchant=")
                .push_bind(stripe.merchant())
                .push(")");
        }
    }

    pub(crate) fn push_checkout_binding(&self, query: &mut QueryBuilder<Postgres>) {
        query
            .push(" AND o.state='paid' AND o.code=")
            .push_bind(crate::coin::OrderState::Paid.code())
            .push(" AND NOT o.review_required AND p.state='succeeded'");
        self.push_binding(query);
    }

    pub(crate) async fn offers_checkout(
        &self,
        order: Uuid,
        payer: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let mut query = QueryBuilder::new(
            "SELECT EXISTS (SELECT FROM coin_purchase_orders o
             JOIN payment_intents p ON p.id=o.payment_intent_id WHERE o.id=",
        );
        query
            .push_bind(order)
            .push(" AND o.payer_account_id=")
            .push_bind(payer);
        self.push_checkout_binding(&mut query);
        query
            .push(")")
            .build_query_scalar()
            .fetch_one(&self.pool)
            .await
    }

    /// Keep a differently configured worker from claiming or exhausting this booking.
    pub fn push_outbox_scope(&self, query: &mut QueryBuilder<Postgres>) {
        query
            .push(" AND (j.kind<>")
            .push_bind(JOB_KIND)
            .push(
                " OR EXISTS (SELECT FROM coin_purchase_orders o
                   JOIN payment_intents p ON p.id=o.payment_intent_id WHERE ",
            )
            .push(JOB_ORDER);
        self.push_binding(query);
        query.push("))");
    }

    async fn check_binding_in(
        &self,
        tx: &mut PgConnection,
        order: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let mut query = QueryBuilder::new(
            "SELECT EXISTS (SELECT FROM coin_purchase_orders o
             JOIN payment_intents p ON p.id=o.payment_intent_id WHERE o.id=",
        );
        query.push_bind(order);
        self.push_binding(&mut query);
        query.push(")").build_query_scalar().fetch_one(tx).await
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
        if booked_in(tx, refund.order).await?.is_some() {
            return Ok(refund);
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
        let (state, account, captured_minor, captured_currency): (String, Uuid, i64, String) =
            sqlx::query_as(
                "SELECT state,account_id,amount,currency FROM payment_intents
             WHERE id=$1 AND provider=$2 AND ($3::uuid IS NULL OR account_id=$3) FOR UPDATE",
            )
            .bind(intent)
            .bind(self.provider())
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
        let coins = coins.unwrap_or(purchase.coins);
        if coins <= 0 {
            return Err(Refusal::InvalidAmount);
        }
        match booked_in(tx, purchase.id).await? {
            Some(binding) if binding == (request_id, coins) => (),
            Some(_) => return Err(Refusal::AlreadyRequested),
            None => {
                if state != "succeeded"
                    || purchase.state != "paid"
                    || purchase.review_required
                    || !self.check_binding_in(tx, purchase.id).await?
                {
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
        if job.kind != JOB_KIND || job.payload.len() > 1024 {
            return Err(Error::InvalidInput);
        }
        let refund: Refund = serde_json::from_str(&job.payload).map_err(|_| Error::InvalidInput)?;
        self.deliver_refund(&refund, StripePost::Retry).await
    }

    async fn deliver_refund(&self, refund: &Refund, post: StripePost) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let purchase = lock_delivery_in(&mut tx, refund, &self.environment).await?;
        if payout_in(&mut tx, refund.request_id).await?.is_some() {
            return Ok(());
        }
        if !self.check_binding_in(&mut tx, purchase.id).await? {
            return Err(Error::Unavailable);
        }
        let send = purchase.state == "paid" && !purchase.review_required;
        let mut tagged = true;
        let mut may_post = send && !matches!(post, StripePost::ReadOnly);
        if self.stripe.is_some() {
            // Only normal delivery can retry a prior POST within the key
            // window. Preserve the original metadata for historical attempts.
            let attempted: Option<(bool, bool)> = sqlx::query_as(
                "SELECT created_at > clock_timestamp() - interval '23 hours',
                        COALESCE(after->>'tagged' = 'true',false)
                 FROM audit_log WHERE request_id=$1 AND action='coin_purchase.refund_attempted'",
            )
            .bind(refund.request_id)
            .fetch_optional(&mut *tx)
            .await?;
            match attempted {
                Some((within_window, recorded_tag)) => {
                    may_post &= matches!(post, StripePost::Retry) && within_window;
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
        let mut query = QueryBuilder::new(
            "SELECT c.capture_id,c.payment_intent,c.minor_units AS principal
             FROM stripe_capture_evidence c JOIN stripe_checkouts s USING (order_id)
             JOIN coin_purchase_orders o ON o.id=c.order_id
             JOIN payment_intents p ON p.id=o.payment_intent_id
             WHERE p.provider='stripe' AND ",
        );
        let capture: RefundReadback = query
            .push(STRIPE_CAPTURE_BINDING)
            .push(" AND o.id=")
            .push_bind(refund.order)
            .push(" AND p.id=")
            .push_bind(refund.intent)
            .push(" AND o.environment=")
            .push_bind(&self.environment)
            .push(" AND c.merchant=")
            .push_bind(stripe.merchant())
            .build_query_as()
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
                .apply_refund_readback(capture, refunded, refund, outcome)
                .await?;
            // A replay may have been acknowledged after another delivery
            // settled the order. The booking still needs a durable disposition.
            let mut connection = self.pool.acquire().await?;
            if payout_in(&mut connection, refund.request_id)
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
        if payout_in(&mut tx, refund.request_id).await?.is_none() {
            settle_in(&mut tx, &purchase, refund, outcome).await?;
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
    if booked_in(tx, purchase.id).await? != Some((refund.request_id, refund.coins))
        || refund.amount.currency != purchase.currency
        || proportional_amount(purchase.coins, purchase.minor_units, refund.coins)
            .map_err(|_| Error::InvalidInput)?
            != refund.amount.minor_units
    {
        return Err(Error::InvalidInput);
    }
    Ok(purchase)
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
    absorbed: bool,
    prior_capture_refunded_minor: i64,
}

async fn payout_in(tx: &mut PgConnection, request: Uuid) -> Result<Option<Payout>, sqlx::Error> {
    sqlx::query_as(
        "SELECT action='coin_purchase.refund_dispatched' AS paid,
                action='coin_purchase.refund_superseded' AS absorbed,
                COALESCE((after->>'prior_capture_refunded_minor')::bigint,0) AS prior_capture_refunded_minor
         FROM audit_log WHERE request_id=$1
         AND action IN ('coin_purchase.refund_dispatched','coin_purchase.refund_refused','coin_purchase.refund_superseded')",
    )
    .bind(request)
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
        sqlx::query(
            "INSERT INTO coin_purchase_reversals(id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,outcome)
             SELECT $2,$3,$4,'refund',provider,$5,$6,$6,'debited' FROM payment_intents WHERE id=$1",
        ).bind(refund.intent).bind(refund.request_id).bind(refund.order).bind(purchase.payer_account_id)
            .bind(format!("refund-policy:{}", refund.request_id)).bind(refund.coins).execute(&mut **tx).await?;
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
    match payout_in(tx, request).await? {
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
        let attempted: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM audit_log WHERE request_id=$1
                           AND action='coin_purchase.refund_attempted')",
        )
        .bind(request_id)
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
    let purchase = lock_delivery_in(tx, &refund, &environment).await?;
    settle_in(tx, &purchase, &refund, outcome).await?;
    Ok(true)
}

impl outbox::Cleanup for Dispatch {
    fn clean(&self) -> outbox::CleanupFuture<'_> {
        Box::pin(async { self.recover_due().await.map_err(|error| error.to_string()) })
    }
}

impl Dispatch {
    async fn recover_due(&self) -> Result<(), Error> {
        if self.stripe.is_none() && !self.recovery_post_enabled {
            return Ok(());
        }
        // Reserve the original row until the backoff expires. An expired
        // running row becomes pending (or dead on its final attempt), which
        // fences its previous lease without consuming another payout attempt.
        let mut query = QueryBuilder::new(
            "WITH due AS (
                 SELECT j.id,o.id AS order_id FROM outbox j
                 JOIN coin_purchase_orders o ON ",
        );
        query
            .push(JOB_ORDER)
            .push(
                " JOIN payment_intents p ON p.id=o.payment_intent_id
                    CROSS JOIN LATERAL (SELECT CASE WHEN pg_input_is_valid(j.payload->>'request_id','uuid')
                              THEN (j.payload->>'request_id')::uuid END AS request_id) booking
                    LEFT JOIN wallet_incoming_capacity w ON w.account_id=o.payer_account_id
                      AND w.id=booking.request_id
                    WHERE j.kind=",
            )
            .push_bind(JOB_KIND)
            .push(" AND j.run_after<=statement_timestamp() AND (j.state='dead'");
        if self.stripe.is_some() && !self.recovery_post_enabled {
            query.push(
                " OR ((j.state='pending' OR
                               (j.state='running' AND j.leased_until<=statement_timestamp()))
                         AND EXISTS (SELECT FROM audit_log a
                                     WHERE a.request_id=booking.request_id
                                       AND a.action='coin_purchase.refund_attempted'))",
            );
        }
        // Capacity identifies an unsettled booking. Also acknowledge a payout
        // if a worker stopped after committing settlement but before finishing
        // the outbox row.
        query.push(") AND (w.id IS NOT NULL OR EXISTS (
                     SELECT FROM audit_log a WHERE a.request_id=booking.request_id
                       AND a.action IN ('coin_purchase.refund_dispatched',
                                        'coin_purchase.refund_refused','coin_purchase.refund_superseded')))");
        self.push_binding(&mut query);
        query.push(" ORDER BY j.run_after,j.id LIMIT 1 FOR UPDATE OF j SKIP LOCKED
             )
             UPDATE outbox j SET run_after=statement_timestamp()+interval '5 minutes',
               state=CASE WHEN j.state='dead' OR j.attempts>=j.max_attempts THEN 'dead' ELSE 'pending' END,
               leased_until=NULL, updated_at=statement_timestamp()
             FROM due WHERE j.id=due.id
             RETURNING j.id,due.order_id,j.payload::text,j.state,j.attempts,j.run_after");
        let job: Option<(Uuid, Uuid, String, String, i32, outbox::OffsetDateTime)> =
            query.build_query_as().fetch_optional(&self.pool).await?;
        let Some((job, order, payload, state, attempts, reserved_until)) = job else {
            return Ok(());
        };
        if payload.len() > 1024 {
            return Err(Error::InvalidInput);
        }
        let refund: Refund = serde_json::from_str(&payload).map_err(|_| Error::InvalidInput)?;
        if refund.order != order {
            return Err(Error::InvalidInput);
        }
        let post = if self.recovery_post_enabled {
            StripePost::FirstAttempt
        } else {
            StripePost::ReadOnly
        };
        self.deliver_refund(&refund, post).await?;
        let acknowledged = sqlx::query(
            "UPDATE outbox SET state='done',last_error=NULL,updated_at=now()
                     WHERE id=$1 AND state=$2 AND attempts=$3 AND run_after=$4 AND run_after>now()",
        )
        .bind(job)
        .bind(state)
        .bind(attempts)
        .bind(reserved_until)
        .execute(&self.pool)
        .await?
        .rows_affected()
            == 1;
        if !acknowledged {
            return Err(Error::Unavailable);
        }
        Ok(())
    }
}
