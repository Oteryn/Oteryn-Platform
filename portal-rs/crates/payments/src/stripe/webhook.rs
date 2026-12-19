use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::http::HeaderMap;
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{Acquire, Postgres, Transaction};
use uuid::Uuid;

use super::StripeProvider;
use crate::{
    Amount, Error, IntentState, PaymentEvent, PaymentProvider,
    coin::{CoinEvent, EventState, canonical_id},
    coin_store::{CapturePhase, CoinPurchases},
    provider_webhook::{Delivery, Outcome, TOLERANCE_SECONDS, single, unhex},
};

pub(crate) const SIGNATURE_HEADER: &str = "stripe-signature";
pub(crate) const MAX_BODY_BYTES: usize = 128 * 1024;

pub(super) fn now() -> Result<i64, Error> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::Unavailable)?;
    i64::try_from(timestamp.as_secs()).map_err(|_| Error::Unavailable)
}

pub(super) fn verify(secret: &[u8], body: &[u8], header: &[u8], now: i64) -> Result<(), Error> {
    let header = std::str::from_utf8(header).map_err(|_| Error::BadSignature)?;
    let mut timestamp = None;
    let mut signatures = Vec::new();
    for field in header.split(',') {
        let (key, value) = field.trim().split_once('=').ok_or(Error::BadSignature)?;
        match key {
            "t" if timestamp.is_none()
                && (1..=12).contains(&value.len())
                && value.bytes().all(|b| b.is_ascii_digit()) =>
            {
                timestamp = Some(value)
            }
            "t" => return Err(Error::BadSignature),
            "v1" if value.len() == 64 => {
                signatures.push(unhex(value).ok_or(Error::BadSignature)?);
            }
            "v1" => return Err(Error::BadSignature),
            _ if !key.is_empty() && !value.is_empty() => {}
            _ => return Err(Error::BadSignature),
        }
    }
    let raw = timestamp.ok_or(Error::BadSignature)?;
    let timestamp: i64 = raw.parse().map_err(|_| Error::BadSignature)?;
    if now.abs_diff(timestamp) > TOLERANCE_SECONDS as u64 {
        return Err(Error::BadSignature);
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).map_err(|_| Error::BadSignature)?;
    mac.update(raw.as_bytes());
    mac.update(b".");
    mac.update(body);
    let matched = signatures.iter().fold(false, |matched, signature| {
        matched | mac.clone().verify_slice(signature).is_ok()
    });
    if matched {
        Ok(())
    } else {
        Err(Error::BadSignature)
    }
}

#[derive(Deserialize)]
struct Envelope {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    livemode: bool,
    data: Data,
}

#[derive(Deserialize)]
struct Data {
    object: serde_json::Value,
}

#[derive(Deserialize)]
struct Checkout {
    id: String,
    client_reference_id: String,
    metadata: CheckoutMetadata,
    payment_intent: Option<String>,
    amount_total: i64,
    currency: String,
    payment_status: String,
}

#[derive(Deserialize)]
struct CheckoutMetadata {
    purchase_id: Uuid,
}

#[derive(Deserialize)]
struct Charge {
    id: Option<String>,
    payment_intent: Option<String>,
    amount: i64,
    amount_refunded: i64,
    currency: String,
}

#[derive(Deserialize)]
struct Dispute {
    charge: Option<String>,
    id: String,
    payment_intent: Option<String>,
    amount: i64,
    currency: String,
    status: String,
    #[serde(default)]
    balance_transactions: Vec<BalanceTransaction>,
}

#[derive(Deserialize)]
pub(super) struct BalanceTransaction {
    id: Option<String>,
    amount: i64,
    currency: Option<String>,
    reporting_category: Option<String>,
}

