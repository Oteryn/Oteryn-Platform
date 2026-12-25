//! Verified native coin reversals with Character Bazaar seller liability.
#[path = "coin_store.rs"]
mod native;

pub(crate) use native::audit as audit_order;
#[cfg(test)]
pub(crate) use native::cutover_tests::Host as TestCoinHost;
pub use native::*;

use native::CoinProvider;
use oteryn_web::session::BrowserSession;

use crate::{
    Error, PaymentProvider, TestProvider, WebhookOutcome,
    coin::{CoinEvent, CoinSettings, EventState, OrderState, REVERSAL_REVIEW_CODE, REVIEW_CODE},
    provider_webhook::Outcome,
};
use serde_json::{Value, json};
use sqlx::{Acquire, PgConnection, PgPool, Postgres, Row, Transaction};
use std::{ops::Deref, sync::Arc};
use uuid::Uuid;

/// Keep checkout and non-Bazaar payment behavior in the native service.
#[derive(Debug)]
pub struct CoinPurchases {
    native: native::CoinPurchases,
    pool: PgPool,
    provider: CoinProvider,
    enabled: bool,
    bazaar_reversals: bool,
    refunds: Option<crate::refund_policy::Dispatch>,
}

impl Deref for CoinPurchases {
    type Target = native::CoinPurchases;

    fn deref(&self) -> &Self::Target {
        &self.native
    }
}

#[derive(sqlx::FromRow)]
struct ReversalOrder {
    id: Uuid,
    payer: Uuid,
    coins: i64,
    state: String,
    receipt_id: Option<Uuid>,
    sandbox_expired: bool,
    environment: String,
    intent_state: String,
    provider_reference: String,
    minor_units: i64,
    currency: String,
    order_minor_units: i64,
    order_currency: String,
}

