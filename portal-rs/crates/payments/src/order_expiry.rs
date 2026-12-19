//! Periodic expiry for the configured coin checkout environment.
use serde_json::{Value, json};
use sqlx::{Executor, PgConnection, PgPool, Postgres};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{Error, coin::CoinSettings, stripe::StripeProvider};

pub const JOB_KIND: &str = "payments.coin_order_expiry";
pub(crate) const CANCELLED_CODE: &str = "COIN_ORDER_CANCELLED";

/// Use the database clock and the same cutoff as the sweep. Mutation callers
/// take the order lock first so time spent waiting cannot extend the window.
pub(crate) async fn payment_admission_time<'a>(
    db: impl Executor<'a, Database = Postgres>,
    order: Uuid,
) -> Result<Option<OffsetDateTime>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT sampled.at FROM coin_purchase_orders
         CROSS JOIN (SELECT clock_timestamp() AS at) sampled
         WHERE id=$1 AND created_at > sampled.at - interval '24 hours'",
    )
    .bind(order)
    .fetch_optional(db)
    .await
}

#[derive(Debug)]
pub struct OrderExpiry {
    pool: PgPool,
    environment: String,
    stripe: Option<StripeProvider>,
}

#[derive(sqlx::FromRow)]
struct Candidate {
    id: Uuid,
    intent: Uuid,
    started: bool,
    session: Option<String>,
}

impl OrderExpiry {
    /// Expire obligations in the selected provider even when sales are paused.
    pub fn configured(pool: PgPool, lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let sandbox = CoinSettings::from_lookup(&lookup);
        if sandbox.enabled {
            return Some(Self {
                pool,
                environment: sandbox.environment,
                stripe: None,
            });
        }
        let (settings, stripe) = StripeProvider::configured_settlement(pool.clone(), lookup)?;
        Some(Self::with_stripe(pool, settings.environment, stripe))
    }

    pub(crate) fn with_stripe(pool: PgPool, environment: String, stripe: StripeProvider) -> Self {
        Self {
            pool,
            environment,
            stripe: Some(stripe),
        }
    }

    pub async fn run(&self) -> Result<usize, Error> {
        let now = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&self.pool)
            .await?;
        self.run_at(now).await
    }

    pub(crate) async fn run_at(&self, now: OffsetDateTime) -> Result<usize, Error> {
        let local: Vec<Candidate> = sqlx::query_as(
            "SELECT o.id,o.payment_intent_id AS intent,false AS started,NULL::text AS session
             FROM coin_purchase_orders o
             WHERE o.environment=$1 AND o.state='awaiting_payment' AND NOT o.review_required
               AND o.created_at <= $2::timestamptz - interval '24 hours'
               AND o.stripe_checkout_started_at IS NULL
             ORDER BY o.created_at,o.id LIMIT 32",
        )
        .bind(&self.environment)
        .bind(now)
        .fetch_all(&self.pool)
        .await?;
        let mut count = 0;
        for candidate in local {
            count += usize::from(self.finish(candidate, now).await?);
        }
        if let Some(stripe) = &self.stripe {
            // Claim one remote check per run. The timestamp allows another
            // candidate to proceed if a paid or processing session is stale locally.
            let candidate: Option<Candidate> = sqlx::query_as(
                "WITH candidate AS (
                     SELECT o.id,s.session_id FROM coin_purchase_orders o
                     JOIN stripe_checkouts s ON s.order_id=o.id
                     WHERE o.environment=$1 AND o.state='awaiting_payment' AND NOT o.review_required
                       AND o.created_at <= $2::timestamptz - interval '24 hours' AND o.stripe_checkout_started_at IS NOT NULL
                       AND s.session_id IS NOT NULL AND s.captured_at IS NULL
                       AND (o.expiry_checked_at IS NULL OR o.expiry_checked_at <= $2::timestamptz - interval '5 minutes')
                     ORDER BY o.expiry_checked_at NULLS FIRST,o.created_at,o.id
                     LIMIT 1 FOR UPDATE OF o SKIP LOCKED
                 )
                 UPDATE coin_purchase_orders o SET expiry_checked_at=$2 FROM candidate c WHERE o.id=c.id
                 RETURNING o.id,o.payment_intent_id AS intent,true AS started,c.session_id AS session",
            )
            .bind(&self.environment)
            .bind(now)
            .fetch_optional(&self.pool)
            .await?;
            if let Some(candidate) = candidate
                && let Some(session) = &candidate.session
                && stripe.expire_session(session).await?
            {
                count += usize::from(self.finish(candidate, now).await?);
            }
        }
        Ok(count)
    }

    async fn finish(&self, candidate: Candidate, now: OffsetDateTime) -> Result<bool, Error> {
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        if let Some(session) = &candidate.session {
            let bound: Option<bool> = sqlx::query_scalar(
                "SELECT session_id=$2 AND captured_at IS NULL FROM stripe_checkouts
                 WHERE order_id=$1 FOR UPDATE",
            )
            .bind(candidate.id)
            .bind(session)
            .fetch_optional(&mut *tx)
            .await?;
            if bound != Some(true) {
                return Ok(false);
            }
        }
        let changed = cancel_in(
            &mut tx,
            candidate.id,
            candidate.intent,
            &self.environment,
            now,
            candidate.started,
        )
        .await?;
        tx.commit().await?;
        Ok(changed)
    }
}

