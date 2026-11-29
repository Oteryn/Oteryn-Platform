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
pub(crate) const QUEUED_CODE: &str = "COIN_ORDER_REFUND_QUEUED";
pub(crate) const REFUSED_CODE: &str = "COIN_ORDER_REFUND_REFUSED";
pub(crate) const PARTIAL_CODE: &str = "COIN_ORDER_PARTIALLY_REFUNDED";

#[derive(Clone, Debug)]
pub struct Dispatch {
    pool: PgPool,
    environment: String,
    stripe: Option<StripeProvider>,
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
        if job.kind != JOB_KIND || job.payload.len() > 1024 {
            return Err(Error::InvalidInput);
        }
        let refund: Refund = serde_json::from_str(&job.payload).map_err(|_| Error::InvalidInput)?;
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let purchase = lock_delivery_in(&mut tx, &refund, &self.environment).await?;
        if payout_in(&mut tx, refund.request_id).await?.is_some() {
            return Ok(());
        }
        if purchase.state != "paid" || purchase.review_required {
            return Err(Error::IllegalTransition);
        }
        if self.stripe.is_some() {
            // Anchor retries to the first possible provider request.
            let safe: Option<bool> = sqlx::query_scalar(
                "SELECT created_at > clock_timestamp() - interval '23 hours' FROM audit_log
                 WHERE request_id=$1 AND action='coin_purchase.refund_attempted'",
            )
            .bind(refund.request_id)
            .fetch_optional(&mut *tx)
            .await?;
            match safe {
                Some(false) => return Err(Error::Unavailable),
                Some(true) => (),
                None => {
                    audit_order(
                        &mut tx,
                        None,
                        "coin_purchase.refund_attempted",
                        &refund.order.to_string(),
                        refund.request_id,
                        Value::Null,
                        Value::Null,
                    )
                    .await?
                }
            }
        }
        tx.commit().await?;

        let outcome = match &self.stripe {
            Some(stripe) => stripe.refund_outcome(refund.intent, &refund.amount).await?,
            None => RefundOutcome::Paid(crate::TestProvider::refund_reference(
                refund.intent,
                &refund.amount,
            )?),
        };

        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let purchase = lock_delivery_in(&mut tx, &refund, &self.environment).await?;
        if payout_in(&mut tx, refund.request_id).await?.is_none() {
            settle_in(&mut tx, &purchase, &refund, outcome).await?;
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
    prior_capture_refunded_minor: i64,
}

async fn payout_in(tx: &mut PgConnection, request: Uuid) -> Result<Option<Payout>, sqlx::Error> {
    sqlx::query_as(
        "SELECT action='coin_purchase.refund_dispatched' AS paid,
                COALESCE((after->>'prior_capture_refunded_minor')::bigint,0) AS prior_capture_refunded_minor
         FROM audit_log WHERE request_id=$1
         AND action IN ('coin_purchase.refund_dispatched','coin_purchase.refund_refused')",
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
    let (reference, paid) = match outcome {
        RefundOutcome::Paid(reference) => (reference, true),
        RefundOutcome::Refused(reference) => (reference, false),
    };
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
        !paid,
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
        if paid {
            "coin_purchase.refund_dispatched"
        } else {
            "coin_purchase.refund_refused"
        },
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
        Some(payout) if payout.paid => Ok(PaidRefund {
            coins,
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