#[derive(Clone, Copy)]
pub(crate) enum CapturePhase<'a> {
    Refund,
    Open(&'a str),
    Won(&'a str),
    Lost(&'a str, bool),
}

impl<'a> CapturePhase<'a> {
    fn fields(self) -> (&'static str, Option<&'a str>) {
        match self {
            Self::Refund => ("refund", None),
            Self::Open(id) => ("open", Some(id)),
            Self::Won(id) => ("won", Some(id)),
            Self::Lost(id, _) => ("lost", Some(id)),
        }
    }
}

#[derive(sqlx::FromRow)]
struct CaptureTotals {
    refunded: i64,
    proven_disputed: i64,
    unproven_disputed: i64,
    reversed_coins: i64,
    refunded_coins: i64,
    dispute_minor_units: i64,
    loss_count: i64,
    unproved_losses: i64,
    closed: Option<String>,
    opened: Option<i64>,
    closed_amount: Option<i64>,
    dispute_debit_proven: bool,
    reinstated: bool,
}

impl CaptureTotals {
    fn advance(&mut self, phase: CapturePhase<'_>, minor: i64) -> Result<bool, Error> {
        if matches!(phase, CapturePhase::Refund) {
            if minor <= self.refunded {
                return Ok(false);
            }
            self.refunded = minor;
            return Ok(true);
        }
        let (label, _) = phase.fields();
        if self
            .opened
            .or(self.closed_amount)
            .is_some_and(|amount| amount != minor)
        {
            return Err(Error::InvalidInput);
        }
        match (phase, self.closed.as_deref()) {
            (CapturePhase::Lost(_, true), Some("lost")) if !self.dispute_debit_proven => (),
            (CapturePhase::Open(_), Some(_)) => return Ok(false),
            (_, Some(closed)) if closed == label => return Ok(false),
            (_, Some(_)) => return Err(Error::InvalidInput),
            (CapturePhase::Open(_), None) if self.opened.is_some() => return Ok(false),
            (_, None) => (),
        }
        if matches!(phase, CapturePhase::Lost(..)) {
            if self.closed.as_deref() == Some("lost") {
                self.unproved_losses -= 1;
            } else {
                self.loss_count += 1;
                self.dispute_minor_units = self
                    .dispute_minor_units
                    .checked_add(minor)
                    .ok_or(Error::InvalidInput)?;
                if matches!(phase, CapturePhase::Lost(_, false)) {
                    self.unproved_losses += 1;
                }
            }
        }
        match phase {
            CapturePhase::Lost(_, true) => {
                self.proven_disputed = self.proven_disputed.saturating_add(minor);
            }
            CapturePhase::Lost(_, false) => {
                self.unproven_disputed = self.unproven_disputed.max(minor);
            }
            _ => (),
        }
        Ok(true)
    }
}

impl CoinPurchases {
    pub fn new(
        pool: PgPool,
        settings: CoinSettings,
        provider: TestProvider,
        host: Arc<dyn CoinHost>,
    ) -> Self {
        Self::with_provider(pool, settings, CoinProvider::Sandbox(provider), host)
    }

    pub fn with_stripe(
        pool: PgPool,
        settings: CoinSettings,
        provider: crate::stripe::StripeProvider,
        host: Arc<dyn CoinHost>,
    ) -> Self {
        Self::with_provider(pool, settings, CoinProvider::Stripe(provider), host)
    }

    fn with_provider(
        pool: PgPool,
        settings: CoinSettings,
        provider: CoinProvider,
        host: Arc<dyn CoinHost>,
    ) -> Self {
        Self {
            pool: pool.clone(),
            provider: provider.clone(),
            refunds: (settings.enabled
                && crate::refund_policy::booking_enabled(|key| std::env::var(key).ok()))
            .then(|| Self::refund_dispatch(pool.clone(), settings.environment.clone(), &provider)),
            enabled: settings.enabled,
            bazaar_reversals: oteryn_wallet::coin_maturity_enabled()
                && std::env::var("OTERYN_BAZAAR_TIBIA_FUNDING").as_deref() == Ok("true"),
            native: native::CoinPurchases::with_provider(pool, settings, provider, host),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_maturity(mut self) -> Self {
        self.native = self.native.with_test_maturity();
        self
    }

    #[cfg(test)]
    pub(crate) fn with_test_maturity_flag(mut self, enabled: bool) -> Self {
        self.native = self.native.with_test_maturity_flag(enabled);
        self
    }

    fn refund_dispatch(
        pool: PgPool,
        environment: String,
        provider: &CoinProvider,
    ) -> crate::refund_policy::Dispatch {
        let stripe = match provider {
            CoinProvider::Stripe(stripe) => Some(stripe.clone()),
            CoinProvider::Sandbox(_) => None,
        };
        crate::refund_policy::Dispatch::for_checkout(pool, environment, stripe)
    }

    #[cfg(test)]
    pub(crate) fn with_test_refunds(mut self, environment: &str) -> Self {
        self.refunds = Some(Self::refund_dispatch(
            self.pool.clone(),
            environment.into(),
            &self.provider,
        ));
        self
    }

    pub(crate) async fn refundable_coins(
        &self,
        payer: Uuid,
        order: Uuid,
    ) -> Result<i64, CoinError> {
        let Some(refunds) = &self.refunds else {
            return Ok(0);
        };
        if refunds.offerable_orders(&[order]).await?.is_empty() {
            return Ok(0);
        }
        let environment = refunds.claim_scope().environment;
        let coins = sqlx::query_scalar(
            "SELECT remaining FROM refundable_coin_purchase_lots
             WHERE order_id=$1 AND payer_account_id=$2 AND environment=$3 AND provider=$4",
        )
        .bind(order)
        .bind(payer)
        .bind(environment)
        .bind(self.provider.name())
        .fetch_optional(&self.pool)
        .await
        .map_err(|_| CoinError::Unavailable)?;
        Ok(coins.unwrap_or(0))
    }

    pub(crate) fn refund_dispatch_for_order(&self) -> Option<&crate::refund_policy::Dispatch> {
        self.refunds.as_ref()
    }

    pub async fn refund_order(
        &self,
        payer: Uuid,
        order: Uuid,
        request_id: Uuid,
        coins: i64,
    ) -> Result<crate::refund_policy::Refund, crate::refund_policy::Refusal> {
        self.refund_order_with_session(payer, order, request_id, coins, None)
            .await
    }

    pub(crate) async fn refund_order_with_session(
        &self,
        payer: Uuid,
        order: Uuid,
        request_id: Uuid,
        coins: i64,
        session: Option<&BrowserSession>,
    ) -> Result<crate::refund_policy::Refund, crate::refund_policy::Refusal> {
        use crate::refund_policy::Refusal;
        let refunds = self.refunds.as_ref().ok_or(Refusal::Disabled)?;
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let active: Option<bool> = sqlx::query_scalar(
            "SELECT status='active' AND email_verified_at IS NOT NULL FROM accounts WHERE id=$1 FOR SHARE",
        ).bind(payer).fetch_optional(&mut *tx).await?;
        if active != Some(true) {
            return Err(Refusal::UnavailablePurchase);
        }
        let intent: Uuid = sqlx::query_scalar(
            "SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1 AND payer_account_id=$2",
        ).bind(order).bind(payer).fetch_optional(&mut *tx).await?
            .ok_or(Refusal::UnavailablePurchase)?;
        let refund = refunds
            .queue_in(&mut tx, intent, request_id, Some(coins), payer, Some(payer))
            .await?;
        if let Some(session) = session
            && !session.live_in(&mut tx).await?
        {
            return Err(Refusal::SessionExpired);
        }
        tx.commit().await?;
        Ok(refund)
    }

    fn verified(&self, body: &[u8], signature: &[u8]) -> Result<CoinEvent, Error> {
        if !self.enabled {
            return Err(Error::Disabled);
        }
        if body.len() > 65536 {
            return Err(Error::InvalidInput);
        }
        self.provider.verify_webhook_signature(body, signature)?;
        CoinEvent::decode(body).ok_or(Error::InvalidInput)
    }

    pub async fn webhook(&self, body: &[u8], signature: &[u8]) -> Result<WebhookOutcome, Error> {
        let event = self.verified(body, signature)?;
        let mut tx = self.pool.begin().await?;
        let outcome = self.verified_webhook_in(&mut tx, &event).await;
        if matches!(outcome, Ok(_) | Err(Error::InvalidInput)) {
            tx.commit().await?;
        }
        outcome?.ok_or(Error::Unavailable)
    }

    /// A verified wait returns `None`; the caller commits it before answering 503.
    pub async fn webhook_in(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        body: &[u8],
        signature: &[u8],
    ) -> Result<Option<WebhookOutcome>, Error> {
        let event = self.verified(body, signature)?;
        self.verified_webhook_in(tx, &event).await
    }

    /// The authenticated adapter has resolved this event to the local intent.
    pub(crate) async fn verified_webhook_in(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        event: &CoinEvent,
    ) -> Result<Option<WebhookOutcome>, Error> {
        if !self.enabled {
            return Err(Error::Disabled);
        }
        if matches!(event.state, EventState::Refunded | EventState::Chargeback) {
            let mut attempt = tx.begin().await?;
            match self.apply(&mut attempt, event).await {
                Ok(Disposition::Native) => {
                    // Retain routing locks through the native reversal.
                    attempt.commit().await?;
                }
                Err(Error::InvalidInput) => attempt.rollback().await?,
                Ok(Disposition::Done(outcome)) => {
                    attempt.commit().await?;
                    return Ok(outcome);
                }
                Err(error) => {
                    attempt.rollback().await?;
                    return Err(error);
                }
            }
        }
        self.native.apply_in(tx, event, None).await.map(Some)
    }

    pub(crate) fn capture_reversals_enabled(&self) -> bool {
        self.enabled && self.native.maturity_enabled()
    }

    /// The Stripe adapter holds the checkout lock. Use the same serialization
    /// as the whole-purchase Bazaar reversal before assigning the increment.
    pub(crate) async fn capture_reversal_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        event: &CoinEvent,
        phase: CapturePhase<'_>,
    ) -> Result<Option<Outcome>, Error> {
        self.capture_reversal_with_payout_in(tx, event, phase, None)
            .await
    }

    pub(crate) async fn capture_reversal_with_payout_in(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        event: &CoinEvent,
        phase: CapturePhase<'_>,
        payout: Option<&(Uuid, crate::stripe::RefundOutcome)>,
    ) -> Result<Option<Outcome>, Error> {
        let qualified = self.provider.merchant().is_some();
        if !self.enabled || (!qualified && !self.capture_reversals_enabled()) {
            return Err(Error::Disabled);
        }
        if matches!(phase, CapturePhase::Won(_))
            && let CoinProvider::Stripe(provider) = &self.provider
            && qualified
            && !provider.dispute_reinstatement_enabled
        {
            return Ok(Some(Outcome::Ignored));
        }
        lock_gate(tx).await?;
        let provider = self.provider.name();
        let payer = crate::storage::prepare_intent_account(tx, event.intent_id, provider).await?;
        let order = reversal_order(tx, event.intent_id, provider).await?;
        let minor = event.amount.minor_units;
        if order.payer != payer
            || order.environment != self.environment()
            || order.sandbox_expired
            || order.provider_reference != event.provider_reference
            || order.minor_units != order.order_minor_units
            || order.currency != event.amount.currency
            || order.currency != order.order_currency
            || minor <= 0
            || (minor > order.minor_units
                && !(qualified && matches!(phase, CapturePhase::Lost(..) | CapturePhase::Won(_))))
        {
            return Err(Error::InvalidInput);
        }
        if !matches!(
            order.intent_state.as_str(),
            "succeeded" | "refunded" | "chargeback"
        ) {
            return Err(Error::IllegalTransition);
        }
        lock_wallets(tx, order.id, payer).await?;
        if qualified && let CapturePhase::Won(dispute) = phase {
            return reinstate_dispute(tx, event, &order, dispute).await;
        }
        let (label, dispute) = phase.fields();
        let mut totals = capture_totals(tx, order.id, dispute, None, order.minor_units).await?;
        let voluntary = match crate::refund_policy::paid_refund_in(tx, order.id).await {
            Ok(voluntary) => voluntary,
            Err(Error::Unavailable)
                if qualified
                    && (matches!(phase, CapturePhase::Lost(..))
                        || (matches!(phase, CapturePhase::Refund)
                            && (minor == order.minor_units || payout.is_some()))) =>
            {
                let needs_dispute_proof = minor < order.minor_units
                    && (1..order.minor_units).contains(&totals.unproven_disputed)
                    && (totals.dispute_minor_units < order.minor_units
                        || totals.unproven_disputed > totals.proven_disputed);
                let closed_dispute_booking = if needs_dispute_proof
                    && let Some(reference) =
                        payout.and_then(|(_, outcome)| outcome.closed_dispute())
                {
                    capture_totals(tx, order.id, Some(reference), None, order.minor_units)
                        .await?
                        .closed
                        .as_deref()
                        == Some("lost")
                } else {
                    false
                };
                if (needs_dispute_proof && !closed_dispute_booking)
                    || awaiting_game(tx, &order, &event.event_id).await?
                    || !crate::refund_policy::resolve_reversal_refund_in(
                        tx,
                        order.id,
                        event.intent_id,
                        &event.event_id,
                        payout,
                        minor == order.minor_units,
                    )
                    .await?
                {
                    return Ok(None);
                }
                // The booking disposition lets the recorded win proceed. Keep
                // the separate partial refund queued while principal overlaps.
                if closed_dispute_booking {
                    return Ok(None);
                }
                crate::refund_policy::paid_refund_in(tx, order.id).await?
            }
            Err(Error::Unavailable) => return Ok(None),
            Err(error) => return Err(error),
        };
        let voluntary_minor = voluntary.minor_units;
        let known_refunded = voluntary
            .prior_capture_refunded_minor
            .saturating_add(voluntary_minor)
            .min(order.minor_units);
        if matches!(phase, CapturePhase::Refund) && minor <= known_refunded {
            return Ok(Some(Outcome::Ignored));
        }
        let first: Option<bool> =
            sqlx::query_scalar("SELECT partial FROM coin_purchase_reversals WHERE order_id=$1")
                .bind(order.id)
                .fetch_optional(&mut **tx)
                .await?;
        if let Some(dispute) = dispute {
            let contradictory: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM stripe_events WHERE pending_loss_order=$1
                 AND pending_loss_dispute=$2 AND (pending_loss_amount<>$3 OR $4))",
            )
            .bind(order.id)
            .bind(dispute)
            .bind(minor)
            .bind(label == "won")
            .fetch_one(&mut **tx)
            .await?;
            if contradictory {
                return Err(Error::InvalidInput);
            }
        }
        if !totals.advance(phase, minor)? {
            return Ok(Some(Outcome::Ignored));
        }
        let refunded = totals.refunded.max(known_refunded);
        let disputed = totals.proven_disputed.max(totals.unproven_disputed);
        if matches!(phase, CapturePhase::Lost(..))
            && totals.loss_count > 1
            && totals.dispute_minor_units > order.minor_units
        {
            return Err(Error::InvalidInput);
        }
        // A signed, unreversed dispute balance debit is a distinct financial
        // movement from cumulative charge refunds. Without that proof, two
        // partial amounts cannot establish the principal actually lost.
        let proved_debit = matches!(phase, CapturePhase::Lost(_, true));
        let historical = first == Some(false) && totals.reversed_coins == 0 && !totals.reinstated;
        let unresolved_overlap = matches!(phase, CapturePhase::Lost(..))
            && totals.loss_count > 1
            && totals.unproved_losses > 0;
        // A dispute for exactly the unpaid remainder after a verified local
        // payout covers the remaining principal on a qualified capture.
        let exact_residual = qualified
            && voluntary_minor > 0
            && refunded == voluntary_minor
            && disputed == order.minor_units - voluntary_minor;
        let proven = if exact_residual {
            disputed
        } else {
            totals.proven_disputed
        };
        let ambiguous = !historical
            && proven == 0
            && refunded > 0
            && disputed > 0
            && refunded.max(disputed) < order.minor_units;
        let covered = covered_principal(
            order.minor_units,
            refunded,
            proven,
            totals.unproven_disputed,
        );
        // Convert only provider-initiated losses to coins. The customer
        // payout already debited an exact lot quantity before rounding to cents.
        let remaining = order.coins - voluntary.coins;
        let cumulative = if historical || covered == order.minor_units {
            remaining
        } else {
            crate::refund_policy::proportional_amount(
                order.minor_units,
                order.coins,
                covered.saturating_sub(voluntary_minor),
            )
            .map_err(|_| Error::InvalidInput)?
            .min(remaining)
        };
        let before_credit = qualified && order.receipt_id.is_none();
        let not_credited: i64 = if qualified && order.receipt_id.is_some() {
            sqlx::query_scalar(
                "SELECT $2 - COALESCE((SELECT credited+restored_withheld FROM wallet_purchase_lots WHERE purchase_id=$1),$2)"
            ).bind(order.id).bind(order.coins).fetch_one(&mut **tx).await?
        } else {
            0
        };
        let delta = if historical || before_credit {
            0
        } else {
            cumulative - not_credited - totals.reversed_coins
        };
        if delta < 0 && !ambiguous && !unresolved_overlap {
            return Err(Error::InvalidInput);
        }
        if ambiguous
            || unresolved_overlap
            || (delta > 0
                && (order.receipt_id.is_none()
                    || awaiting_game(tx, &order, &event.event_id).await?))
        {
            if matches!(phase, CapturePhase::Lost(..)) {
                sqlx::query(
                    "UPDATE stripe_events SET pending_loss_order=$2,pending_loss_dispute=$3,
                             pending_loss_amount=$4 WHERE event_id=$1",
                )
                .bind(&event.event_id)
                .bind(order.id)
                .bind(dispute)
                .bind(minor)
                .execute(&mut **tx)
                .await?;
            }
            return Ok(None);
        }

        let key = oteryn_core::new_id();
        let full = cumulative == remaining;
        let mut recovered = Recovered::default();
        if delta > 0 {
            oteryn_wallet::unwind_purchase_reservations_in(tx, payer, order.id)
                .await
                .map_err(wallet_error)?;
            recovered = recover(tx, key, &order, delta, true, full).await?;
            if recovered.payer_short(delta) {
                hold_payer(tx, payer, order.id).await?;
            }
            // Bazaar's custody reconciler recognizes the first committed recovery.
            if first.is_none() {
                record_recovery(tx, &order, event, key, &recovered, (delta, !full), provider)
                    .await?;
            }
            close_waits(tx, order.id).await?;
        }
        sqlx::query(
            "INSERT INTO coin_capture_reversals(id,order_id,event_id,payer,phase,dispute_id,
                 minor_units,coins,allocated,debited,dispute_debit_proven)
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)",
        )
        .bind(key)
        .bind(order.id)
        .bind(&event.event_id)
        .bind(payer)
        .bind(label)
        .bind(dispute)
        .bind(minor)
        .bind(delta)
        .bind(recovered.allocated)
        .bind(recovered.debited)
        .bind(proved_debit)
        .execute(&mut **tx)
        .await?;

        let terminal_before_credit = before_credit && covered == order.minor_units;
        if (!before_credit || terminal_before_credit)
            && matches!(phase, CapturePhase::Refund | CapturePhase::Lost(..))
        {
            let target = if disputed > 0 || order.intent_state == "chargeback" {
                OrderState::Chargeback
            } else {
                OrderState::Refunded
            };
            let terminal = terminal_before_credit || (full && order.receipt_id.is_some());
            let state = if terminal {
                target.as_str()
            } else {
                order.state.as_str()
            };
            let review = recovered.payer_short(delta) || recovered.seller_debt;
            sqlx::query(
                "INSERT INTO payment_events(id,provider,provider_event_id,intent_id,state)
                 VALUES($1,$2,$3,$4,$5)",
            )
            .bind(key)
            .bind(provider)
            .bind(&event.event_id)
            .bind(event.intent_id)
            .bind(if full {
                target.as_str()
            } else {
                event.state.as_str()
            })
            .execute(&mut **tx)
            .await?;
            if full {
                sqlx::query("UPDATE payment_intents SET state=$2,updated_at=now() WHERE id=$1")
                    .bind(event.intent_id)
                    .bind(target.as_str())
                    .execute(&mut **tx)
                    .await?;
            }
            let code = if terminal_before_credit {
                Some(if target == OrderState::Chargeback {
                    "COIN_ORDER_CHARGEBACK_BEFORE_CREDIT"
                } else {
                    "COIN_ORDER_REFUNDED_BEFORE_CREDIT"
                })
            } else if review {
                Some(REVERSAL_REVIEW_CODE)
            } else {
                terminal.then_some(target.code())
            };
            sqlx::query(
                "UPDATE coin_purchase_orders SET state=$2,revision=revision+1,
                        code=CASE WHEN review_required AND NOT $5 THEN code ELSE COALESCE($3,code) END,
                        review_required=(review_required OR $4) AND NOT $5,
                        checkout_url=CASE WHEN $5 THEN NULL ELSE checkout_url END,
                        updated_at=now() WHERE id=$1",
            )
            .bind(order.id)
            .bind(state)
            .bind(code)
            .bind(review)
            .bind(terminal_before_credit)
            .execute(&mut **tx)
            .await?;
        }
        audit(tx, "coin_purchase.capture_reversal", &order.id.to_string(), key, json!(null),
            json!({"event_id":event.event_id,"phase":label,"minor_units":minor,
                   "delta":delta,"payer_debited":recovered.debited,"seller_gross":recovered.allocated})).await?;
        Ok(Some(Outcome::Applied))
    }

    async fn apply(&self, db: &mut PgConnection, event: &CoinEvent) -> Result<Disposition, Error> {
        lock_gate(db).await?;
        let provider = self.provider.name();
        let payer = crate::storage::prepare_intent_account(db, event.intent_id, provider).await?;
        let mut order = reversal_order(db, event.intent_id, provider).await?;
        if order.sandbox_expired || order.receipt_id.is_none() {
            return Ok(Disposition::Native);
        }
        if order.payer != payer
            || order.environment != self.environment()
            || order.minor_units != event.amount.minor_units
            || order.order_minor_units != order.minor_units
            || order.currency != event.amount.currency
            || order.order_currency != order.currency
            || order.provider_reference != event.provider_reference
        {
            return Err(Error::InvalidInput);
        }
        lock_wallets(db, order.id, payer).await?;
        let is_waiting = waiting(db, order.id, &event.event_id).await?;
        // Flag-off instances must still reverse funding committed by an
        // enabled instance or by a listing enrolled before a flag change.
        if !self.bazaar_reversals && !is_waiting && !tracked_purchase(db, order.id).await? {
            return Ok(Disposition::Native);
        }
        let first: Option<String> =
            sqlx::query_scalar("SELECT outcome FROM coin_purchase_reversals WHERE order_id=$1")
                .bind(order.id)
                .fetch_optional(&mut *db)
                .await?;
        if first.is_some() && !is_waiting {
            // Native advances refund to chargeback using the recorded outcome.
            return Ok(Disposition::Native);
        }
        let inserted = sqlx::query(
            "INSERT INTO payment_events(id,provider,provider_event_id,intent_id,state)
             VALUES($1,$2,$3,$4,$5) ON CONFLICT(provider,provider_event_id) DO NOTHING",
        )
        .bind(oteryn_core::new_id())
        .bind(provider)
        .bind(&event.event_id)
        .bind(event.intent_id)
        .bind(event.state.as_str())
        .execute(&mut *db)
        .await?
        .rows_affected();
        if inserted == 0 {
            let same: bool = sqlx::query_scalar(
                "SELECT intent_id=$3 AND state=$4 FROM payment_events WHERE provider=$1 AND provider_event_id=$2",
            ).bind(provider).bind(&event.event_id).bind(event.intent_id).bind(event.state.as_str())
            .fetch_one(&mut *db).await?;
            if !same {
                return Err(Error::InvalidInput);
            }
            if !is_waiting
                || order.intent_state == event.state.as_str()
                || order.intent_state == "chargeback"
            {
                return Ok(Disposition::Done(Some(WebhookOutcome::Replay)));
            }
        }
        let (kind, target) = match event.state {
            EventState::Refunded => ("refund", OrderState::Refunded),
            EventState::Chargeback => ("chargeback", OrderState::Chargeback),
            _ => return Err(Error::InvalidInput),
        };
        if !OrderState::parse(&order.state).is_some_and(|state| state.may_become(target))
            || !(order.intent_state == "succeeded"
                || (order.intent_state == "refunded" && kind == "chargeback"))
        {
            return Err(Error::IllegalTransition);
        }
        if first.is_none() {
            order.coins -= crate::refund_policy::returned_coins_in(db, order.id).await?;
        }
        if first.is_none() && awaiting_game(db, &order, &event.event_id).await? {
            return Ok(Disposition::Done(None));
        }

        let review = if let Some(first) = first {
            first != "debited"
        } else {
            let key = oteryn_core::new_id();
            let recovered = recover(db, key, &order, order.coins, false, true).await?;
            if recovered.payer_short(order.coins) {
                hold_payer(db, payer, order.id).await?;
            }
            record_recovery(
                db,
                &order,
                event,
                key,
                &recovered,
                (order.coins, false),
                provider,
            )
            .await?;
            recovered.payer_short(order.coins) || recovered.seller_debt
        };
        close_waits(db, order.id).await?;
        sqlx::query("UPDATE payment_intents SET state=$2,updated_at=now() WHERE id=$1")
            .bind(event.intent_id)
            .bind(event.state.as_str())
            .execute(&mut *db)
            .await?;
        let code = if review {
            REVERSAL_REVIEW_CODE
        } else {
            target.code()
        };
        sqlx::query(
            "UPDATE coin_purchase_orders SET state=$2,revision=revision+1,code=$3,
                    review_required=review_required OR $4,updated_at=now() WHERE id=$1",
        )
        .bind(order.id)
        .bind(target.as_str())
        .bind(code)
        .bind(review)
        .execute(&mut *db)
        .await?;
        Ok(Disposition::Done(Some(WebhookOutcome::Applied)))
    }
}

