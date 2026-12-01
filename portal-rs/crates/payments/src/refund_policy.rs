//! Exact-lot eligibility, durable dispatch and settlement for voluntary refunds.
use crate::{
    Amount, Error,
    coin::CoinSettings,
    coin_store::audit_order,
    stripe::{RefundHistory, RefundOutcome, RefundReadback, StripeProvider},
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
const RETRY_WINDOW_EXPIRED: &str =
    "Stripe refund retry window expired; operator reconciliation required";

#[derive(Clone, Debug)]
pub struct Dispatch {
    pool: PgPool,
    environment: String,
    stripe: Option<StripeProvider>,
}

enum Posting {
    Retry,
    FirstAttempt,
    RecordedAttempt,
}

#[derive(Debug)]
struct Recovery {
    dispatch: Dispatch,
    allow_post: bool,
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

    /// Stripe readback remains available when new voluntary refunds are disabled.
    /// Sandbox recovery shares the flag for simulated refunds.
    pub fn configured_recovery(
        pool: PgPool,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Option<impl outbox::Cleanup> {
        let allow_post = lookup("OTERYN_REFUNDS_ENABLED").as_deref() == Some("true");
        let sandbox = CoinSettings::from_lookup(&lookup);
        if sandbox.enabled {
            return allow_post
                .then(|| Self::for_checkout(pool, sandbox.environment, None).recovery(true));
        }
        Self::configured_stripe(pool, lookup).map(|dispatch| dispatch.recovery(allow_post))
    }

    pub(crate) fn recovery(self, allow_post: bool) -> impl outbox::Cleanup {
        Recovery {
            dispatch: self,
            allow_post,
        }
    }

    fn configured_stripe(pool: PgPool, lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let (settings, stripe) = StripeProvider::configured_settlement(pool.clone(), lookup)?;
        Some(Self {
            pool,
            environment: settings.environment,
            stripe: Some(stripe),
        })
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
        if refund.coins == 0 {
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
            let booked: Option<Uuid> = sqlx::query_scalar(
                "SELECT request_id FROM stripe_pre_credit_refunds WHERE order_id=$1",
            )
            .bind(purchase.id)
            .fetch_optional(&mut *tx)
            .await?;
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
        let booked = match booked_in(tx, purchase.id).await? {
            Some(binding) if binding == (request_id, coins) => true,
            Some(_) => return Err(Refusal::AlreadyRequested),
            None => {
                if state != "succeeded" || purchase.state != "paid" || purchase.review_required {
                    return Err(Refusal::UnavailablePurchase);
                }
                check_in(tx, purchase.payer_account_id, purchase.id, coins).await?;
                if let Some(merchant) = self.stripe.as_ref().and_then(StripeProvider::merchant)
                    && capture_dispute_open(tx, purchase.id, merchant).await?
                {
                    return Err(Refusal::UnavailablePurchase);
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
        if job.kind != JOB_KIND {
            return Err(Error::InvalidInput);
        }
        let refund = Refund::from_payload(&job.payload)?;
        self.deliver_refund(&refund, Posting::Retry).await
    }

    async fn deliver_refund(&self, refund: &Refund, posting: Posting) -> Result<(), Error> {
        let mut history_checked = false;
        let (stripe, may_post, tagged) = loop {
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
            let dispute_open = if let Some(merchant) = merchant {
                sqlx::query(
                    "SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE",
                )
                .bind(purchase.payer_account_id)
                .execute(&mut *tx)
                .await?;
                capture_dispute_open(&mut tx, refund.order, merchant).await?
            } else {
                false
            };
            let send = !dispute_open
                && if refund.coins == 0 {
                    let merchant = self
                        .stripe
                        .as_ref()
                        .and_then(StripeProvider::merchant)
                        .ok_or(Error::Disabled)?;
                    verified_pre_credit(&mut tx, refund.order, merchant).await?
                } else {
                    purchase.state == "paid" && !purchase.review_required
                };
            let Some(stripe) = &self.stripe else {
                let reference =
                    crate::TestProvider::refund_reference(refund.intent, &refund.amount)?;
                let outcome = if send {
                    RefundOutcome::Paid(reference)
                } else if matches!(posting, Posting::FirstAttempt) {
                    // The sandbox has no remote payout to reconcile. Release the
                    // booking and restore the lot if it is no longer deliverable.
                    RefundOutcome::Refused(reference)
                } else {
                    return Err(Error::IllegalTransition);
                };
                settle_in(&mut tx, &purchase, refund, outcome).await?;
                tx.commit().await?;
                return Ok(());
            };
            let mut tagged = true;
            let mut may_post = send;
            // Preserve the exact POST for attempts created before tagging was
            // introduced. An expired key authorizes only provider reads.
            match recorded_attempt_in(&mut tx, refund.request_id).await? {
                Some((within_window, recorded_tag)) => {
                    may_post &= within_window && !matches!(posting, Posting::FirstAttempt);
                    tagged = recorded_tag;
                }
                None if matches!(posting, Posting::RecordedAttempt) => {
                    // Recovery must use the original attempt clock, even if
                    // the marker disappears between readback and delivery.
                    return Err(Error::Unavailable);
                }
                None if may_post => {
                    // The booking can outlive a restored database's attempt marker.
                    // Read all provider refunds before starting a fresh POST clock.
                    if let Some(capture) = capture.filter(|_| !history_checked) {
                        let booking_tagged = booking_uses_tag(&mut tx, refund).await?;
                        tx.commit().await?;
                        match stripe
                            .read_refund(&capture, refund, booking_tagged, None)
                            .await?
                        {
                            RefundHistory::Resolved(refunded, outcome) => {
                                return self
                                    .settle_stripe_readback(
                                        stripe, capture, refund, refunded, outcome,
                                    )
                                    .await;
                            }
                            RefundHistory::Ambiguous => return Err(Error::Unavailable),
                            RefundHistory::Unresolved => {}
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
            tx.commit().await?;

            break (stripe, may_post, tagged);
        };

        if !may_post {
            return self.recover_stripe(stripe, refund, tagged).await;
        }
        let outcome = match stripe
            .refund_outcome(
                refund.intent,
                &refund.amount,
                Some(refund.request_id),
                tagged,
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(_) => return self.recover_stripe(stripe, refund, tagged).await,
        };
        self.finish(refund, outcome).await
    }

    async fn recover_stripe(
        &self,
        stripe: &StripeProvider,
        refund: &Refund,
        tagged: bool,
    ) -> Result<(), Error> {
        let mut db = self.pool.acquire().await?;
        let capture = self.bound_capture(&mut db, stripe, refund).await?;
        drop(db);
        let RefundHistory::Resolved(refunded, outcome) =
            stripe.read_refund(&capture, refund, tagged, None).await?
        else {
            return Err(Error::Unavailable);
        };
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

async fn recorded_attempt_in(
    tx: &mut PgConnection,
    request: Uuid,
) -> Result<Option<(bool, bool)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT created_at > clock_timestamp() - interval '23 hours',
                COALESCE((after->>'tagged')::bool,false)
         FROM audit_log WHERE request_id=$1 AND action='coin_purchase.refund_attempted'",
    )
    .bind(request)
    .fetch_optional(tx)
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
        "SELECT id,payer_account_id,coins,minor_units,currency,state,review_required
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

/// The payer Wallet lock precedes the financial evidence fence, as in intake.
async fn capture_dispute_open(
    tx: &mut PgConnection,
    order: Uuid,
    merchant: &str,
) -> Result<bool, sqlx::Error> {
    let capture: Option<(String, String, String, String, i64)> = sqlx::query_as(
        "SELECT payment_intent,capture_id,environment,currency,minor_units
         FROM stripe_capture_evidence WHERE order_id=$1 AND merchant=$2",
    )
    .bind(order)
    .bind(merchant)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((intent, capture, environment, currency, principal)) = capture else {
        return Ok(true);
    };
    crate::stripe::lock_financial_evidence(tx, &intent).await?;
    sqlx::query_scalar(
        "WITH revisions AS (
             SELECT dispute_id,status,provider_time,event_id
             FROM stripe_dispute_revisions
             WHERE order_id=$1 AND capture_id=$2 AND environment=$3 AND merchant=$4
             UNION ALL
             SELECT d->>'id',d->>'status',to_timestamp((d->>'timestamp')::double precision),e.event_id
             FROM stripe_verified_events e
             CROSS JOIN LATERAL (SELECT e.effect->'action'->'Dispute' AS d) effect
             WHERE e.environment=$3 AND e.merchant=$4 AND e.outcome='pending'
               AND e.effect->>'payment_intent'=$5 AND d->>'capture'=$2
               AND d->>'status' IN ('open','inquiry')
               AND e.effect->'amount'->>'currency'=$6
               AND (e.effect->'amount'->>'minor_units')::bigint BETWEEN 1 AND $7
         ), latest AS (
             SELECT DISTINCT ON (dispute_id) status FROM revisions
             ORDER BY dispute_id,provider_time DESC,
                      (status IN ('won','lost','withdrawn','prevented')) DESC,event_id
         )
         SELECT EXISTS (SELECT FROM latest WHERE status IN ('open','inquiry'))",
    )
    .bind(order)
    .bind(capture)
    .bind(environment)
    .bind(merchant)
    .bind(intent)
    .bind(currency)
    .bind(principal)
    .fetch_one(tx)
    .await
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
    // The incremental reversal may already have settled the capture under
    // these same locks. Close the booking without rewriting the order or journal.
    let already_reversed = if matches!(purchase.state.as_str(), "refunded" | "chargeback") {
        sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT FROM coin_purchase_orders o
                 JOIN payment_intents i ON i.id=o.payment_intent_id
                 JOIN coin_capture_reversals r ON r.order_id=o.id
                 WHERE o.id=$1 AND o.receipt_id IS NULL AND i.state=o.state
                   AND r.phase='refund' AND r.minor_units=o.minor_units
             )",
        )
        .bind(refund.order)
        .fetch_one(&mut *tx)
        .await?
    } else {
        false
    };
    if disposition != "refused" && !already_reversed {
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
        .bind(refund.request_id)
        .bind(refund.order)
        .bind(purchase.payer_account_id)
        .bind(format!("refund-policy:{}", refund.request_id))
        .bind(purchase.coins)
        .execute(&mut *tx)
        .await?;
    } else if disposition == "refused" {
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
    sqlx::query("UPDATE stripe_pre_credit_refunds SET outcome=$2 WHERE order_id=$1")
        .bind(refund.order)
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
    absorbed: bool,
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
                action='coin_purchase.refund_superseded' AS absorbed,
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
        sqlx::query(
            "INSERT INTO coin_purchase_reversals(id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,outcome)
             SELECT $2,$3,$4,'refund',provider,$5,$6,$6,'debited' FROM payment_intents WHERE id=$1",
        ).bind(refund.intent).bind(refund.request_id).bind(refund.order).bind(purchase.payer_account_id)
            .bind(format!("refund-policy:{}", refund.request_id)).bind(refund.coins).execute(&mut **tx).await?;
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
            minor_units: payout.minor_units,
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
    sqlx::query(
        "SELECT id FROM coin_purchase_orders WHERE id=$1 AND payment_intent_id=$2 FOR UPDATE",
    )
    .bind(order)
    .bind(intent)
    .fetch_one(&mut *tx)
    .await?;
    Ok(paid_refund_in(tx, order).await?.minor_units)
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
    let purchase = lock_delivery_in(tx, &refund, &environment, None).await?;
    settle_in(tx, &purchase, &refund, outcome).await?;
    Ok(true)
}

impl outbox::Cleanup for Dispatch {
    fn clean(&self) -> outbox::CleanupFuture<'_> {
        Box::pin(async {
            self.recover_dead(false)
                .await
                .map_err(|error| error.to_string())
        })
    }
}

impl outbox::Cleanup for Recovery {
    fn clean(&self) -> outbox::CleanupFuture<'_> {
        Box::pin(async {
            self.dispatch
                .recover_dead(self.allow_post)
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

    async fn recover_dead(&self, allow_post: bool) -> Result<(), Error> {
        if self.stripe.is_none() && !allow_post {
            return Ok(());
        }
        // Retire an expired final lease even when the worker's delivery filter
        // excludes refunds. Throttle recovery without resetting attempts.
        let job: Option<(Uuid, String, String)> = sqlx::query_as(
            "WITH due AS (
                 SELECT j.id FROM outbox j
                 JOIN coin_purchase_orders o ON o.id=CASE WHEN pg_input_is_valid(j.idempotency_key,'uuid')
                                                        THEN j.idempotency_key::uuid END
                 JOIN payment_intents i ON i.id=o.payment_intent_id
                 WHERE j.kind=$1 AND j.run_after<=clock_timestamp()
                   AND (j.state='dead' OR (j.state='running' AND j.attempts>=j.max_attempts
                                          AND j.leased_until<=clock_timestamp()))
                   AND j.payload->>'order'=j.idempotency_key
                   AND o.environment=$2 AND i.provider=$4
                   AND ($3::text IS NULL OR EXISTS (
                       SELECT FROM stripe_capture_evidence c
                       WHERE c.order_id=o.id AND c.environment=$2 AND c.merchant=$3))
                   AND (EXISTS (SELECT FROM audit_log a WHERE a.target=o.id::text
                               AND a.request_id=CASE WHEN pg_input_is_valid(j.payload->>'request_id','uuid')
                                   THEN (j.payload->>'request_id')::uuid END
                               AND a.action IN ('coin_purchase.refund_dispatched',
                                   'coin_purchase.refund_refused','coin_purchase.refund_superseded'))
                        OR EXISTS (SELECT FROM wallet_incoming_capacity w
                               WHERE w.id::text=j.payload->>'request_id'
                                 AND w.account_id=o.payer_account_id)
                        OR EXISTS (SELECT FROM stripe_pre_credit_refunds p
                                   WHERE p.order_id=o.id AND p.outcome IS NULL))
                 ORDER BY j.run_after,j.id LIMIT 1 FOR UPDATE OF j SKIP LOCKED
             )
             UPDATE outbox j SET state='dead',leased_until=NULL,
                 last_error=CASE WHEN j.state='running' THEN 'lease expired on final attempt' ELSE j.last_error END,
                 updated_at=clock_timestamp(),run_after=clock_timestamp()+interval '5 minutes'
             FROM due WHERE j.id=due.id RETURNING j.id,j.idempotency_key,j.payload::text",
        )
        .bind(JOB_KIND)
        .bind(&self.environment)
        .bind(self.stripe.as_ref().and_then(StripeProvider::merchant))
        .bind(self.provider_name())
        .fetch_optional(&self.pool)
        .await?;
        let Some((job, order_key, payload)) = job else {
            return Ok(());
        };
        let refund = Refund::from_payload(&payload)?;
        if order_key != refund.order.to_string() {
            return Err(Error::InvalidInput);
        }
        if let Some(stripe) = &self.stripe {
            self.recover_stripe_job(job, &refund, stripe, allow_post)
                .await?;
        } else {
            self.deliver_refund(&refund, Posting::FirstAttempt).await?;
        }
        sqlx::query("UPDATE outbox SET state='done',last_error=NULL,updated_at=now() WHERE id=$1 AND state='dead'")
            .bind(job).execute(&self.pool).await?;
        Ok(())
    }

    async fn recover_stripe_job(
        &self,
        job: Uuid,
        refund: &Refund,
        stripe: &StripeProvider,
        allow_post: bool,
    ) -> Result<(), Error> {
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
        if payout_in(&mut tx, refund.order, refund.request_id)
            .await?
            .is_some()
        {
            return Ok(());
        }
        let merchant = stripe.merchant().ok_or(Error::Unavailable)?;
        sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
            .bind(purchase.payer_account_id)
            .execute(&mut *tx)
            .await?;
        let dispute_open = capture_dispute_open(&mut tx, refund.order, merchant).await?;
        let attempt = recorded_attempt_in(&mut tx, refund.request_id).await?;
        if allow_post && attempt.is_none() && !dispute_open {
            tx.commit().await?;
            return self.deliver_refund(refund, Posting::FirstAttempt).await;
        }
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
        tx.commit().await?;
        let readback = stripe
            .read_refund(&capture, refund, tagged, closed_dispute)
            .await;
        if matches!(attempt, Some((false, _)))
            && !matches!(readback, Ok(RefundHistory::Resolved(..)))
        {
            sqlx::query(
                "UPDATE outbox SET last_error=$2,updated_at=now()
                 WHERE id=$1 AND state='dead' AND last_error IS DISTINCT FROM $2",
            )
            .bind(job)
            .bind(RETRY_WINDOW_EXPIRED)
            .execute(&self.pool)
            .await?;
        }
        match readback? {
            RefundHistory::Resolved(refunded, outcome) => {
                self.settle_stripe_readback(stripe, capture, refund, refunded, outcome)
                    .await
            }
            // Only the recorded legacy POST can attribute a visible untagged
            // refund. A matching amount alone never establishes ownership.
            history @ (RefundHistory::Unresolved | RefundHistory::Ambiguous)
                if allow_post
                    && !dispute_open
                    && matches!(attempt, Some((true, _)))
                    && (!tagged || matches!(history, RefundHistory::Unresolved)) =>
            {
                self.deliver_refund(refund, Posting::RecordedAttempt).await
            }
            _ => Err(Error::Unavailable),
        }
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