pub(super) fn dispute_debit_proven(
    transactions: &[BalanceTransaction],
    currency: &str,
    amount: i64,
) -> bool {
    let mut seen = std::collections::BTreeSet::new();
    let mut principal = 0i128;
    for entry in transactions {
        let Some(id) = entry.id.as_deref().filter(|id| stripe_id(id, "txn_")) else {
            return false;
        };
        if entry.currency.as_deref() != Some(currency) || !seen.insert(id) {
            return false;
        }
        match (entry.reporting_category.as_deref(), entry.amount) {
            (Some("dispute"), ..=-1) | (Some("dispute_reversal"), 1..) => {
                principal += i128::from(entry.amount);
            }
            _ => return false,
        }
    }
    principal == -i128::from(amount)
}

pub(super) enum Target {
    Session { order: Uuid, session: String },
    PaymentIntent,
}

pub(super) struct Effect {
    pub(super) target: Target,
    pub(super) payment_intent: Option<String>,
    pub(super) amount: Amount,
    pub(super) state: EventState,
    won: bool,
    dispute_debit_proven: bool,
    dispute: Option<String>,
    charge_amount: Option<i64>,
    charge_id: Option<String>,
}

pub(super) struct Event {
    id: String,
    kind: String,
    pub(super) effect: Option<Effect>,
}

pub(super) fn dispute_id(value: &str) -> bool {
    stripe_id(value, "dp_") || stripe_id(value, "du_")
}