fn covered_principal(total: i64, refunded: i64, proven: i64, unproven: i64) -> i64 {
    // Proven losses are distinct from refunds and from losses on other
    // disputes. An unproven loss can overlap any of those movements.
    refunded.saturating_add(proven).max(unproven).min(total)
}

async fn capture_totals(
    db: &mut PgConnection,
    order: Uuid,
    dispute: Option<&str>,
    excluding_loss: Option<&str>,
    principal: i64,
) -> Result<CaptureTotals, Error> {
    Ok(sqlx::query_as(
        "WITH reversals AS (
            SELECT r.*,
                   CASE WHEN w.id IS NOT NULL THEN 'won' ELSE r.phase END AS effective_phase,
                   w.id IS NOT NULL AS reinstated,
                   COALESCE((SELECT sum(o.amount)::bigint FROM wallet_operations o
                             WHERE o.reference_id=r.id AND o.reason='stripe-dispute-reinstatement'),0)
                   + COALESCE(c.waived,0) AS compensated
            FROM coin_capture_reversals r
            LEFT JOIN stripe_dispute_credit_compensations w USING (order_id,dispute_id)
            LEFT JOIN coin_reversal_compensation_totals c ON c.reversal_id=r.id
            WHERE r.order_id=$1
              AND NOT EXISTS (SELECT FROM stripe_dispute_reinstatements retired
                              WHERE retired.reversal_id=r.id AND retired.order_id=r.order_id)
         ), losses AS (
            SELECT dispute_id,max(minor_units) AS minor_units,bool_or(dispute_debit_proven) AS proven
            FROM reversals WHERE effective_phase='lost' AND dispute_id IS DISTINCT FROM $4
            GROUP BY dispute_id
         )
         SELECT COALESCE(max(minor_units) FILTER (WHERE phase='refund'),0) AS refunded,
                COALESCE(sum(coins) FILTER (WHERE phase='refund'),0)::bigint AS refunded_coins,
                COALESCE(sum(coins-compensated),0)::bigint
                  - COALESCE((SELECT sum(c.gross)::bigint FROM coin_reversal_compensations c
                              JOIN bazaar_capture_reversal_allocations a ON a.id=c.reversal_id
                              JOIN reversals r ON r.id=a.reversal_id),0) AS reversed_coins,
                (SELECT least(COALESCE(sum(minor_units) FILTER (WHERE proven),0),$3::bigint)::bigint
                 FROM losses) AS proven_disputed,
                (SELECT least(COALESCE(sum(minor_units),0),9223372036854775807)::bigint
                 FROM losses) AS dispute_minor_units,
                (SELECT count(*) FROM losses) AS loss_count,
                (SELECT count(*) FROM losses WHERE NOT proven) AS unproved_losses,
                (SELECT COALESCE(max(minor_units) FILTER (WHERE NOT proven),0)
                 FROM losses) AS unproven_disputed,
                max(effective_phase) FILTER (WHERE dispute_id=$2 AND phase IN ('won','lost')) AS closed,
                max(minor_units) FILTER (WHERE dispute_id=$2 AND phase='open') AS opened,
                max(minor_units) FILTER (WHERE dispute_id=$2 AND phase IN ('won','lost')) AS closed_amount,
                COALESCE(bool_or(dispute_debit_proven) FILTER (WHERE dispute_id=$2),false)
                    AS dispute_debit_proven,
                COALESCE(bool_or(reinstated),false) AS reinstated
         FROM reversals",
    )
    .bind(order)
    .bind(dispute)
    .bind(principal)
    .bind(excluding_loss)
    .fetch_one(db)
    .await?)
}

#[derive(sqlx::FromRow)]
struct ReinstatementLiability {
    compensated: i64,
    returned: i64,
    id: Uuid,
    account: Uuid,
    gross: i64,
    net: i64,
    debited: i64,
    operation: Option<Uuid>,
    /// Position of this seller tranche in the original sale's rounded payout.
    gross_before: i64,
    legacy_offset: bool,
    price: i64,
    proceeds: i64,
}

