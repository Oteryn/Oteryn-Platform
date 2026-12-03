//! Exact-lot eligibility, durable dispatch and settlement for voluntary refunds.
use crate::{
    Amount, Error,
    coin::CoinSettings,
    coin_store::audit_order,
    stripe::{RefundOutcome, StripeProvider},
};
use oteryn_db::outbox::{self, Job};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};

use std::time::{Duration, Instant};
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

pub(crate) fn booking_enabled(lookup: impl Fn(&str) -> Option<String>) -> bool {
    lookup("OTERYN_PAYMENTS_ENABLED").as_deref() == Some("true")
        && lookup("OTERYN_REFUNDS_ENABLED").as_deref() == Some("true")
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
    post_enabled: bool,
}

#[derive(Debug)]
struct Recovery {
    dispatch: Dispatch,
    allow_post: bool,
}

impl outbox::Cleanup for Recovery {
    fn clean(&self) -> outbox::CleanupFuture<'_> {
        Box::pin(async {
            self.dispatch
                .recover_due(self.allow_post)
                .await
                .map_err(|error| error.to_string())
        })
    }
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
            post_enabled: true,
        }
    }

    pub fn configured(pool: PgPool, lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        if !booking_enabled(&lookup) {
            return None;
        }
        Self::configured_delivery(pool, lookup)
    }

    /// Dispatch already booked jobs independently of the new-booking fence.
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

    #[cfg(test)]
    pub(crate) fn with_recovery_flags(mut self, lookup: impl Fn(&str) -> Option<String>) -> Self {
        self.post_enabled = lookup("OTERYN_REFUNDS_ENABLED").as_deref() == Some("true");
        self
    }

    /// Existing jobs can settle even when new voluntary refunds are disabled.
    pub fn configured_recovery(
        pool: PgPool,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Option<impl outbox::Cleanup> {
        let allow_post = lookup("OTERYN_REFUNDS_ENABLED").as_deref() == Some("true");
        let sandbox = CoinSettings::from_lookup(&lookup);
        let dispatch = if sandbox.enabled {
            Self::for_checkout(pool, sandbox.environment, None)
        } else {
            Self::configured_stripe(pool, lookup)?
        };
        Some(dispatch.recovery(allow_post))
    }

    pub(crate) fn recovery(self, allow_post: bool) -> impl outbox::Cleanup {
        Recovery {
            dispatch: self,
            allow_post,
        }
    }

    fn provider(&self) -> &'static str {
        if self.stripe.is_some() {
            "stripe"
        } else {
            "test"
        }
    }

    fn configured_stripe(pool: PgPool, lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let post_enabled = lookup("OTERYN_REFUNDS_ENABLED").as_deref() == Some("true");
        let (settings, stripe) = StripeProvider::configured(pool.clone(), lookup)?;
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
        .bind(self.provider())
        .bind(self.stripe.as_ref().and_then(StripeProvider::merchant))
        .fetch_all(db)
        .await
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

    fn binding(&self) -> (&str, &str) {
        (self.provider(), &self.environment)
    }

    async fn prepare_in(
        &self,
        tx: &mut PgConnection,
        intent: Uuid,
        request_id: Uuid,
        coins: Option<i64>,
        payer: Option<Uuid>,
    ) -> Result<Refund, Refusal> {
        let (provider, environment) = self.binding();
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
        .bind(environment)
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
                if state != "succeeded" || purchase.state != "paid" || purchase.review_required {
                    return Err(Refusal::UnavailablePurchase);
                }
                if self
                    .bound_orders(&mut *tx, &[purchase.id])
                    .await?
                    .is_empty()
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
        if job.kind != JOB_KIND {
            return Err(Error::InvalidInput);
        }
        let refund = Refund::from_payload(&job.payload)?;
        self.dispatch_refund(&refund, true).await
    }

    async fn dispatch_refund(
        &self,
        refund: &Refund,
        readback_on_failure: bool,
    ) -> Result<(), Error> {
        // Use a monotonic deadline anchored before the database clock read.
        let started = Instant::now();
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let purchase =
            lock_delivery_in(&mut tx, refund, &self.environment, self.provider()).await?;
        if payout_in(&mut tx, refund.order, refund.request_id)
            .await?
            .is_some()
        {
            return Ok(());
        }
        let send = purchase.state == "paid" && !purchase.review_required;
        let Some(stripe) = &self.stripe else {
            if !send {
                return Err(Error::IllegalTransition);
            }
            let outcome = RefundOutcome::Paid(crate::TestProvider::refund_reference(
                refund.intent,
                &refund.amount,
            )?);
            settle_in(&mut tx, &purchase, refund, outcome).await?;
            tx.commit().await?;
            return Ok(());
        };
        // Older bookings must replay the same metadata as their first POST.
        const KEY_WINDOW_MS: i64 = 23 * 60 * 60 * 1000;
        let attempted = provider_attempt_in(&mut tx, refund).await?;
        let (remaining_ms, tagged) = match attempted {
            Some(attempted) => attempted,
            None if send && self.post_enabled => {
                audit_order(
                    &mut tx,
                    None,
                    "coin_purchase.refund_attempted",
                    &refund.order.to_string(),
                    refund.request_id,
                    Value::Null,
                    json!({"tagged": true}),
                )
                .await?;
                (KEY_WINDOW_MS, true)
            }
            None => (0, true),
        };
        tx.commit().await?;

        let mut disputed_refusal = false;
        if send
            && self.post_enabled
            && remaining_ms > 0
            && (stripe.merchant().is_none()
                || !stripe
                    .pending_dispute_loss(refund.order)
                    .await?
                    .is_some_and(|loss| loss.full_debit))
        {
            let deadline = started + Duration::from_millis(remaining_ms.min(KEY_WINDOW_MS) as u64);
            match stripe
                .refund_outcome(
                    refund.intent,
                    &refund.amount,
                    tagged.then_some(refund.request_id),
                    Some(deadline),
                )
                .await
            {
                Ok(outcome) => return self.finish(refund, outcome).await,
                Err(error) => disputed_refusal = matches!(error, Error::StripeChargeDisputed),
            }
        }
        if (readback_on_failure || disputed_refusal)
            && self
                .recover_stripe(stripe, refund, tagged, disputed_refusal)
                .await?
        {
            return Ok(());
        }
        Err(Error::Unavailable)
    }

    /// True only when provider evidence has produced a durable disposition.
    async fn recover_stripe(
        &self,
        stripe: &StripeProvider,
        refund: &Refund,
        tagged: bool,
        disputed_refusal: bool,
    ) -> Result<bool, Error> {
        let mut connection = self.pool.acquire().await?;
        let capture = stripe
            .refund_capture_in(&mut connection, refund.order, refund.intent)
            .await?
            .ok_or(Error::Unavailable)?;
        drop(connection);
        let loss = stripe.pending_dispute_loss(refund.order).await?;
        // A proved full dispute has returned the entire principal through the
        // dispute process. An exhaustive authenticated list must still show
        // no payout before we can absorb the booked debit into that loss.
        let no_payout = match &loss {
            Some(loss) if loss.full_debit => Some(RefundOutcome::Superseded(loss.event_id.clone())),
            _ if disputed_refusal => Some(RefundOutcome::Refused("stripe:charge_disputed".into())),
            _ => None,
        };
        let (refunded, Some(outcome)) = stripe
            .read_refund(&capture, refund, tagged, no_payout.as_ref())
            .await?
        else {
            return Ok(false);
        };
        let payout_minor = if matches!(outcome, RefundOutcome::Paid(_)) {
            refund.amount.minor_units
        } else {
            0
        };
        // Settle proved reversals and the booking atomically in the journal.
        if refunded == capture.principal || refunded > payout_minor {
            stripe
                .apply_refund_readback(capture, refunded, refund, outcome)
                .await?;
        } else if let Some(loss) = loss
            && !matches!(outcome, RefundOutcome::Paid(_))
        {
            let outcome = if loss.full_debit {
                RefundOutcome::Superseded(loss.event_id.clone())
            } else {
                outcome
            };
            stripe
                .apply_dispute_refund_readback(&loss.event_id, refund, outcome)
                .await?;
        } else {
            self.finish(refund, outcome).await?;
        }
        let mut connection = self.pool.acquire().await?;
        if payout_in(&mut connection, refund.order, refund.request_id)
            .await?
            .is_none()
        {
            return Err(Error::Unavailable);
        }
        Ok(true)
    }

    async fn finish(&self, refund: &Refund, outcome: RefundOutcome) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let purchase =
            lock_delivery_in(&mut tx, refund, &self.environment, self.provider()).await?;
        if payout_in(&mut tx, refund.order, refund.request_id)
            .await?
            .is_none()
        {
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

async fn lock_delivery_in(
    tx: &mut PgConnection,
    refund: &Refund,
    environment: &str,
    provider: &str,
) -> Result<Purchase, Error> {
    let intent: Uuid =
        sqlx::query_scalar("SELECT id FROM payment_intents WHERE id=$1 AND provider=$2 FOR UPDATE")
            .bind(refund.intent)
            .bind(provider)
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

async fn payout_in(
    tx: &mut PgConnection,
    order: Uuid,
    request: Uuid,
) -> Result<Option<Payout>, sqlx::Error> {
    sqlx::query_as(
        "SELECT action='coin_purchase.refund_dispatched' AS paid,
                action='coin_purchase.refund_superseded' AS absorbed,
                COALESCE((after->>'prior_capture_refunded_minor')::bigint,0) AS prior_capture_refunded_minor
         FROM audit_log WHERE request_id=$1 AND target=$2
         AND action IN ('coin_purchase.refund_dispatched','coin_purchase.refund_refused','coin_purchase.refund_superseded')",
    )
    .bind(request)
    .bind(order.to_string())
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
    // Provider principal determines the terminal state. The Wallet has
    // already booked the exact lot debit for the voluntary part.
    let full =
        paid && refund.amount.minor_units == purchase.minor_units - prior_capture_refunded_minor;
    // A prior capture reversal already supplied the order's custody record.
    if full && purchase.coins == refund.coins {
        sqlx::query(
            "INSERT INTO coin_purchase_reversals(id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,outcome)
             SELECT $2,$3,$4,'refund',provider,$5,$6,$6,'debited' FROM payment_intents WHERE id=$1",
        ).bind(refund.intent).bind(refund.request_id).bind(refund.order).bind(purchase.payer_account_id)
            .bind(format!("refund-policy:{}", refund.request_id)).bind(refund.coins).execute(&mut **tx).await?;
    }
    if full {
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
    match payout_in(tx, order, request).await? {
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

const DISPUTE_PAYOUT_EVIDENCE: &str = "coin_purchase.dispute_refund_readback";

/// Retain authenticated no-payout evidence if the signed loss still has to
/// wait for game settlement. Only applying that exact loss settles the debit.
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
    lock_delivery_in(&mut tx, refund, environment, "stripe").await?;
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
    let purchase = lock_delivery_in(tx, &refund, &environment, "stripe").await?;
    settle_in(tx, &purchase, &refund, outcome).await?;
    Ok(true)
}

impl outbox::Cleanup for Dispatch {
    fn clean(&self) -> outbox::CleanupFuture<'_> {
        Box::pin(async {
            self.recover_due(self.post_enabled)
                .await
                .map_err(|error| error.to_string())
        })
    }
}

impl Dispatch {
    async fn recover_due(&self, allow_post: bool) -> Result<(), Error> {
        let merchant = self.stripe.as_ref().and_then(StripeProvider::merchant);
        // While dispatch is disabled, claim pending and expired leases directly.
        // Throttle recovery without resetting the ordinary delivery attempts.
        let job: Option<(Uuid, String, String, i32, outbox::OffsetDateTime)> = sqlx::query_as(
            "WITH due AS (
                 SELECT j.id,o.id AS order_id FROM outbox j
                 JOIN coin_purchase_orders o ON o.id::text=j.idempotency_key
                 JOIN payment_intents i ON i.id=o.payment_intent_id
                 WHERE j.kind=$1 AND j.run_after<=clock_timestamp()
                   AND (j.state='dead' OR (NOT $5 AND (j.state='pending'
                        OR (j.state='running' AND j.leased_until<=clock_timestamp()))))
                   AND o.environment=$2 AND i.provider=$3
                    AND o.id::text=j.payload->>'order'
                    AND o.payment_intent_id::text=j.payload->>'intent'
                   AND (i.provider='test' OR EXISTS (
                       SELECT FROM stripe_capture_evidence c
                       WHERE c.order_id=o.id AND c.environment=$2 AND c.merchant=$4
                   ))
                 ORDER BY j.run_after,j.id LIMIT 1 FOR UPDATE OF j SKIP LOCKED
             )
             UPDATE outbox j SET run_after=clock_timestamp()+interval '5 minutes',
                 state=CASE WHEN j.attempts>=j.max_attempts THEN 'dead'
                            WHEN j.state='running' THEN 'pending' ELSE j.state END,
                 leased_until=NULL,updated_at=now()
             FROM due WHERE j.id=due.id
             RETURNING j.id,j.idempotency_key,j.payload::text,j.attempts,j.run_after",
        )
        .bind(JOB_KIND)
        .bind(&self.environment)
        .bind(self.provider())
        .bind(merchant)
        .bind(allow_post)
        .fetch_optional(&self.pool)
        .await?;
        let Some((job, order_key, payload, attempts, retry_at)) = job else {
            return Ok(());
        };
        let refund = Refund::from_payload(&payload)?;
        if order_key != refund.order.to_string() {
            return Err(Error::InvalidInput);
        }
        if let Some(stripe) = &self.stripe {
            let mut tx = self.pool.begin().await?;
            oteryn_db::mutation_budget(&mut tx).await?;
            lock_delivery_in(&mut tx, &refund, &self.environment, self.provider()).await?;
            let settled = payout_in(&mut tx, refund.order, refund.request_id)
                .await?
                .is_some();
            let attempt = provider_attempt_in(&mut tx, &refund).await?;
            tx.commit().await?;
            let tagged = attempt.is_none_or(|(_, tagged)| tagged);
            if !settled && allow_post && attempt.is_none() {
                // This booking has never made a provider request. A dead job
                // can issue its first POST using the same booking and budget.
                self.dispatch_refund(&refund, true).await?;
            } else if !settled && !self.recover_stripe(stripe, &refund, tagged, false).await? {
                if let Some((remaining_ms, _)) = attempt
                    && remaining_ms <= 0
                {
                    sqlx::query(
                        "UPDATE outbox SET last_error='Stripe refund unconfirmed after idempotency window',
                             updated_at=now()
                         WHERE id=$1 AND attempts=$2 AND run_after=$3 AND state='dead'
                           AND last_error IS DISTINCT FROM 'Stripe refund unconfirmed after idempotency window'",
                    )
                    .bind(job)
                    .bind(attempts)
                    .bind(retry_at)
                    .execute(&self.pool)
                    .await?;
                    return Ok(());
                }
                if !allow_post {
                    return Err(Error::Unavailable);
                }
                // Delivery rechecks the booking and enforces the original key
                // deadline and metadata before any POST.
                self.dispatch_refund(&refund, false).await?;
            }
        } else {
            self.dispatch_refund(&refund, false).await?;
        }
        sqlx::query(
            "UPDATE outbox SET state='done',last_error=NULL,leased_until=NULL,updated_at=now()
             WHERE id=$1 AND attempts=$2 AND run_after=$3 AND state IN ('dead','pending')",
        )
        .bind(job)
        .bind(attempts)
        .bind(retry_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}