impl oteryn_db::outbox::Cleanup for OrderExpiry {
    fn clean(&self) -> oteryn_db::outbox::CleanupFuture<'_> {
        Box::pin(async move {
            self.run()
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        })
    }
}

/// Stripe calls this with a locked binding after authenticating session expiry.
/// Take the intent lock before the order lock, as settlement does.
pub(crate) async fn cancel_in(
    tx: &mut PgConnection,
    order: Uuid,
    intent: Uuid,
    environment: &str,
    now: OffsetDateTime,
    started: bool,
) -> Result<bool, Error> {
    cancel_order_in(tx, order, intent, environment, now, started, false).await
}

/// Only called for an authenticated unpaid expiry of an unbound Stripe request.
pub(crate) async fn cancel_reviewed_stripe_in(
    tx: &mut PgConnection,
    order: Uuid,
    intent: Uuid,
    environment: &str,
    now: OffsetDateTime,
) -> Result<bool, Error> {
    cancel_order_in(tx, order, intent, environment, now, true, true).await
}

async fn cancel_order_in(
    tx: &mut PgConnection,
    order: Uuid,
    intent: Uuid,
    environment: &str,
    now: OffsetDateTime,
    started: bool,
    reviewed: bool,
) -> Result<bool, Error> {
    let state: Option<String> =
        sqlx::query_scalar("SELECT state FROM payment_intents WHERE id=$1 FOR UPDATE")
            .bind(intent)
            .fetch_optional(&mut *tx)
            .await?;
    if state
        .as_deref()
        .is_some_and(|state| !matches!(state, "created" | "pending"))
    {
        return Ok(false);
    }
    let changed = sqlx::query(
        "UPDATE coin_purchase_orders SET state='failed',checkout_url=NULL,code=$5,
             cancelled_at=$4,review_required=false,revision=revision+1,updated_at=now()
         WHERE id=$1 AND payment_intent_id=$2 AND environment=$3
           AND created_at <= $4::timestamptz - interval '24 hours'
           AND ((state='awaiting_payment' AND NOT review_required)
                OR ($7 AND state='processing' AND review_required AND code=$8))
           AND receipt_id IS NULL AND (stripe_checkout_started_at IS NOT NULL)=$6",
    )
    .bind(order)
    .bind(intent)
    .bind(environment)
    .bind(now)
    .bind(CANCELLED_CODE)
    .bind(started)
    .bind(reviewed)
    .bind(crate::coin::REVIEW_CODE)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if changed == 0 {
        return Ok(false);
    }
    sqlx::query("UPDATE payment_intents SET state='failed',updated_at=now() WHERE id=$1 AND state IN ('created','pending')")
        .bind(intent)
        .execute(&mut *tx)
        .await?;
    crate::coin_store::audit_order(
        tx,
        None,
        "coin_purchase.cancelled",
        &order.to_string(),
        intent,
        Value::Null,
        json!({"reason":"unpaid_24h","provider_session_expired":started}),
    )
    .await?;
    Ok(true)
}