async fn reinstate_dispute(
    tx: &mut PgConnection,
    event: &CoinEvent,
    order: &ReversalOrder,
    dispute: &str,
) -> Result<Option<Outcome>, Error> {
    let totals = capture_totals(
        tx,
        order.id,
        Some(dispute),
        Some(dispute),
        order.minor_units,
    )
    .await?;
    if totals.closed_amount != Some(event.amount.minor_units) {
        return Err(Error::InvalidInput);
    }
    match totals.closed.as_deref() {
        Some("won") => return Ok(Some(Outcome::Ignored)),
        Some("lost") => (),
        _ => return Err(Error::InvalidInput),
    }
    let voluntary = match crate::refund_policy::paid_refund_in(tx, order.id).await {
        Ok(paid) => paid,
        Err(Error::Unavailable) => return Ok(None),
        Err(error) => return Err(error),
    };
    let voluntary_minor = voluntary.minor_units;
    let refunded = totals.refunded.max(
        voluntary
            .prior_capture_refunded_minor
            .saturating_add(voluntary_minor),
    );
    let withheld: i64 = sqlx::query_scalar(
        "SELECT COALESCE((SELECT $2-credited-restored_withheld FROM wallet_purchase_lots WHERE purchase_id=$1),0)",
    )
    .bind(order.id)
    .bind(order.coins)
    .fetch_one(&mut *tx)
    .await?;
    let covered = covered_principal(
        order.minor_units,
        refunded,
        totals.proven_disputed,
        totals.unproven_disputed,
    );
    let surviving = if covered == order.minor_units {
        order.coins - voluntary.coins
    } else {
        crate::refund_policy::proportional_amount(
            order.minor_units,
            order.coins,
            covered.saturating_sub(voluntary_minor),
        )
        .map_err(|_| Error::InvalidInput)?
    };
    // The floor applies to cumulative principal. Restore only dispute debits
    // and return any remaining credit from the original withholding.
    let restore_debits = totals
        .reversed_coins
        .saturating_sub(surviving.saturating_sub(withheld).max(0))
        .max(0);
    let dispute_debits = totals.reversed_coins - totals.refunded_coins;
    if dispute_debits < 0 {
        return Err(Error::InvalidInput);
    }
    let restore = restore_debits.min(dispute_debits);
    let restore_withheld = (withheld - surviving).max(0) + restore_debits - restore;
    if restore_withheld > withheld {
        return Err(Error::InvalidInput);
    }
    let key = oteryn_core::new_id();
    let inserted = sqlx::query(
        "INSERT INTO stripe_dispute_credit_compensations(id,order_id,dispute_id,event_id,coins)
         VALUES($1,$2,$3,$4,$5) ON CONFLICT(order_id,dispute_id) DO NOTHING",
    )
    .bind(key)
    .bind(order.id)
    .bind(dispute)
    .bind(&event.event_id)
    .bind(restore + restore_withheld)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if inserted == 0 {
        return Ok(Some(Outcome::Ignored));
    }

    // Reverse the tail of the original recovery: payer liability was taken
    // after the seller allocations. Keep any principal still lost to refunds.
    let liabilities: Vec<ReinstatementLiability> = sqlx::query_as(
        "WITH lost AS (
             SELECT r.* FROM coin_capture_reversals r WHERE r.order_id=$1 AND r.phase='lost'
               AND NOT EXISTS (SELECT FROM stripe_dispute_reinstatements retired
                               WHERE retired.reversal_id=r.id AND retired.order_id=r.order_id)
         ), seller AS (
             SELECT a.id,a.seller,a.gross,a.net,a.debited,a.debit_operation_id,
                    COALESCE(a.gross_before, orig.gross_before + sum(a.gross) OVER (
                        PARTITION BY a.sale_allocation_id ORDER BY r.created_at,r.id
                    )::bigint - a.gross) AS gross_before,
                    a.gross_before IS NULL AS legacy_offset,
                    s.amount AS price,s.seller_net AS proceeds,r.created_at,orig.position
             FROM bazaar_capture_reversal_allocations a
             JOIN coin_capture_reversals r ON r.id=a.reversal_id
             JOIN wallet_bazaar_sale_allocations orig ON orig.id=a.sale_allocation_id
             JOIN bazaar_settlements s ON s.id=orig.sale_id
             WHERE r.order_id=$1
         ), recovery AS (
             SELECT r.id,r.payer AS account,r.coins-r.allocated AS gross,
                    r.coins-r.allocated AS net,r.debited,CASE WHEN r.debited>0 THEN r.id END AS operation,
                    0::bigint AS gross_before,false AS legacy_offset,
                    1::bigint AS price,1::bigint AS proceeds,
                    r.created_at,9223372036854775807::bigint AS position
             FROM lost r WHERE r.coins>r.allocated
             UNION ALL
             SELECT a.id,a.seller,a.gross,a.net,a.debited,a.debit_operation_id,
                    a.gross_before,a.legacy_offset,a.price,a.proceeds,a.created_at,a.position
             FROM seller a JOIN bazaar_capture_reversal_allocations b USING(id)
             JOIN lost r ON r.id=b.reversal_id
         )
         SELECT r.*,COALESCE(c.gross,0) AS compensated,
                COALESCE(c.waived,0)+COALESCE((SELECT sum(o.amount)::bigint FROM wallet_operations o
                    WHERE o.reference_id=r.id AND o.reason='stripe-dispute-reinstatement'),0) AS returned
         FROM recovery r LEFT JOIN coin_reversal_compensation_totals c ON c.reversal_id=r.id
         ORDER BY r.created_at DESC,r.position DESC,r.gross_before DESC,r.id DESC",
    ).bind(order.id).fetch_all(&mut *tx).await?;
    // Reopen the purchase before returning a debit to its original lot.
    if covered < order.minor_units {
        sqlx::query("UPDATE payment_intents SET state='succeeded',updated_at=now() WHERE id=$1 AND state='chargeback'")
            .bind(event.intent_id).execute(&mut *tx).await?;
    }
    let mut remaining = restore;
    for mut liability in liabilities {
        if remaining == 0 {
            break;
        }
        // Prior wins waive debt, return repayments, then undo wallet debits.
        // Older payer carries only have a wallet operation, without a gross entry.
        liability.gross -= liability.compensated.max(liability.returned);
        liability.net -= liability.returned;
        liability.debited = liability.debited.min(liability.net);
        if liability.gross == 0 {
            continue;
        }
        let gross = remaining.min(liability.gross);
        let net_at = |quantity| {
            i128::from(quantity) * i128::from(liability.proceeds) / i128::from(liability.price)
        };
        let end = liability.gross_before + liability.gross;
        let net = if liability.legacy_offset && gross == liability.gross {
            liability.net
        } else {
            i64::try_from(net_at(end) - net_at(end - gross)).map_err(|_| Error::InvalidInput)?
        };
        if net > liability.net {
            return Err(Error::InvalidInput);
        }
        let owed: i64 = sqlx::query_scalar(
            "SELECT COALESCE((SELECT owed FROM coin_outstanding_debts WHERE reversal_id=$1 AND account_id=$2),0)",
        ).bind(liability.id).bind(liability.account).fetch_one(&mut *tx).await?;
        let waived = net.min(owed);
        sqlx::query(
            "INSERT INTO coin_reversal_compensations(reversal_id,reinstatement_id,gross,waived)
             VALUES($1,$2,$3,$4)",
        )
        .bind(liability.id)
        .bind(key)
        .bind(gross)
        .bind(waived)
        .execute(&mut *tx)
        .await?;
        let repay = (net - waived).min(liability.net - liability.debited - owed);
        let debit = net - waived - repay;
        if debit > 0 {
            let operation = liability.operation.ok_or(Error::InvalidInput)?;
            oteryn_wallet::bazaar_funding::restore_chargeback_in(
                tx,
                liability.account,
                liability.id,
                Some(operation),
                debit,
            )
            .await
            .map_err(wallet_error)?;
        }
        if repay > 0 {
            oteryn_wallet::bazaar_funding::restore_chargeback_in(
                tx,
                liability.account,
                liability.id,
                None,
                repay,
            )
            .await
            .map_err(wallet_error)?;
        }
        remaining -= gross;
    }
    if remaining != 0 {
        return Err(Error::InvalidInput);
    }
    if restore_withheld > 0 {
        oteryn_wallet::bazaar_funding::credit_withheld_capture_in(
            tx,
            order.payer,
            order.id,
            key,
            restore_withheld,
        )
        .await
        .map_err(wallet_error)?;
    }

    let target = (order.intent_state == "chargeback").then_some(if refunded >= order.minor_units {
        OrderState::Refunded
    } else if covered == order.minor_units {
        OrderState::Chargeback
    } else if order.receipt_id.is_some() {
        OrderState::Paid
    } else {
        OrderState::Processing
    });
    let code = match (target, order.receipt_id) {
        (Some(OrderState::Refunded), None) => Some("COIN_ORDER_REFUNDED_BEFORE_CREDIT"),
        (Some(OrderState::Chargeback), None) => Some("COIN_ORDER_CHARGEBACK_BEFORE_CREDIT"),
        (Some(OrderState::Processing), None) => Some(REVIEW_CODE),
        (target, _) => target.map(OrderState::code),
    };
    if target == Some(OrderState::Refunded) {
        sqlx::query("UPDATE payment_intents SET state='refunded',updated_at=now() WHERE id=$1")
            .bind(event.intent_id)
            .execute(&mut *tx)
            .await?;
    }
    // Clear only the reversal review generated by this payment, and only when
    // its payer and seller liabilities are all gone.
    sqlx::query(
        "WITH review AS (
             SELECT o.review_required AND (o.code<>$2 OR EXISTS (
                 SELECT FROM coin_outstanding_debts d WHERE d.owed>0 AND (
                     d.order_id=o.id OR EXISTS (
                         SELECT FROM coin_capture_reversals r
                         LEFT JOIN bazaar_capture_reversal_allocations a ON a.reversal_id=r.id
                         WHERE r.order_id=o.id AND d.reversal_id IN (r.id,a.id)
                     )
                 )
             )) AS required FROM coin_purchase_orders o WHERE o.id=$1
         )
         UPDATE coin_purchase_orders o SET state=COALESCE($3,state),
                code=CASE WHEN $3='processing' THEN $4
                          WHEN review.required THEN o.code
                          WHEN $4 IS NOT NULL THEN $4
                          WHEN o.code=$2 THEN 'COIN_ORDER_PAID' ELSE o.code END,
                review_required=COALESCE($3='processing',false) OR review.required,revision=revision+1,updated_at=now()
         FROM review WHERE o.id=$1",
    )
    .bind(order.id)
    .bind(REVERSAL_REVIEW_CODE)
    .bind(target.map(OrderState::as_str))
    .bind(code)
    .execute(&mut *tx)
    .await?;
    audit(
        tx,
        "coin_purchase.dispute_reinstated",
        &order.id.to_string(),
        key,
        Value::Null,
        json!({"event_id":event.event_id,"dispute":dispute,"coins":restore + restore_withheld}),
    )
    .await?;
    Ok(Some(Outcome::Applied))
}