pub(super) fn stripe_id(value: &str, prefix: &str) -> bool {
    value.starts_with(prefix)
        && value.len() > prefix.len()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub(super) fn parse(body: &[u8], live: bool) -> Result<Event, Error> {
    let envelope: Envelope = serde_json::from_slice(body).map_err(|_| Error::InvalidInput)?;
    if envelope.livemode != live || !stripe_id(&envelope.id, "evt_") {
        return Err(Error::InvalidInput);
    }
    let invalid = |_| Error::InvalidInput;
    let effect = match envelope.kind.as_str() {
        "checkout.session.completed"
        | "checkout.session.async_payment_succeeded"
        | "checkout.session.async_payment_failed"
        | "checkout.session.expired" => {
            let session: Checkout =
                serde_json::from_value(envelope.data.object).map_err(invalid)?;
            let order = canonical_id(&session.client_reference_id).ok_or(Error::InvalidInput)?;
            if !stripe_id(&session.id, "cs_") || session.metadata.purchase_id != order {
                return Err(Error::InvalidInput);
            }
            let state = match (&*envelope.kind, &*session.payment_status) {
                (
                    "checkout.session.completed" | "checkout.session.async_payment_succeeded",
                    "paid",
                ) => {
                    if session.payment_intent.is_none() {
                        return Err(Error::InvalidInput);
                    }
                    EventState::Succeeded
                }
                ("checkout.session.completed", "unpaid") => EventState::Pending,
                (
                    "checkout.session.async_payment_failed" | "checkout.session.expired",
                    "unpaid",
                ) => EventState::Failed,
                _ => return Err(Error::InvalidInput),
            };
            Some(Effect {
                target: Target::Session {
                    order,
                    session: session.id,
                },
                payment_intent: session.payment_intent,
                amount: Amount {
                    minor_units: session.amount_total,
                    currency: session.currency,
                },
                state,
                won: false,
                dispute_debit_proven: false,
                dispute: None,
                charge_amount: None,
                charge_id: None,
            })
        }
        "charge.refunded" => {
            let charge: Charge = serde_json::from_value(envelope.data.object).map_err(invalid)?;
            charge.payment_intent.map(|payment_intent| Effect {
                target: Target::PaymentIntent,
                payment_intent: Some(payment_intent),
                amount: Amount {
                    minor_units: charge.amount_refunded,
                    currency: charge.currency,
                },
                state: EventState::Refunded,
                won: false,
                dispute_debit_proven: false,
                dispute: None,
                charge_amount: Some(charge.amount),
                charge_id: charge.id,
            })
        }
        "charge.dispute.created" | "charge.dispute.closed" => {
            let dispute: Dispute = serde_json::from_value(envelope.data.object).map_err(invalid)?;
            if !dispute_id(&dispute.id) {
                return Err(Error::InvalidInput);
            }
            let won = match (&*envelope.kind, &*dispute.status) {
                ("charge.dispute.closed", "won") => true,
                ("charge.dispute.closed", "lost")
                | (
                    "charge.dispute.created",
                    "needs_response"
                    | "under_review"
                    | "appeal_needs_response"
                    | "appeal_under_review",
                ) => false,
                (
                    _,
                    "warning_needs_response"
                    | "warning_under_review"
                    | "warning_closed"
                    | "prevented",
                ) => {
                    return Ok(Event {
                        id: envelope.id,
                        kind: envelope.kind,
                        effect: None,
                    });
                }
                _ => return Err(Error::InvalidInput),
            };
            let dispute_debit_proven = dispute_debit_proven(
                &dispute.balance_transactions,
                &dispute.currency,
                dispute.amount,
            );
            dispute.payment_intent.map(|payment_intent| Effect {
                target: Target::PaymentIntent,
                payment_intent: Some(payment_intent),
                amount: Amount {
                    minor_units: dispute.amount,
                    currency: dispute.currency,
                },
                state: EventState::Chargeback,
                won,
                dispute_debit_proven,
                dispute: Some(dispute.id),
                charge_amount: None,
                charge_id: dispute.charge,
            })
        }
        _ => None,
    };
    let mut event = Event {
        id: envelope.id,
        kind: envelope.kind,
        effect,
    };
    if let Some(effect) = &mut event.effect {
        effect.amount.currency.make_ascii_uppercase();
        if effect
            .payment_intent
            .as_deref()
            .is_some_and(|id| !stripe_id(id, "pi_"))
        {
            return Err(Error::InvalidInput);
        }
    }
    Ok(event)
}

impl Event {
    /// Checkout sessions carry our intent ID as their reference. Charge and
    /// dispute events need the durable PaymentIntent binding in `Service`.
    pub(super) fn payment_event(self) -> Result<PaymentEvent, Error> {
        let effect = self.effect.ok_or(Error::InvalidInput)?;
        effect.amount.validate()?;
        let Target::Session { order, session } = effect.target else {
            return Err(Error::InvalidInput);
        };
        Ok(PaymentEvent {
            event_id: self.id,
            intent_id: order,
            provider_reference: session,
            amount: effect.amount,
            state: match effect.state {
                EventState::Pending => IntentState::Pending,
                EventState::Succeeded => IntentState::Succeeded,
                EventState::Failed => IntentState::Failed,
                _ => return Err(Error::InvalidInput),
            },
        })
    }
}

#[derive(Debug)]
pub(crate) struct Service {
    pub(crate) provider: StripeProvider,
    pub(crate) coins: Arc<CoinPurchases>,
}

#[derive(sqlx::FromRow)]
struct Binding {
    id: Uuid,
    intent: Uuid,
    payer: Uuid,
    session: Option<String>,
    payment_intent: Option<String>,
    reference: Option<String>,
    charge_id: Option<String>,
    captured: bool,
    delivered: bool,
    minor_units: i64,
    currency: String,
}

impl Service {
    pub(crate) fn verify(&self, headers: &HeaderMap, body: &[u8]) -> bool {
        single(headers, SIGNATURE_HEADER).is_some_and(|signature| {
            self.provider
                .verify_webhook_signature(body, signature.as_bytes())
                .is_ok()
        })
    }

    pub(crate) async fn deliver_verified(&self, body: &[u8]) -> Delivery {
        if let Some(merchant) = self.provider.merchant() {
            return self.deliver_qualified(merchant, body).await;
        }
        let Ok(event) = parse(body, self.provider.live) else {
            return Delivery::Invalid;
        };
        self.record(&event, &Sha256::digest(body))
            .await
            .unwrap_or(Delivery::Unavailable)
    }

    async fn record(&self, event: &Event, digest: &[u8]) -> Result<Delivery, Error> {
        let mut tx = self.provider.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        sqlx::query("INSERT INTO stripe_events(event_id,body_sha256,outcome) VALUES($1,$2,'pending') ON CONFLICT DO NOTHING")
            .bind(&event.id).bind(digest).execute(&mut *tx).await?;
        let (stored, status): (Vec<u8>, String) = sqlx::query_as(
            "SELECT body_sha256,outcome FROM stripe_events WHERE event_id=$1 FOR UPDATE",
        )
        .bind(&event.id)
        .fetch_one(&mut *tx)
        .await?;
        if stored != digest {
            audit(&mut tx, event, None, "replay_conflict").await?;
            tx.commit().await?;
            return Ok(Delivery::Conflict);
        }
        if status != "pending" {
            return Ok(Delivery::Replay {
                event_id: event.id.clone(),
                outcome: Outcome::parse(&status).ok_or(Error::InvalidInput)?,
            });
        }
        let outcome = if let Some(effect) = &event.effect {
            self.apply(&mut tx, event, effect).await?
        } else {
            Some(Outcome::Ignored)
        };
        let Some(outcome) = outcome else {
            // The existing Bazaar flow can commit a funding fence and require
            // another delivery before it can finish the reversal.
            tx.commit().await?;
            return Ok(Delivery::Unavailable);
        };
        sqlx::query(
            "UPDATE stripe_events SET outcome=$2,pending_loss_order=NULL,pending_loss_dispute=NULL,pending_loss_amount=NULL WHERE event_id=$1",
        )
        .bind(&event.id)
        .bind(outcome.as_str())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        let event_id = event.id.clone();
        Ok(match outcome {
            Outcome::Applied | Outcome::Ignored => Delivery::Accepted { event_id, outcome },
            _ => Delivery::Refused { event_id, outcome },
        })
    }

    async fn apply(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        event: &Event,
        effect: &Effect,
    ) -> Result<Option<Outcome>, Error> {
        let (order, session) = match &effect.target {
            Target::Session { order, session } => (Some(*order), Some(session.as_str())),
            Target::PaymentIntent => (None, None),
        };
        let binding: Option<Binding> = sqlx::query_as(
            "SELECT o.id,o.payment_intent_id AS intent,o.payer_account_id AS payer,s.session_id AS session,
                    s.payment_intent,i.provider_reference AS reference,s.charge_id,
                    s.captured_at IS NOT NULL AS captured,o.receipt_id IS NOT NULL AS delivered,o.minor_units,o.currency
             FROM stripe_checkouts s JOIN coin_purchase_orders o ON o.id=s.order_id
             LEFT JOIN payment_intents i ON i.id=o.payment_intent_id AND i.provider='stripe'
             WHERE o.environment=$1 AND (o.id=$2 OR ($2 IS NULL AND s.payment_intent=$3))
             FOR UPDATE OF s",
        )
        .bind(&self.provider.environment)
        .bind(order)
        .bind(&effect.payment_intent)
        .fetch_optional(&mut **tx)
        .await?;
        let Some(binding) = binding else {
            // Charge events can precede Checkout's PaymentIntent binding.
            return if order.is_none() {
                Err(Error::Unavailable)
            } else {
                Ok(Some(Outcome::UnknownOrder))
            };
        };
        let reference = binding
            .session
            .as_deref()
            .or(session)
            .ok_or(Error::Unavailable)?;
        let refund = effect.state == EventState::Refunded;
        let dispute = effect.state == EventState::Chargeback;
        let reversal = refund || dispute;
        let incremental = reversal && !self.provider.live && self.coins.capture_reversals_enabled();
        let amount_matches = if reversal {
            (1..=binding.minor_units).contains(&effect.amount.minor_units)
        } else {
            binding.minor_units == effect.amount.minor_units
        };
        if !amount_matches
            || binding.currency != effect.amount.currency
            || effect
                .charge_amount
                .is_some_and(|amount| amount != binding.minor_units)
            || binding
                .reference
                .as_deref()
                .is_some_and(|stored| stored != reference)
            || session.is_some_and(|session| session != reference)
            || matches!((&binding.payment_intent, &effect.payment_intent), (Some(old), Some(new)) if old != new)
        {
            audit(tx, event, Some(binding.id), "binding_or_amount_mismatch").await?;
            return Ok(Some(Outcome::Rejected));
        }
        let whole_before_delivery = incremental
            && !binding.delivered
            && !effect.won
            && event.kind != "charge.dispute.created"
            && effect.amount.minor_units == binding.minor_units;
        if whole_before_delivery
            && binding
                .charge_id
                .as_ref()
                .is_some_and(|id| Some(id) != effect.charge_id.as_ref())
        {
            return Ok(Some(Outcome::Rejected));
        }
        if incremental && !whole_before_delivery {
            if !binding.captured {
                return Ok(None);
            }
            let Some(charge) = effect
                .charge_id
                .as_deref()
                .filter(|id| stripe_id(id, "ch_"))
            else {
                return Ok(Some(Outcome::Rejected));
            };
            if binding
                .charge_id
                .as_deref()
                .is_some_and(|stored| stored != charge)
            {
                return Ok(Some(Outcome::Rejected));
            }
            let phase = match effect.dispute.as_deref() {
                Some(id) if effect.won => CapturePhase::Won(id),
                Some(id) if event.kind == "charge.dispute.created" => CapturePhase::Open(id),
                Some(id) => CapturePhase::Lost(id, effect.dispute_debit_proven),
                None => CapturePhase::Refund,
            };
            let coin_event = CoinEvent {
                event_id: event.id.clone(),
                intent_id: binding.intent,
                provider_reference: reference.to_owned(),
                amount: effect.amount.clone(),
                state: effect.state,
            };
            let mut attempt = tx.begin().await?;
            let bound = sqlx::query("UPDATE stripe_checkouts SET charge_id=$2 WHERE order_id=$1")
                .bind(binding.id)
                .bind(charge)
                .execute(&mut *attempt)
                .await;
            if matches!(&bound, Err(sqlx::Error::Database(error)) if error.is_unique_violation()) {
                attempt.rollback().await?;
                return Ok(Some(Outcome::Rejected));
            }
            bound?;
            return match self
                .coins
                .capture_reversal_in(&mut attempt, &coin_event, phase)
                .await
            {
                Ok(outcome) => {
                    attempt.commit().await?;
                    Ok(outcome)
                }
                Err(Error::InvalidInput | Error::IllegalTransition) => {
                    attempt.rollback().await?;
                    Ok(Some(Outcome::Rejected))
                }
                Err(error) => Err(error),
            };
        }

        if binding.reference.is_none() {
            // A signed session can arrive after Stripe accepted a timed-out
            // request. The attempt, purchase metadata and price bind it to the
            // existing order even without a Checkout URL from the API.
            sqlx::query("UPDATE stripe_checkouts SET session_id=$2 WHERE order_id=$1")
                .bind(binding.id)
                .bind(reference)
                .execute(&mut **tx)
                .await?;
            sqlx::query(
                "INSERT INTO payment_intents
                    (id,account_id,provider,provider_reference,amount,currency,state)
                 VALUES ($1,$2,'stripe',$3,$4,$5,'pending')
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(binding.intent)
            .bind(binding.payer)
            .bind(reference)
            .bind(binding.minor_units)
            .bind(&binding.currency)
            .execute(&mut **tx)
            .await?;
        }
        if reversal {
            let returned =
                crate::refund_policy::stripe_refunded_minor_in(tx, binding.id, binding.intent)
                    .await?;
            if refund && returned == effect.amount.minor_units {
                return Ok(Some(Outcome::Ignored));
            }
            if !incremental && binding.charge_id.is_some() {
                // Disabling incremental recovery cannot reapply the legacy whole debit.
                return Err(Error::Disabled);
            }
            if effect.amount.minor_units != binding.minor_units
                && (!dispute || effect.amount.minor_units != binding.minor_units - returned)
            {
                audit(tx, event, Some(binding.id), "unbound_partial_reversal").await?;
                return Ok(Some(Outcome::Rejected));
            }
        }
        if event.kind == "checkout.session.expired" {
            let now = sqlx::query_scalar("SELECT clock_timestamp()")
                .fetch_one(&mut **tx)
                .await?;
            if crate::order_expiry::cancel_in(
                tx,
                binding.id,
                binding.intent,
                &self.provider.environment,
                now,
                true,
            )
            .await?
            {
                return Ok(Some(Outcome::Applied));
            }
        }
        if effect.won {
            sqlx::query("UPDATE stripe_events SET won_dispute=$2 WHERE event_id=$1")
                .bind(&event.id)
                .bind(&effect.dispute)
                .execute(&mut **tx)
                .await?;
            audit(tx, event, Some(binding.id), "dispute_won").await?;
            return Ok(Some(Outcome::Ignored));
        }
        if let Some(dispute) = &effect.dispute {
            let won: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM stripe_events WHERE won_dispute=$1)",
            )
            .bind(dispute)
            .fetch_one(&mut **tx)
            .await?;
            if won {
                return Ok(Some(Outcome::Ignored));
            }
        }
        if let Some(payment_intent) = &effect.payment_intent {
            sqlx::query(
                "UPDATE stripe_checkouts
                 SET payment_intent=$2,
                     captured_at=CASE WHEN $3 THEN COALESCE(captured_at,clock_timestamp()) ELSE captured_at END
                 WHERE order_id=$1",
            )
            .bind(binding.id)
            .bind(payment_intent)
            .bind(effect.state == EventState::Succeeded)
            .execute(&mut **tx)
            .await?;
        }
        if effect.state == EventState::Pending {
            return Ok(Some(Outcome::Ignored));
        }
        let coin_event = CoinEvent {
            event_id: event.id.clone(),
            intent_id: binding.intent,
            provider_reference: reference.to_owned(),
            // The legacy reversal service binds to the original capture and
            // subtracts the already returned coins when it books the recovery.
            amount: Amount {
                minor_units: binding.minor_units,
                currency: binding.currency,
            },
            state: effect.state,
        };
        match self.coins.verified_webhook_in(tx, &coin_event).await {
            Ok(outcome) => Ok(outcome.map(|_| Outcome::Applied)),
            Err(Error::InvalidInput) => Ok(Some(Outcome::Rejected)),
            Err(Error::NotFound) => Ok(Some(Outcome::UnknownOrder)),
            Err(Error::IllegalTransition) => {
                let state: String =
                    sqlx::query_scalar("SELECT state FROM payment_intents WHERE id=$1")
                        .bind(binding.intent)
                        .fetch_one(&mut **tx)
                        .await?;
                // Stripe can send multiple event types for the same effect.
                // A later delivery cannot undo an already applied reversal.
                if state == effect.state.as_str()
                    || (state == "chargeback" && effect.state == EventState::Refunded)
                {
                    Ok(Some(Outcome::Ignored))
                } else {
                    audit(tx, event, Some(binding.id), "illegal_transition").await?;
                    Ok(Some(Outcome::IllegalTransition))
                }
            }
            Err(error) => Err(error),
        }
    }
}

async fn audit(
    tx: &mut Transaction<'static, Postgres>,
    event: &Event,
    order: Option<Uuid>,
    reason: &str,
) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
         VALUES(NULL,'stripe.webhook_review',$1,'null'::jsonb,$2::text::jsonb,$3)",
    )
    .bind(&event.id)
    .bind(json!({"type": event.kind, "order_id": order, "reason": reason}).to_string())
    .bind(oteryn_core::new_id())
    .execute(&mut **tx)
    .await?;
    Ok(())
}