pub(crate) async fn capture_principal_in(
    db: &mut PgConnection,
    order: Uuid,
    principal: i64,
) -> Result<(i64, i64, i64), Error> {
    let totals = capture_totals(db, order, None, None, principal).await?;
    let covered = covered_principal(
        principal,
        totals.refunded,
        totals.proven_disputed,
        totals.unproven_disputed,
    );
    Ok((totals.refunded, totals.dispute_minor_units, covered))
}

/// Pre-credit losses are journaled without a Wallet debit. The lot records
/// the net credit and later clawbacks subtract the coins already withheld.
pub(crate) async fn withheld_capture_coins(
    db: &mut PgConnection,
    order: Uuid,
    principal: i64,
    coins: i64,
) -> Result<i64, Error> {
    let (_, _, covered) = capture_principal_in(db, order, principal).await?;
    crate::refund_policy::proportional_amount(principal, coins, covered)
        .map_err(|_| Error::InvalidInput)
}

async fn reversal_order(
    db: &mut PgConnection,
    intent: Uuid,
    provider: &str,
) -> Result<ReversalOrder, Error> {
    sqlx::query_as(
        "SELECT o.id,o.payer_account_id AS payer,o.coins,o.state,o.receipt_id,o.environment,
                    o.sandbox_expired_at IS NOT NULL AS sandbox_expired,
                    i.state AS intent_state,i.provider_reference,i.amount AS minor_units,i.currency,
                    o.minor_units AS order_minor_units,o.currency AS order_currency
             FROM payment_intents i JOIN coin_purchase_orders o ON o.payment_intent_id=i.id
             WHERE i.id=$1 AND i.provider=$2 FOR UPDATE OF i,o",
    )
    .bind(intent)
    .bind(provider)
    .fetch_optional(&mut *db)
    .await?
    .ok_or(Error::NotFound)
}

enum Disposition {
    Native,
    Done(Option<WebhookOutcome>),
}

async fn tracked_purchase(db: &mut PgConnection, purchase: Uuid) -> Result<bool, Error> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM wallet_bazaar_sale_allocations WHERE purchase_id=$1)
             OR EXISTS(SELECT 1 FROM bazaar_live_funding WHERE purchase_id=$1)
             OR EXISTS(SELECT 1 FROM bazaar_reversal_waits WHERE order_id=$1)",
    )
    .bind(purchase)
    .fetch_one(db)
    .await?)
}

async fn audit(
    db: &mut PgConnection,
    action: &str,
    target: &str,
    key: Uuid,
    before: Value,
    after: Value,
) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
                 VALUES(NULL,$1,$2,$3::text::jsonb,$4::text::jsonb,$5)",
    )
    .bind(action)
    .bind(target)
    .bind(before.to_string())
    .bind(after.to_string())
    .bind(key)
    .execute(db)
    .await?;
    Ok(())
}
async fn hold_payer(db: &mut PgConnection, payer: Uuid, order: Uuid) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO coin_purchase_holds(account_id,order_id,reason)
         VALUES($1,$2,'reversal_insufficient_balance') ON CONFLICT(account_id) DO NOTHING",
    )
    .bind(payer)
    .bind(order)
    .execute(db)
    .await?;
    Ok(())
}

async fn record_recovery(
    db: &mut PgConnection,
    order: &ReversalOrder,
    event: &CoinEvent,
    key: Uuid,
    recovered: &Recovered,
    (coins, partial): (i64, bool),
    provider: &str,
) -> Result<(), Error> {
    let kind = if event.state == EventState::Refunded {
        "refund"
    } else {
        "chargeback"
    };
    let outcome = if recovered.payer_short(coins) || recovered.seller_debt {
        "held"
    } else {
        "debited"
    };
    sqlx::query(
        "INSERT INTO coin_purchase_reversals
            (id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,outcome,bazaar_allocated,partial)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)",
    ).bind(key).bind(order.id).bind(order.payer).bind(kind).bind(provider).bind(&event.event_id)
     .bind(coins).bind(recovered.debited).bind(outcome).bind(recovered.allocated).bind(partial)
     .execute(&mut *db).await?;
    audit(db,"coin_purchase.reversal_recorded",&order.id.to_string(),key,
          json!({"state":order.state}),
          json!({"kind":kind,"outcome":outcome,"coins":coins,"debited":recovered.debited,
                 "bazaar_allocated":recovered.allocated,"event_id":event.event_id,"payer_account_id":order.payer})).await
}

#[derive(Default)]
struct Recovered {
    pub allocated: i64,
    pub debited: i64,
    pub seller_debt: bool,
}

impl Recovered {
    fn payer_short(&self, coins: i64) -> bool {
        self.debited + self.allocated < coins
    }
}

#[derive(sqlx::FromRow)]
struct SaleAllocation {
    id: Uuid,
    seller: Uuid,
    lot: Option<Uuid>,
    before: i64,
    gross: i64,
    price: i64,
    seller_net: i64,
    reversed_gross: i64,
}

pub(crate) fn wallet_error(error: oteryn_wallet::Error) -> Error {
    match error {
        oteryn_wallet::Error::Storage(error) => Error::Database(error),
        oteryn_wallet::Error::Refused(_) => Error::Unavailable,
    }
}

/// The exclusive Bazaar mutation gate precedes identity, order, listing and
/// Wallet locks. Game receipt reconciliation and hold mutations use its shared
/// side, so none can change liability while the affected rows are discovered.
pub(crate) async fn lock_gate(db: &mut PgConnection) -> Result<(), Error> {
    oteryn_db::mutation_budget(db).await?;
    sqlx::query("SELECT pg_advisory_xact_lock(64002)")
        .execute(db)
        .await?;
    Ok(())
}

/// Discover sellers under the exclusive gate and lock them with the payer in
/// Wallet account order. Hold these locks through route selection and recovery.
async fn lock_wallets(db: &mut PgConnection, purchase: Uuid, payer: Uuid) -> Result<(), Error> {
    sqlx::query(
        "SELECT account_id FROM wallet_accounts
         WHERE account_id=$2 OR account_id IN (
             SELECT s.seller FROM wallet_bazaar_sale_allocations a
             JOIN bazaar_settlements s ON s.id=a.sale_id
             WHERE a.purchase_id=$1 AND s.buyer=$2 AND s.completed_at IS NOT NULL
         ) ORDER BY account_id FOR UPDATE",
    )
    .bind(purchase)
    .bind(payer)
    .fetch_all(db)
    .await?;
    Ok(())
}

async fn awaiting_game(
    db: &mut PgConnection,
    order: &ReversalOrder,
    event: &str,
) -> Result<bool, Error> {
    let purchase = order.id;
    let ambiguous: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM bazaar_live_funding f
            JOIN bazaar_listings l ON l.id=f.listing_id
            WHERE f.purchase_id=$1 AND f.account_id=$2 AND l.kind='character' AND l.state='awaiting_delivery'
              AND NOT EXISTS (SELECT 1 FROM bazaar_funding_reversals r WHERE r.listing_id=l.id)
              AND (EXISTS (SELECT 1 FROM bazaar_all_transfers t
                    WHERE t.listing_id=l.id AND t.purpose='BAZAAR_SETTLEMENT')
                OR EXISTS (SELECT 1 FROM bazaar_game_outbox o WHERE o.listing_id=l.id
                    AND o.command='BindBazaarCharacterTransfer'
                    AND o.intent::jsonb->>'purpose'='BAZAAR_SETTLEMENT'))
        )",
    )
    .bind(purchase)
    .bind(order.payer)
    .fetch_one(&mut *db)
    .await?;
    if ambiguous {
        sqlx::query(
            "INSERT INTO bazaar_reversal_waits(order_id,provider_event_id) VALUES($1,$2)
             ON CONFLICT DO NOTHING",
        )
        .bind(purchase)
        .bind(event)
        .execute(db)
        .await?;
    }
    Ok(ambiguous)
}

async fn waiting(db: &mut PgConnection, purchase: Uuid, event: &str) -> Result<bool, Error> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM bazaar_reversal_waits WHERE order_id=$1 AND provider_event_id=$2)
             OR EXISTS(SELECT 1 FROM bazaar_closed_reversal_waits WHERE order_id=$1 AND provider_event_id=$2)",
    )
    .bind(purchase)
    .bind(event)
    .fetch_one(db)
    .await?)
}

async fn close_waits(db: &mut PgConnection, purchase: Uuid) -> Result<(), Error> {
    sqlx::query(
        "WITH closed AS (
             DELETE FROM bazaar_reversal_waits WHERE order_id=$1
             RETURNING order_id,provider_event_id,created_at
         ) INSERT INTO bazaar_closed_reversal_waits(order_id,provider_event_id,created_at)
           SELECT order_id,provider_event_id,created_at FROM closed",
    )
    .bind(purchase)
    .execute(db)
    .await?;
    Ok(())
}

/// Apply the next gross coin increment across the original settlement tranches.
async fn recover(
    db: &mut PgConnection,
    key: Uuid,
    order: &ReversalOrder,
    coins: i64,
    capture: bool,
    full: bool,
) -> Result<Recovered, Error> {
    let purchase = order.id;
    let holds = sqlx::query(
        "SELECT l.id,l.state::text,h.amount,h.settlement_id FROM bazaar_listings l
         JOIN bazaar_coin_holds h ON h.id=l.id
         WHERE h.account_id=$2 AND h.amount>0 AND NOT h.completed AND l.kind='character'
           AND EXISTS (SELECT 1 FROM bazaar_live_funding f
             WHERE f.listing_id=l.id AND f.account_id=h.account_id AND f.purchase_id=$1)
         ORDER BY l.id FOR UPDATE OF l,h",
    )
    .bind(purchase)
    .bind(order.payer)
    .fetch_all(&mut *db)
    .await?;
    let allocations: Vec<SaleAllocation> = sqlx::query_as(
        "SELECT a.id,s.seller,a.seller_lot_id AS lot,a.gross_before AS before,a.gross,
                s.amount AS price,s.seller_net,
                COALESCE((SELECT sum(r.gross-COALESCE(c.gross,0))::bigint
                    FROM bazaar_capture_reversal_allocations r
                    LEFT JOIN coin_reversal_compensation_totals c ON c.reversal_id=r.id
                    WHERE r.sale_allocation_id=a.id),0) AS reversed_gross
         FROM wallet_bazaar_sale_allocations a JOIN bazaar_settlements s ON s.id=a.sale_id
         WHERE a.purchase_id=$1 AND s.buyer=$2 AND s.completed_at IS NOT NULL
         ORDER BY s.completed_at,s.id,a.position,a.id FOR UPDATE OF s",
    )
    .bind(purchase)
    .bind(order.payer)
    .fetch_all(&mut *db)
    .await?;

    for hold in holds {
        let listing: Uuid = hold.try_get("id")?;
        let amount: i64 = hold.try_get("amount")?;
        let sale: Option<Uuid> = hold.try_get("settlement_id")?;
        cancel_hold(db, purchase, order.payer, listing, sale, amount).await?;
        if hold.try_get::<String, _>("state")? == "active" {
            sqlx::query("UPDATE bazaar_listings SET leader=NULL,leader_max=NULL,reservation=NULL WHERE id=$1")
                .bind(listing).execute(&mut *db).await?;
        }
    }

    let mut result = Recovered::default();
    for a in allocations {
        if result.allocated == coins {
            break;
        }
        let gross = (a.gross - a.reversed_gross).min(coins - result.allocated);
        if gross == 0 {
            continue;
        }
        let net_at = |funded| i128::from(funded) * i128::from(a.seller_net) / i128::from(a.price);
        let before = a.before + a.reversed_gross;
        let net = (net_at(before + gross) - net_at(before)) as i64;
        let liability = oteryn_core::new_id();
        let debit = oteryn_core::new_id();
        let debited = oteryn_wallet::bazaar_funding::claw_back_in(db, debit, a.seller, a.lot, net)
            .await
            .map_err(wallet_error)?;
        let insert = if capture {
            "INSERT INTO bazaar_capture_reversal_allocations
             (id,reversal_id,sale_allocation_id,seller,gross,net,debited,debit_operation_id,gross_before)
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)"
        } else {
            "INSERT INTO bazaar_chargeback_allocations
             (id,reversal_id,sale_allocation_id,seller,gross,net,debited,debit_operation_id,commission)
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$5-$6)"
        };
        let query = sqlx::query(insert)
            .bind(liability)
            .bind(key)
            .bind(a.id)
            .bind(a.seller)
            .bind(gross)
            .bind(net)
            .bind(debited)
            .bind((debited > 0).then_some(debit));
        let query = if capture { query.bind(before) } else { query };
        query.execute(&mut *db).await?;
        audit(
            db,
            "coin_purchase.bazaar_seller_reversal",
            &a.id.to_string(),
            key,
            serde_json::Value::Null,
            json!({"payer":order.payer, "seller":a.seller, "liability":liability,
                   "gross":gross, "net":net, "commission_reversed":gross-net,
                   "debited":debited, "debt":net-debited}),
        )
        .await?;
        result.allocated += gross;
        result.seller_debt |= debited < net;
    }

    result.debited = oteryn_wallet::bazaar_funding::reverse_purchase_in(
        db,
        key,
        order.payer,
        purchase,
        coins - result.allocated,
    )
    .await
    .map_err(wallet_error)?;
    if full {
        sqlx::query(
            "UPDATE wallet_purchase_lots SET remaining=0 WHERE purchase_id=$1 AND remaining>0",
        )
        .bind(purchase)
        .execute(db)
        .await?;
    }
    Ok(result)
}

async fn cancel_hold(
    db: &mut PgConnection,
    purchase: Uuid,
    payer: Uuid,
    listing: Uuid,
    sale: Option<Uuid>,
    amount: i64,
) -> Result<(), Error> {
    let operation = oteryn_core::new_id();
    sqlx::query(
        "INSERT INTO wallet_operations(id,kind,account_id,amount,reference_id,reason)
         VALUES($1,'release',$2,$3,$4,'bazaar-funding-reversal')",
    )
    .bind(operation)
    .bind(payer)
    .bind(amount)
    .bind(sale.unwrap_or(listing))
    .execute(&mut *db)
    .await?;
    oteryn_wallet::bazaar_funding::dispose_in(db, operation, (listing, payer), amount, true)
        .await
        .map_err(wallet_error)?;
    sqlx::query(
        "UPDATE bazaar_coin_holds SET amount=0,completed=true WHERE id=$1 AND account_id=$2",
    )
    .bind(listing)
    .bind(payer)
    .execute(&mut *db)
    .await?;
    if let Some(sale) = sale {
        sqlx::query("DELETE FROM wallet_incoming_capacity WHERE id=$1")
            .bind(sale)
            .execute(&mut *db)
            .await?;
        sqlx::query("UPDATE bazaar_coin_dispositions SET completed=true WHERE settlement_id=$1")
            .bind(sale)
            .execute(&mut *db)
            .await?;
    }
    sqlx::query("INSERT INTO bazaar_funding_reversals(listing_id,order_id) VALUES($1,$2) ON CONFLICT DO NOTHING")
        .bind(listing).bind(purchase).execute(&mut *db).await?;
    sqlx::query("UPDATE bazaar_authority_assets SET cancel_requested=true WHERE listing_id=$1")
        .bind(listing)
        .execute(db)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Amount, IntentState, PaymentEvent,
        coin::{CoinOrderRequest, parse_packages},
        provider_webhook::{
            PATH, ProviderWebhook, SIGNATURE_HEADER, TIMESTAMP_HEADER, WebhookSettings, router,
            sign,
        },
    };
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use oteryn_wallet::{
        self as wallet, AdjustmentAudit, AdjustmentKind, AuditHook, Ledger, TransferBlockCheck,
        TransferPermission, WalletFlags,
    };
    use sqlx::postgres::PgPoolOptions;
    use tower::ServiceExt;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
    const PACKAGE: &str = r#"[{"id":"01934f10-7c02-7001-805b-3b1122334402","title":"500 coins","coins":500,"price":{"minor_units":499,"currency":"EUR","exponent":2},"valid_for_seconds":120}]"#;

    #[derive(Clone)]
    struct Host(PgPool);

    impl Host {
        fn ledger(&self) -> Ledger<oteryn_store::purchase::DatabaseAccounts, Self, Self> {
            Ledger::new(
                self.0.clone(),
                WalletFlags { enabled: true },
                oteryn_store::purchase::DatabaseAccounts,
                self.clone(),
                self.clone(),
            )
        }
    }
    impl TransferBlockCheck for Host {
        async fn permission(&self, _: &mut PgConnection, _: Uuid) -> TransferPermission {
            TransferPermission::Blocked
        }
    }
    impl AuditHook for Host {
        async fn adjustment(&self, _: &mut PgConnection, _: &AdjustmentAudit) -> bool {
            true
        }
    }
    impl CoinHost for Host {
        fn payer<'a>(&'a self, _bearer: &'a str) -> HostFuture<'a, Result<Uuid, CoinError>> {
            Box::pin(async { Err(CoinError::Unauthorized) })
        }
        fn ownership(&self, _: Uuid, _: Uuid) -> HostFuture<'_, Ownership> {
            Box::pin(async { Ownership::NotOwned })
        }
        fn restriction_in<'a>(
            &'a self,
            db: &'a mut PgConnection,
            payer: Uuid,
        ) -> HostFuture<'a, Result<Option<String>, CoinError>> {
            Box::pin(async move {
                Ok(sqlx::query_scalar(
                    "SELECT account_value_restriction(id) FROM accounts WHERE id=$1 FOR SHARE",
                )
                .bind(payer)
                .fetch_one(db)
                .await?)
            })
        }
        fn credit_in<'a>(
            &'a self,
            tx: &'a mut Transaction<'static, Postgres>,
            key: Uuid,
            payer: Uuid,
            coins: i64,
        ) -> HostFuture<'a, Result<(), CoinError>> {
            Box::pin(async move {
                self.ledger()
                    .with_adjustment_kind(AdjustmentKind::TopUp)
                    .adjust_in(
                        tx,
                        key,
                        payer,
                        coins,
                        payer,
                        &format!("wallet-top-up:{key}"),
                    )
                    .await
                    .map(|_| ())
                    .map_err(|_| CoinError::Unavailable)
            })
        }
        fn reverse_in<'a>(
            &'a self,
            _: &'a mut Transaction<'static, Postgres>,
            _: Uuid,
            _: Uuid,
            _: i64,
        ) -> HostFuture<'a, Result<Debit, CoinError>> {
            Box::pin(async { Err(CoinError::Unavailable) })
        }
        fn wallet(&self, payer: Uuid) -> HostFuture<'_, Result<WalletSnapshot, CoinError>> {
            Box::pin(async move {
                let balance = self
                    .ledger()
                    .balance(payer)
                    .await
                    .map_err(|_| CoinError::Unavailable)?;
                Ok(WalletSnapshot {
                    revision: 1,
                    total: balance.available + balance.reserved,
                    available: balance.available,
                })
            })
        }
    }

    async fn payment_test_pool() -> TestResult<(PgPool, PgPool, String)> {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let admin = PgPool::connect(&url).await?;
        let schema = format!("bazaar_chargeback_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let path = schema.clone();
        let pool = PgPoolOptions::new()
            .after_connect(move |conn, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(path)
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        Ok((admin, pool, schema))
    }
    struct SellerSale {
        service: CoinPurchases,
        provider: TestProvider,
        payer: Uuid,
        seller: Uuid,
        order: crate::coin::CoinOrder,
        intent_id: Uuid,
        provider_reference: String,
        listing: Uuid,
        sale: Uuid,
    }

    async fn seller_sale(pool: &PgPool, gross: i64, payer_balance: i64) -> TestResult<SellerSale> {
        let payer = Uuid::now_v7();
        let seller = Uuid::now_v7();
        for account in [payer, seller] {
            sqlx::query(
                "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
             VALUES($1,$2,now(),'unused','active','en')",
            )
            .bind(account)
            .bind(format!("{account}@example.invalid"))
            .execute(pool)
            .await?;
        }
        let provider = TestProvider::new(&[9; 32])?;
        let host = Host(pool.clone());
        let mut service = CoinPurchases::new(
            pool.clone(),
            CoinSettings {
                enabled: true,
                packages: parse_packages(PACKAGE).ok_or("invalid package fixture")?,
                origin: "https://portal.example".into(),
                environment: "testing".into(),
            },
            provider.clone(),
            Arc::new(host.clone()),
        )
        .with_test_maturity();
        service.bazaar_reversals = true;
        let catalogue = service.catalogue(payer, None).await?;
        let package = catalogue.packages.first().ok_or("missing package")?;
        let order = service
            .create_order(
                payer,
                &CoinOrderRequest {
                    request_id: Uuid::now_v7(),
                    package_id: package.id,
                    quote_id: package.quote_id,
                    character_id: None,
                },
            )
            .await?;
        let (intent_id, provider_reference): (Uuid, String) = sqlx::query_as(
            "SELECT id,provider_reference FROM payment_intents
         WHERE id=(SELECT payment_intent_id FROM coin_purchase_orders WHERE id=$1)",
        )
        .bind(order.order_id)
        .fetch_one(pool)
        .await?;

        sqlx::query(
        "UPDATE coin_purchase_orders SET sandbox_captured_at=now()-interval '181 days' WHERE id=$1",
    )
    .bind(order.order_id)
    .execute(pool)
    .await?;
        let paid = serde_json::to_vec(&PaymentEvent {
            event_id: "historical-credit".into(),
            intent_id,
            provider_reference: provider_reference.clone(),
            amount: Amount {
                minor_units: order.price.minor_units,
                currency: order.price.currency.clone(),
            },
            state: IntentState::Succeeded,
        })?;
        assert_eq!(
            service.webhook(&paid, &provider.sign(&paid)?).await?,
            WebhookOutcome::Applied
        );
        assert_eq!(
            service.order(payer, order.request_id).await?.state,
            OrderState::Paid
        );

        let listing = Uuid::now_v7();
        let sale = Uuid::now_v7();
        let capture = Uuid::now_v7();
        let mut tx = pool.begin().await?;
        sqlx::query("UPDATE wallet_purchase_lots SET remaining=$2 WHERE purchase_id=$1")
            .bind(order.order_id)
            .bind(payer_balance)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1)")
            .bind(seller)
            .execute(&mut *tx)
            .await?;
        sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id IN ($1,$2) ORDER BY account_id FOR UPDATE")
        .bind(payer).bind(seller).fetch_all(&mut *tx).await?;
        sqlx::query("INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at,leader,leader_max,reservation,tibia_funding,mature_coin_funding)
                 VALUES($1,$2,'character','auction','coins',$4,false,'completed',now(),$3,$4,$1,true,true)")
        .bind(listing).bind(seller).bind(payer).bind(gross).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO bazaar_settlements(id,listing_id,buyer,seller,currency,amount,commission,seller_net,reservation,idempotency_key,completed_at)
                 VALUES($1,$2,$3,$4,'coins',$5,$5-450,450,$2,'fixture',now())")
        .bind(sale).bind(listing).bind(payer).bind(seller).bind(gross).execute(&mut *tx).await?;
        sqlx::query(
            "INSERT INTO wallet_operations(id,kind,account_id,counterparty_id,amount,reference_id)
                 VALUES($1,'capture',$2,$3,$4,$5)",
        )
        .bind(capture)
        .bind(payer)
        .bind(seller)
        .bind(gross)
        .bind(sale)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta)
                 VALUES($1,$2,$3,$4,0)",
        )
        .bind(Uuid::now_v7())
        .bind(capture)
        .bind(payer)
        .bind(payer_balance - order.coins)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
        "INSERT INTO wallet_lot_allocations(operation_id,position,purchase_id,coins,was_pending)
                 VALUES($1,1,$2,$3,false)",
    )
    .bind(capture)
    .bind(order.order_id)
    .bind(gross)
    .execute(&mut *tx)
    .await?;
        wallet::bazaar_funding::credit_sale_in(&mut tx, capture, sale, seller, gross, 450).await?;
        tx.commit().await?;
        Ok(SellerSale {
            service,
            provider,
            payer,
            seller,
            order,
            intent_id,
            provider_reference,
            listing,
            sale,
        })
    }

    async fn seller_reversal(spent: i64, first_state: IntentState) -> TestResult {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let (admin, pool, schema) = payment_test_pool().await?;
        let SellerSale {
            service,
            provider,
            payer,
            seller,
            order,
            intent_id,
            provider_reference,
            listing,
            sale,
        } = seller_sale(&pool, 499, 0).await?;
        let host = Host(pool.clone());
        if spent > 0 {
            let mut tx = pool.begin().await?;
            host.ledger()
                .with_coin_maturity(true)
                .adjust_in(
                    &mut tx,
                    Uuid::now_v7(),
                    seller,
                    -spent,
                    seller,
                    "seller-spend-fixture",
                )
                .await?;
            tx.commit().await?;
        }
        // Unrelated mature funds must be left alone even when proceeds are short.
        let mut tx = pool.begin().await?;
        host.credit_in(&mut tx, Uuid::now_v7(), seller, 25).await?;
        tx.commit().await?;
        let event = |state, event_id: &str| {
            serde_json::to_vec(&PaymentEvent {
                event_id: event_id.to_owned(),
                intent_id,
                provider_reference: provider_reference.clone(),
                amount: Amount {
                    minor_units: order.price.minor_units,
                    currency: order.price.currency.clone(),
                },
                state,
            })
        };
        let body = event(first_state, "seller-reversal")?;
        let sig = provider.sign(&body)?;
        assert_eq!(service.webhook(&body, &sig).await?, WebhookOutcome::Applied);
        assert_eq!(service.webhook(&body, &sig).await?, WebhookOutcome::Replay);
        if first_state == IntentState::Refunded {
            let body = event(IntentState::Chargeback, "seller-later-chargeback")?;
            assert_eq!(
                service.webhook(&body, &provider.sign(&body)?).await?,
                WebhookOutcome::Applied
            );
        }
        let reversal: (Uuid, Uuid, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT r.payer_account_id,c.seller,c.gross,c.net,c.commission,c.debited
         FROM bazaar_chargeback_allocations c
         JOIN coin_purchase_reversals r ON r.id=c.reversal_id
         WHERE c.sale_allocation_id=(SELECT id FROM wallet_bazaar_sale_allocations WHERE sale_id=$1)",
    ).bind(sale).fetch_one(&pool).await?;
        assert_eq!(reversal, (payer, seller, 499, 450, 49, 450 - spent));
        assert_eq!(host.ledger().balance(seller).await?.available, 25);
        assert_eq!(host.ledger().balance(payer).await?.available, 0);
        let mut tx = pool.begin().await?;
        assert_eq!(wallet::outstanding_debt(&mut tx, seller).await?, spent);
        assert_eq!(wallet::outstanding_debt(&mut tx, payer).await?, 1);
        if spent > 0 {
            assert!(matches!(
                wallet::unlocked_in(&mut tx, seller).await,
                Err(wallet::Error::Refused(wallet::Refusal::DebtOutstanding))
            ));
            host.credit_in(&mut tx, Uuid::now_v7(), seller, spent + 10)
                .await?;
            assert_eq!(wallet::outstanding_debt(&mut tx, seller).await?, 0);
        }
        tx.commit().await?;
        assert_eq!(
            host.ledger().balance(seller).await?.available,
            25 + if spent > 0 { 10 } else { 0 }
        );
        assert_eq!(sqlx::query_scalar::<_,i64>(
        "SELECT count(*) FROM audit_log WHERE action='coin_purchase.reversal_recorded' AND target=$1",
    ).bind(order.order_id.to_string()).fetch_one(&pool).await?,1);
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT state::text FROM bazaar_listings WHERE id=$1")
                .bind(listing)
                .fetch_one(&pool)
                .await?,
            "completed"
        );

        pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
        admin.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn bazaar_chargeback_debits_seller_and_replays() -> TestResult {
        seller_reversal(0, IntentState::Chargeback).await
    }

    #[tokio::test]
    async fn bazaar_chargeback_records_seller_shortfall_once() -> TestResult {
        seller_reversal(225, IntentState::Refunded).await
    }

    async fn provider_full_recovery(payer_debit: i64, bazaar_gross: i64) -> TestResult {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let (admin, pool, schema) = payment_test_pool().await?;
        let SellerSale {
            service,
            provider,
            payer,
            seller,
            order,
            provider_reference,
            ..
        } = seller_sale(&pool, bazaar_gross, payer_debit).await?;
        let ledger = Host(pool.clone()).ledger();
        assert_eq!(ledger.balance(payer).await?.available, payer_debit);
        assert_eq!(ledger.balance(seller).await?.available, 450);
        let paid = service.order(payer, order.request_id).await?;
        assert!(paid.receipt_id.is_some());
        let service = Arc::new(service);
        let secret = "provider-full-recovery-secret-0123456789abcdef";
        let settings = WebhookSettings::from_lookup(|key| match key {
            "PORTAL_PAYMENTS_PROVIDER_WEBHOOK_ENABLED" => Some("true".into()),
            "PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET" => Some(secret.into()),
            _ => None,
        })
        .ok_or("invalid provider webhook settings")?;
        let app = router(Some(Arc::new(ProviderWebhook::new(
            pool.clone(),
            service.clone(),
            provider,
            settings,
        ))));
        let body = serde_json::to_vec(&json!({
            "version": 1,
            "event_id": "full-recovery",
            "type": "chargeback",
            "order_reference": provider_reference,
            "amount": {"minor_units": order.price.minor_units, "currency": order.price.currency},
        }))?;
        let timestamp = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs(),
        )?;
        let signature =
            sign(secret.as_bytes(), timestamp, &body).ok_or("cannot sign provider event")?;
        for replay in [false, true] {
            let request = Request::post(PATH)
                .header(header::CONTENT_TYPE, "application/json")
                .header(TIMESTAMP_HEADER, timestamp)
                .header(SIGNATURE_HEADER, &signature)
                .body(Body::from(body.clone()))?;
            let response = app.clone().oneshot(request).await?;
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "provider replay={replay}"
            );
            assert_eq!(
                serde_json::from_slice::<Value>(&to_bytes(response.into_body(), 1024).await?)?,
                json!({"version": 1, "event_id": "full-recovery", "outcome": "applied", "replay": replay})
            );
        }
        let reversal: (String, i64, i64, i64, i64) = sqlx::query_as(
            "SELECT r.outcome,r.coins,r.debited,r.bazaar_allocated,a.debited
             FROM coin_purchase_reversals r
             JOIN bazaar_chargeback_allocations a ON a.reversal_id=r.id
             WHERE r.order_id=$1",
        )
        .bind(order.order_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            reversal,
            (
                "debited".into(),
                order.coins,
                payer_debit,
                bazaar_gross,
                450
            )
        );
        let (payer_op, seller_op): (Uuid, Uuid) = sqlx::query_as(
            "SELECT r.id,a.debit_operation_id FROM coin_purchase_reversals r
             JOIN bazaar_chargeback_allocations a ON a.reversal_id=r.id WHERE r.order_id=$1",
        )
        .bind(order.order_id)
        .fetch_one(&pool)
        .await?;
        let keys = [payer_op, seller_op, Uuid::nil()];
        let payer_names = oteryn_store::web::history_view::adjustments(&pool, payer, &keys).await?;
        let seller_names =
            oteryn_store::web::history_view::adjustments(&pool, seller, &keys).await?;
        assert_eq!(payer_names.len(), usize::from(payer_debit > 0));
        assert_eq!(
            payer_names.get(&payer_op).map(String::as_str),
            (payer_debit > 0).then_some("payment_reversal")
        );
        assert_eq!(seller_names.len(), 1);
        assert_eq!(
            seller_names.get(&seller_op).map(String::as_str),
            Some("seller_reversal")
        );
        assert_eq!(ledger.balance(payer).await?.available, 0);
        assert_eq!(ledger.balance(seller).await?.available, 0);
        let reversed = service.order(payer, order.request_id).await?;
        assert_eq!(reversed.state, OrderState::Chargeback);
        assert!(!reversed.review_required);
        assert_eq!(reversed.receipt_id, paid.receipt_id);
        let journal: String = sqlx::query_scalar(
            "SELECT outcome FROM payment_provider_webhook_events WHERE event_id='full-recovery'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(journal, "applied");
        pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
        admin.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn provider_chargeback_fully_recovers_with_zero_payer_debit() -> TestResult {
        provider_full_recovery(0, 500).await
    }

    #[tokio::test]
    async fn provider_chargeback_fully_recovers_with_nonzero_payer_debit() -> TestResult {
        provider_full_recovery(1, 499).await
    }

    #[tokio::test]
    async fn dispute_carry_seller_splits() -> TestResult {
        let (admin, pool, schema) = payment_test_pool().await?;
        let sale = seller_sale(&pool, 500, 0).await?;
        // At 500 coins / 499 minor units every full split carries one coin.
        for (first, spent) in (1..499).map(|n| (n, 0)).chain([(124, 450), (375, 200)]) {
            let mut tx = pool.begin().await?;
            if spent > 0 {
                Host(pool.clone())
                    .ledger()
                    .with_coin_maturity(true)
                    .adjust_in(
                        &mut tx,
                        Uuid::now_v7(),
                        sale.seller,
                        -spent,
                        sale.seller,
                        "fixture seller spend",
                    )
                    .await?;
            }
            for (name, units, won) in [
                ("dp_first", first, false),
                ("dp_second", 499 - first, false),
                ("dp_first", first, true),
                ("dp_second", 499 - first, true),
            ] {
                let event = CoinEvent {
                    event_id: format!("{name}_{won}"),
                    intent_id: sale.intent_id,
                    provider_reference: sale.provider_reference.clone(),
                    amount: Amount {
                        minor_units: units,
                        currency: sale.order.price.currency.clone(),
                    },
                    state: EventState::Chargeback,
                };
                sqlx::query("INSERT INTO stripe_events(event_id,body_sha256,outcome) VALUES($1,$2,'pending')")
                    .bind(&event.event_id).bind(&[0_u8;32][..]).execute(&mut *tx).await?;
                if won {
                    let order =
                        reversal_order(&mut tx, sale.intent_id, sale.service.provider.name())
                            .await?;
                    assert_eq!(
                        reinstate_dispute(&mut tx, &event, &order, name).await?,
                        Some(Outcome::Applied)
                    );
                    let remaining = if name == "dp_first" { 499 - first } else { 0 };
                    let balance: i64 = sqlx::query_scalar(
                        "SELECT sum(available_delta)::bigint FROM wallet_entries WHERE account_id=$1",
                    )
                    .bind(sale.seller)
                    .fetch_one(&mut *tx)
                    .await?;
                    let expected = 450 - spent - remaining * 450 / 500;
                    assert_eq!(balance, expected.max(0), "split {first}");
                    assert_eq!(
                        wallet::outstanding_debt(&mut tx, sale.seller).await?,
                        (-expected).max(0)
                    );
                } else {
                    assert_eq!(
                        sale.service
                            .capture_reversal_in(&mut tx, &event, CapturePhase::Lost(name, true))
                            .await?,
                        Some(Outcome::Applied)
                    );
                }
            }
            tx.rollback().await?;
        }
        pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
        Ok(())
    }

    #[tokio::test]
    async fn bazaar_chargeback_successive_dispute_wins_restore_each_seller_debit() -> TestResult {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let (admin, pool, schema) = payment_test_pool().await?;
        let sale = seller_sale(&pool, 499, 0).await?;
        let host = Host(pool.clone());
        for dispute in ["first_dispute", "second_dispute"] {
            let mut event = CoinEvent {
                event_id: format!("{dispute}_loss"),
                intent_id: sale.intent_id,
                provider_reference: sale.provider_reference.clone(),
                amount: Amount {
                    minor_units: 125,
                    currency: sale.order.price.currency.clone(),
                },
                state: EventState::Chargeback,
            };
            let mut tx = pool.begin().await?;
            sqlx::query(
                "INSERT INTO stripe_events(event_id,body_sha256,outcome) VALUES($1,$2,'pending')",
            )
            .bind(&event.event_id)
            .bind(&[0_u8; 32][..])
            .execute(&mut *tx)
            .await?;
            assert!(matches!(
                sale.service
                    .capture_reversal_in(&mut tx, &event, CapturePhase::Lost(dispute, true))
                    .await?,
                Some(Outcome::Applied)
            ));
            tx.commit().await?;
            assert_eq!(host.ledger().balance(sale.seller).await?.available, 338);

            event.event_id = format!("{dispute}_win");
            let mut tx = pool.begin().await?;
            sqlx::query(
                "INSERT INTO stripe_events(event_id,body_sha256,outcome) VALUES($1,$2,'pending')",
            )
            .bind(&event.event_id)
            .bind(&[0_u8; 32][..])
            .execute(&mut *tx)
            .await?;
            lock_gate(&mut tx).await?;
            let order =
                reversal_order(&mut tx, sale.intent_id, sale.service.provider.name()).await?;
            lock_wallets(&mut tx, order.id, sale.payer).await?;
            assert!(matches!(
                reinstate_dispute(&mut tx, &event, &order, dispute).await?,
                Some(Outcome::Applied)
            ));
            assert!(matches!(
                reinstate_dispute(&mut tx, &event, &order, dispute).await?,
                Some(Outcome::Ignored)
            ));
            tx.commit().await?;
            assert_eq!(host.ledger().balance(sale.seller).await?.available, 450);
        }
        pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
        Ok(())
    }

    #[tokio::test]
    async fn partial_reversal_waits_for_handoff_and_preserves_seller_tranches() -> TestResult {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let (admin, pool, schema) = payment_test_pool().await?;
        let sale = seller_sale(&pool, 499, 1).await?;
        let host = Host(pool.clone());
        let mut tx = pool.begin().await?;
        host.ledger()
            .with_coin_maturity(true)
            .adjust_in(
                &mut tx,
                Uuid::now_v7(),
                sale.seller,
                -200,
                sale.seller,
                "seller fixture spend",
            )
            .await?;
        let listing = Uuid::now_v7();
        let reserve = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at,
                 leader,leader_max,reservation,tibia_funding,mature_coin_funding)
             VALUES($1,$2,'character','auction','coins',1,false,'awaiting_delivery',now(),$3,1,$1,true,true)"
        ).bind(listing).bind(sale.seller).bind(sale.payer).execute(&mut *tx).await?;
        sqlx::query(
            "INSERT INTO wallet_operations(id,kind,account_id,amount,reference_id)
             VALUES($1,'reserve',$2,1,$3)",
        )
        .bind(reserve)
        .bind(sale.payer)
        .bind(listing)
        .execute(&mut *tx)
        .await?;
        wallet::bazaar_funding::reserve_in(&mut tx, reserve, (listing, sale.payer), 1).await?;
        sqlx::query("INSERT INTO bazaar_coin_holds(id,account_id,amount) VALUES($1,$2,1)")
            .bind(listing)
            .bind(sale.payer)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO bazaar_game_outbox(operation_id,issuance_key,listing_id,actor_id,command,
                 source_revision,intent,binding_digest,projection_epoch,recovery_generation)
             VALUES($1,'pending-reversal-fixture',$2,$3,'BindBazaarCharacterTransfer',1,$4,repeat('a',64),1,1)",
        ).bind(Uuid::now_v7()).bind(listing).bind(sale.payer)
         .bind(json!({"purpose":"BAZAAR_SETTLEMENT"}).to_string()).execute(&mut *tx).await?;
        tx.commit().await?;

        for (event_id, amount, gross, net) in [
            ("evt_first", 124, 124, 111),
            ("evt_second", 250, 250, 225),
            ("evt_whole", 499, 499, 450),
        ] {
            let event = CoinEvent {
                event_id: event_id.into(),
                intent_id: sale.intent_id,
                provider_reference: sale.provider_reference.clone(),
                amount: Amount {
                    minor_units: amount,
                    currency: sale.order.price.currency.clone(),
                },
                state: EventState::Refunded,
            };
            let mut tx = pool.begin().await?;
            sqlx::query(
                "INSERT INTO stripe_events(event_id,body_sha256,outcome) VALUES($1,$2,'pending')",
            )
            .bind(event_id)
            .bind(&[0_u8; 32][..])
            .execute(&mut *tx)
            .await?;
            let mut outcome = sale
                .service
                .capture_reversal_in(&mut tx, &event, CapturePhase::Refund)
                .await?;
            if event_id == "evt_first" {
                assert_eq!(outcome, None);
                tx.commit().await?;
                assert_eq!(host.ledger().balance(sale.seller).await?.available, 250);
                tx = pool.begin().await?;
                assert!(waiting(&mut tx, sale.order.order_id, event_id).await?);
                // The Game reconciliation fixture established terminal non-delivery.
                let returned = Uuid::now_v7();
                sqlx::query(
                    "INSERT INTO bazaar_game_outbox(operation_id,issuance_key,listing_id,actor_id,command,
                         source_revision,intent,binding_digest,projection_epoch,recovery_generation)
                     VALUES($1,'pending-reversal-return',$2,$3,'UnlockBazaarCharacter',2,'{}',repeat('b',64),1,1)",
                ).bind(returned).bind(listing).bind(sale.seller).execute(&mut *tx).await?;
                sqlx::query(
                    "INSERT INTO bazaar_authority_compensations(listing_id,return_operation_id,recovery_generation)
                     VALUES($1,$2,1)",
                ).bind(listing).bind(returned).execute(&mut *tx).await?;
                sqlx::query("UPDATE bazaar_listings SET state='cancelled' WHERE id=$1")
                    .bind(listing)
                    .execute(&mut *tx)
                    .await?;
                outcome = sale
                    .service
                    .capture_reversal_in(&mut tx, &event, CapturePhase::Refund)
                    .await?;
            }
            assert_eq!(outcome, Some(Outcome::Applied));
            let tranches: (i64, i64, i64) = sqlx::query_as(
                "SELECT sum(r.gross)::bigint,sum(r.net)::bigint,sum(r.commission)::bigint
                 FROM bazaar_capture_reversal_allocations r JOIN wallet_bazaar_sale_allocations a
                 ON a.id=r.sale_allocation_id WHERE a.sale_id=$1",
            )
            .bind(sale.sale)
            .fetch_one(&mut *tx)
            .await?;
            assert_eq!(tranches, (gross, net, gross - net));
            tx.commit().await?;
        }
        let mut tx = pool.begin().await?;
        assert_eq!(wallet::outstanding_debt(&mut tx, sale.seller).await?, 200);
        assert_eq!(wallet::outstanding_debt(&mut tx, sale.payer).await?, 0);
        let active: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM bazaar_reversal_waits WHERE order_id=$1)",
        )
        .bind(sale.order.order_id)
        .fetch_one(&mut *tx)
        .await?;
        assert!(!active);
        tx.commit().await?;
        assert_eq!(host.ledger().balance(sale.seller).await?.available, 0);
        assert_eq!(host.ledger().balance(sale.payer).await?.available, 0);
        pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
        Ok(())
    }
}
