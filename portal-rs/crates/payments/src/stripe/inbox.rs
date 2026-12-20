mod legacy_refund;

use oteryn_db::outbox::OffsetDateTime;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Acquire, PgConnection};
use std::time::Duration;
use uuid::Uuid;

use super::{
    RefundOutcome, StripeProvider,
    recovery::review,
    webhook::{BalanceTransaction, Service, dispute_debit_proven, parse, stripe_id},
};
use crate::{
    Amount, Error,
    coin::{CoinEvent, EventState},
    coin_store::CapturePhase,
    provider_webhook::{Delivery, Outcome},
};

const CAPTURE_CLOCK_SKEW: Duration = Duration::from_secs(5);

#[derive(Deserialize)]
struct Envelope {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    livemode: bool,
    account: Option<String>,
    created: i64,
    data: Data,
}

#[derive(Deserialize)]
struct Data {
    object: Value,
}

#[derive(Deserialize)]
struct Charge {
    id: String,
    payment_intent: String,
    amount: i64,
    amount_captured: i64,
    currency: String,
    captured: bool,
    status: String,
    #[serde(default)]
    payment_method_details: Value,
}

#[derive(Deserialize)]
struct ProviderRefund {
    id: String,
    payment_intent: String,
    amount: i64,
    amount_refunded: i64,
    currency: String,
}

#[derive(Deserialize)]
struct ProviderDispute {
    id: String,
    charge: String,
    payment_intent: String,
    amount: i64,
    currency: String,
    reason: String,
    status: String,
    #[serde(default)]
    balance_transactions: Vec<BalanceTransaction>,
}

#[derive(Deserialize, Serialize)]
struct Capture {
    id: String,
    timestamp: i64,
    method: String,
    market: String,
    authentication: String,
}

#[derive(Deserialize, Serialize)]
struct Dispute {
    id: String,
    capture: String,
    timestamp: i64,
    status: String,
    reason: String,
    #[serde(default)]
    debit_proven: bool,
}

#[derive(Deserialize, Serialize)]
enum Action {
    Checkout {
        order: Uuid,
        session: String,
        state: EventState,
    },
    Capture(Capture),
    Dispute(Dispute),
    Refund {
        capture: String,
        charge_amount: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        payout: Option<(Uuid, RefundOutcome)>,
    },
}

#[derive(Deserialize, Serialize)]
struct Effect {
    payment_intent: Option<String>,
    amount: Amount,
    action: Action,
}

pub(super) fn dispute_status(status: &str) -> Option<&'static str> {
    Some(match status {
        "needs_response" | "under_review" | "appeal_needs_response" | "appeal_under_review" => {
            "open"
        }
        "warning_needs_response" | "warning_under_review" => "inquiry",
        "won" => "won",
        "lost" => "lost",
        "prevented" => "prevented",
        "warning_closed" | "withdrawn" => "withdrawn",
        _ => return None,
    })
}

fn object<T: DeserializeOwned>(value: Value) -> Result<T, Error> {
    serde_json::from_value(value).map_err(|_| Error::InvalidInput)
}

fn capture_method(details: &Value) -> (String, String, String) {
    match details["type"].as_str() {
        Some("card") => {
            let market = details["card"]["country"]
                .as_str()
                .filter(|code| {
                    code.len() == 2 && code.bytes().all(|byte| byte.is_ascii_uppercase())
                })
                .unwrap_or("unknown");
            let authentication = if details["card"]["three_d_secure"]["result"] == "authenticated" {
                "3ds_authenticated"
            } else {
                "unverified"
            };
            ("card".into(), market.into(), authentication.into())
        }
        Some("blik") => ("blik".into(), "PL".into(), "unverified".into()),
        Some("p24") => ("p24".into(), "PL".into(), "unverified".into()),
        _ => ("unknown".into(), "unknown".into(), "unverified".into()),
    }
}

fn normalize(body: &[u8], env: Envelope) -> Result<Option<Effect>, Error> {
    let mut effect = match env.kind.as_str() {
        "charge.succeeded" | "charge.captured" => {
            let charge: Charge = object(env.data.object)?;
            if !stripe_id(&charge.id, "ch_") || charge.status != "succeeded" {
                return Err(Error::InvalidInput);
            }
            if !charge.captured {
                return Ok(None);
            }
            if charge.amount != charge.amount_captured {
                return Err(Error::InvalidInput);
            }
            let (method, market, authentication) = capture_method(&charge.payment_method_details);
            Effect {
                payment_intent: Some(charge.payment_intent),
                amount: Amount {
                    minor_units: charge.amount,
                    currency: charge.currency,
                },
                action: Action::Capture(Capture {
                    id: charge.id,
                    timestamp: env.created,
                    method,
                    market,
                    authentication,
                }),
            }
        }
        "charge.refunded" => {
            let refund: ProviderRefund = object(env.data.object)?;
            if !stripe_id(&refund.id, "ch_") || refund.amount_refunded > refund.amount {
                return Err(Error::InvalidInput);
            }
            Effect {
                payment_intent: Some(refund.payment_intent),
                amount: Amount {
                    minor_units: refund.amount_refunded,
                    currency: refund.currency,
                },
                action: Action::Refund {
                    capture: refund.id,
                    charge_amount: refund.amount,
                    payout: None,
                },
            }
        }
        "charge.dispute.created"
        | "charge.dispute.updated"
        | "charge.dispute.closed"
        | "charge.dispute.funds_withdrawn"
        | "charge.dispute.funds_reinstated" => {
            let dispute: ProviderDispute = object(env.data.object)?;
            if !super::webhook::dispute_id(&dispute.id)
                || !stripe_id(&dispute.charge, "ch_")
                || dispute.reason.is_empty()
                || dispute.reason.len() > 64
                || !dispute
                    .reason
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
            {
                return Err(Error::InvalidInput);
            }
            let status = dispute_status(&dispute.status).ok_or(Error::InvalidInput)?;
            let debit_proven = dispute_debit_proven(
                &dispute.balance_transactions,
                &dispute.currency,
                dispute.amount,
            );
            Effect {
                payment_intent: Some(dispute.payment_intent),
                amount: Amount {
                    minor_units: dispute.amount,
                    currency: dispute.currency,
                },
                action: Action::Dispute(Dispute {
                    id: dispute.id,
                    capture: dispute.charge,
                    timestamp: env.created,
                    status: status.into(),
                    reason: dispute.reason,
                    debit_proven,
                }),
            }
        }
        _ => {
            let Some(effect) = parse(body, env.livemode)?.effect else {
                return Ok(None);
            };
            let action = match effect.target {
                super::webhook::Target::Session { order, session } => Action::Checkout {
                    order,
                    session,
                    state: effect.state,
                },
                super::webhook::Target::PaymentIntent => return Err(Error::InvalidInput),
            };
            Effect {
                payment_intent: effect.payment_intent,
                amount: effect.amount,
                action,
            }
        }
    };
    effect.amount.currency.make_ascii_uppercase();
    effect.amount.validate()?;
    if effect
        .payment_intent
        .as_ref()
        .is_some_and(|id| !stripe_id(id, "pi_"))
    {
        return Err(Error::InvalidInput);
    }
    Ok(Some(effect))
}

#[derive(sqlx::FromRow)]
struct Binding {
    order_id: Uuid,
    payer: Uuid,
    intent: Uuid,
    session: String,
    payment_intent: Option<String>,
    minor_units: i64,
    currency: String,
    delivered: bool,
    terminal_before_credit: bool,
}

struct Journal {
    event_id: String,
    kind: String,
    effect: Option<Effect>,
}

fn scoped_event_id(environment: &str, merchant: &str, event_id: &str) -> Result<String, Error> {
    let scope =
        serde_json::to_vec(&(environment, merchant, event_id)).map_err(|_| Error::InvalidInput)?;
    Ok(format!("stripe:{:x}", Sha256::digest(scope)))
}

// Ingestion commits independently of event application. Serialize its evidence
// with initial credit, including events whose Checkout binding is still unknown.
pub(crate) async fn lock_financial_evidence(
    db: &mut PgConnection,
    payment_intent: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 64601))")
        .bind(payment_intent)
        .execute(db)
        .await?;
    Ok(())
}

impl Service {
    pub(super) async fn deliver_qualified(&self, merchant: &str, body: &[u8]) -> Delivery {
        let Ok(envelope) = serde_json::from_slice::<Envelope>(body) else {
            return Delivery::Invalid;
        };
        if envelope.livemode != self.provider.live
            || envelope
                .account
                .as_deref()
                .is_some_and(|account| account != merchant)
        {
            return Delivery::Unauthenticated;
        }
        if !stripe_id(&envelope.id, "evt_")
            || envelope.kind.is_empty()
            || envelope.kind.len() > 128
            || !envelope
                .kind
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || b"._".contains(&byte))
            || envelope.created <= 0
            || OffsetDateTime::from_unix_timestamp(envelope.created).is_err()
        {
            return Delivery::Invalid;
        }
        let event_id = envelope.id.clone();
        let kind = envelope.kind.clone();
        let Ok(effect) = normalize(body, envelope) else {
            return Delivery::Invalid;
        };
        self.ingest(
            merchant,
            &Journal {
                event_id,
                kind,
                effect,
            },
            &Sha256::digest(body),
        )
        .await
        .unwrap_or(Delivery::Unavailable)
    }

    async fn ingest(
        &self,
        merchant: &str,
        journal: &Journal,
        digest: &[u8],
    ) -> Result<Delivery, Error> {
        let mut tx = self.provider.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let environment = &self.provider.environment;
        let effect = journal
            .effect
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(|_| Error::InvalidInput)?;
        let inserted = sqlx::query(
            "INSERT INTO stripe_verified_events(environment,merchant,event_id,kind,body_sha256,effect)
             VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING",
        )
        .bind(environment).bind(merchant).bind(&journal.event_id).bind(&journal.kind)
        .bind(digest).bind(effect)
        .execute(&mut *tx).await?.rows_affected();
        if inserted != 0
            && let Some(effect) = &journal.effect
            && matches!(effect.action, Action::Refund { .. } | Action::Dispute(_))
            && let Some(intent) = &effect.payment_intent
        {
            // Lock the payer before publishing evidence that fences outgoing
            // Wallet operations. Credit takes these two locks in the same order.
            sqlx::query(
                "SELECT w.account_id FROM wallet_accounts w
                 JOIN coin_purchase_orders o ON o.payer_account_id=w.account_id
                 JOIN stripe_checkouts s ON s.order_id=o.id
                 JOIN stripe_checkout_requests r ON r.order_id=o.id
                 WHERE s.payment_intent=$1 AND r.environment=$2 AND r.merchant=$3
                 FOR UPDATE OF w",
            )
            .bind(intent)
            .bind(environment)
            .bind(merchant)
            .execute(&mut *tx)
            .await?;
            lock_financial_evidence(&mut tx, intent).await?;
        }
        let (stored, status): (Vec<u8>, String) = sqlx::query_as(
            "SELECT body_sha256,outcome FROM stripe_verified_events
             WHERE environment=$1 AND merchant=$2 AND event_id=$3 FOR UPDATE",
        )
        .bind(environment)
        .bind(merchant)
        .bind(&journal.event_id)
        .fetch_one(&mut *tx)
        .await?;
        if stored != digest {
            self.review_event(&mut tx, merchant, journal, "replay_conflict")
                .await?;
            tx.commit().await?;
            return Ok(Delivery::Conflict);
        }
        if status != "pending" {
            return Ok(if let Some(outcome) = Outcome::parse(&status) {
                Delivery::Replay {
                    event_id: journal.event_id.clone(),
                    outcome,
                }
            } else {
                Delivery::Queued {
                    event_id: journal.event_id.clone(),
                }
            });
        }
        // Commit verified evidence before applying it. A database or authority
        // failure during application cannot lose the provider delivery.
        tx.commit().await?;
        self.process_event(merchant, &journal.event_id, false).await
    }

    pub(super) async fn recover_event(&self, merchant: &str) -> Result<(), Error> {
        let event: Option<String> = sqlx::query_scalar(
            "WITH due AS (
                SELECT e.event_id FROM stripe_verified_events e
                WHERE environment=$1 AND merchant=$2 AND retry_at<=clock_timestamp()
                  AND (outcome='pending' OR (
                       -- An unpaid expiry kept in review can close its aged
                       -- creation-key review once the order is cancellable.
                       outcome='review' AND e.kind='checkout.session.expired' AND EXISTS (
                         SELECT FROM stripe_checkout_requests r
                         JOIN stripe_checkouts s USING(order_id)
                         JOIN coin_purchase_orders o ON o.id=r.order_id
                         WHERE r.order_id::text=e.effect->'action'->'Checkout'->>'order'
                           AND r.environment=e.environment AND r.merchant=e.merchant
                           AND r.status='review' AND s.session_id IS NULL AND s.captured_at IS NULL
                           AND o.environment=r.environment AND o.payment_intent_id=r.request_key
                           AND o.minor_units=r.minor_units AND o.currency=r.currency
                           AND o.stripe_checkout_started_at IS NOT NULL AND o.receipt_id IS NULL
                           AND o.state='processing' AND o.review_required AND o.code=$4
                           AND o.created_at <= clock_timestamp() - interval '24 hours'
                           AND EXISTS (
                               SELECT FROM audit_log a WHERE a.action='stripe.payment_review'
                                 AND a.target=r.order_id::text
                                 AND a.after->>'reason'='provider_key_expiring'
                           )
                       )) OR (
                       outcome='review' AND EXISTS (
                         SELECT FROM stripe_checkout_requests r
                         JOIN stripe_checkouts s USING(order_id)
                         JOIN coin_purchase_orders o ON o.id=r.order_id
                         JOIN payment_intents i ON i.id=o.payment_intent_id AND i.provider='stripe'
                           AND i.provider_reference=s.session_id AND i.account_id=o.payer_account_id
                           AND i.amount=r.minor_units AND i.currency=r.currency
                         WHERE r.environment=e.environment AND r.merchant=e.merchant
                           AND r.status='bound'
                           AND ((s.payment_intent=e.effect->>'payment_intent'
                                 AND (e.effect->'action' ? 'Capture'
                                      OR e.effect->'action'->'Dispute'->>'status'<>'lost'))
                             OR (r.order_id::text=e.effect->'action'->'Checkout'->>'order'
                                 AND s.session_id=e.effect->'action'->'Checkout'->>'session'
                                 AND (e.effect->'action'->'Checkout'->>'state'<>'succeeded'
                                      OR (s.payment_intent IS NULL AND e.effect->>'payment_intent' IS NOT NULL)
                                      OR EXISTS (
                                        SELECT FROM stripe_capture_evidence c
                                        WHERE c.order_id=r.order_id AND c.environment=r.environment
                                          AND c.merchant=r.merchant
                                      ))))
                       )) OR (
                       outcome IN ('review','rejected','illegal_transition') AND EXISTS (
                         SELECT FROM stripe_capture_evidence c
                         WHERE c.environment=e.environment AND c.merchant=e.merchant
                           AND c.payment_intent=e.effect->>'payment_intent'
                           AND c.currency=e.effect->'amount'->>'currency'
                           AND (e.effect->'amount'->>'minor_units')::bigint > 0
                           AND ((e.outcome <> 'ignored' AND e.effect->'action'->'Refund'->>'capture'=c.capture_id
                                 AND (e.effect->'amount'->>'minor_units')::bigint <= c.minor_units
                                 AND (e.effect->'action'->'Refund'->>'charge_amount')::bigint=c.minor_units)
                             OR (e.outcome <> 'ignored' AND e.effect->'action'->'Dispute'->>'capture'=c.capture_id
                                 AND e.effect->'action'->'Dispute'->>'status'='lost')
                             OR ($3 AND e.effect->'action'->'Dispute'->>'capture'=c.capture_id
                                 AND e.effect->'action'->'Dispute'->>'status'='won'
                                 AND EXISTS (
                                     SELECT FROM coin_capture_reversals r
                                     JOIN stripe_dispute_revisions d
                                       ON d.environment=c.environment AND d.merchant=c.merchant
                                      AND d.order_id=c.order_id AND d.event_id=e.event_id
                                      AND d.dispute_id=r.dispute_id AND d.capture_id=c.capture_id
                                     WHERE r.order_id=c.order_id AND r.phase='lost'
                                       AND NOT EXISTS (
                                           SELECT FROM stripe_dispute_revisions newer
                                           WHERE newer.order_id=c.order_id AND newer.environment=c.environment
                                             AND newer.merchant=c.merchant AND newer.dispute_id=r.dispute_id
                                             AND newer.status='lost' AND newer.provider_time>=d.provider_time
                                       )
                                       AND NOT EXISTS (
                                           SELECT FROM stripe_dispute_credit_compensations w
                                           WHERE w.order_id=r.order_id AND w.dispute_id=r.dispute_id
                                       )
                                       AND NOT EXISTS (
                                           SELECT FROM stripe_dispute_reinstatements w
                                           WHERE w.order_id=r.order_id AND w.reversal_id=r.id
                                       )
                                 )))
                       )))
                ORDER BY (outcome='pending') DESC,retry_at,event_id LIMIT 1 FOR UPDATE SKIP LOCKED
             )
             UPDATE stripe_verified_events e SET retry_at=clock_timestamp()+interval '30 seconds'
             FROM due WHERE e.environment=$1 AND e.merchant=$2 AND e.event_id=due.event_id
             RETURNING e.event_id",
        )
        .bind(&self.provider.environment).bind(merchant)
        .bind(self.provider.dispute_reinstatement_enabled)
        .bind(crate::coin::REVIEW_CODE)
        .fetch_optional(&self.provider.pool).await?;
        if let Some(event) = event {
            let binding = self.recover_binding(merchant, &event);
            if let Ok(result) = sqlx::__rt::timeout(super::recovery::RECOVERY_BUDGET, binding).await
            {
                result?;
            }
            self.process_event(merchant, &event, true).await?;
        }
        Ok(())
    }

    async fn process_event(
        &self,
        merchant: &str,
        id: &str,
        recover: bool,
    ) -> Result<Delivery, Error> {
        let environment = &self.provider.environment;
        let mut tx = self.provider.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        let (kind, effect, status, expired): (String, Option<Value>, String, bool) = sqlx::query_as(
            "SELECT kind,effect,outcome,received_at<clock_timestamp()-interval '7 days'
             FROM stripe_verified_events WHERE environment=$1 AND merchant=$2 AND event_id=$3 FOR UPDATE",
        )
        .bind(environment).bind(merchant).bind(id)
        .fetch_one(&mut *tx).await?;
        let event_id = id.to_owned();
        if status != "pending"
            && !(recover
                && matches!(
                    status.as_str(),
                    "review" | "rejected" | "illegal_transition" | "ignored"
                ))
        {
            return Ok(if let Some(outcome) = Outcome::parse(&status) {
                Delivery::Replay { event_id, outcome }
            } else {
                Delivery::Queued { event_id }
            });
        }
        let journal = Journal {
            event_id,
            kind,
            effect: effect.map(object).transpose()?,
        };
        let (outcome, missing_capture) = match &journal.effect {
            Some(effect) => {
                self.apply_qualified(&mut tx, merchant, &journal, effect, expired)
                    .await?
            }
            None => (Some(Outcome::Ignored), false),
        };
        let delivery = match outcome {
            Some(outcome @ (Outcome::Applied | Outcome::Ignored)) => Delivery::Accepted {
                event_id: id.into(),
                outcome,
            },
            Some(outcome) => Delivery::Refused {
                event_id: id.into(),
                outcome,
            },
            None => Delivery::Queued {
                event_id: id.into(),
            },
        };
        let state = if missing_capture || (outcome.is_none() && expired) {
            let reason = if missing_capture {
                "capture_evidence_missing"
            } else {
                "unresolved_event"
            };
            if status != "review" {
                self.review_event(&mut tx, merchant, &journal, reason)
                    .await?;
            }
            "review"
        } else {
            outcome.map_or("pending", Outcome::as_str)
        };
        sqlx::query(
            "UPDATE stripe_verified_events SET outcome=$4 WHERE environment=$1 AND merchant=$2 AND event_id=$3",
        )
        .bind(environment).bind(merchant).bind(id).bind(state)
        .execute(&mut *tx).await?;
        if state != "pending"
            && matches!(
                journal.effect.as_ref().map(|effect| &effect.action),
                Some(Action::Refund { .. } | Action::Dispute(_))
            )
        {
            // The qualified inbox owns finality. Clear its linked recovery
            // wait even when newer dispute evidence superseded this event.
            let scoped = scoped_event_id(environment, merchant, id)?;
            if matches!(outcome, Some(Outcome::Ignored)) {
                // A superseded loss has no applied reversal to archive the wait against.
                sqlx::query(
                    "DELETE FROM bazaar_reversal_waits w USING stripe_events e
                     WHERE e.event_id=$1 AND w.provider_event_id=e.event_id
                       AND w.order_id=e.pending_loss_order",
                )
                .bind(&scoped)
                .execute(&mut *tx)
                .await?;
            }
            sqlx::query(
                "UPDATE stripe_events SET outcome=$2,pending_loss_order=NULL,
                     pending_loss_dispute=NULL,pending_loss_amount=NULL WHERE event_id=$1",
            )
            .bind(scoped)
            .bind(outcome.map_or("ignored", Outcome::as_str))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(delivery)
    }

    async fn review_event(
        &self,
        db: &mut PgConnection,
        merchant: &str,
        event: &Journal,
        reason: &str,
    ) -> Result<(), Error> {
        review(
            db,
            &event.event_id,
            json!({
                "environment":self.provider.environment, "merchant":merchant,
                "type":event.kind, "reason":reason
            }),
        )
        .await
    }

    async fn apply_qualified(
        &self,
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        merchant: &str,
        event: &Journal,
        effect: &Effect,
        expired: bool,
    ) -> Result<(Option<Outcome>, bool), Error> {
        let environment = &self.provider.environment;
        let order_id = match effect.action {
            Action::Checkout { order, .. } => Some(order),
            _ => None,
        };
        let binding: Option<Binding> = sqlx::query_as(
            "SELECT r.order_id,o.payer_account_id AS payer,o.payment_intent_id AS intent,
                    s.session_id AS session,s.payment_intent,r.minor_units,r.currency,
                    o.receipt_id IS NOT NULL AS delivered,
                    o.code='COIN_ORDER_CHARGEBACK_BEFORE_CREDIT' AS terminal_before_credit
             FROM stripe_checkout_requests r JOIN stripe_checkouts s USING(order_id)
             JOIN coin_purchase_orders o ON o.id=r.order_id
             JOIN payment_intents i ON i.id=o.payment_intent_id AND i.provider='stripe'
               AND i.provider_reference=s.session_id AND i.account_id=o.payer_account_id
               AND i.amount=r.minor_units AND i.currency=r.currency
             WHERE r.environment=$1 AND r.merchant=$2 AND r.status='bound'
               AND (r.order_id=$3 OR ($3 IS NULL AND s.payment_intent=$4))
             FOR UPDATE OF r",
        )
        .bind(environment)
        .bind(merchant)
        .bind(order_id)
        .bind(&effect.payment_intent)
        .fetch_optional(&mut **tx)
        .await?;
        let Some(binding) = binding else {
            if event.kind == "checkout.session.expired"
                && let Action::Checkout { order, session, .. } = &effect.action
            {
                return Ok((
                    self.close_unbound_checkout(tx, merchant, event, effect, *order, session)
                        .await?,
                    false,
                ));
            }
            return Ok((None, false));
        };
        if effect.amount.currency != binding.currency
            || (effect.amount.minor_units > binding.minor_units
                && !matches!(effect.action, Action::Dispute(_)))
            || matches!((&binding.payment_intent, &effect.payment_intent), (Some(old), Some(new)) if old != new)
        {
            self.review_event(tx, merchant, event, "binding_or_amount_mismatch")
                .await?;
            return Ok((Some(Outcome::Rejected), false));
        }
        let mut missing_capture = false;
        let state = match &effect.action {
            Action::Checkout { session, state, .. } => {
                if session != &binding.session || effect.amount.minor_units != binding.minor_units {
                    self.review_event(tx, merchant, event, "checkout_binding_mismatch")
                        .await?;
                    return Ok((Some(Outcome::Rejected), false));
                }
                if let Some(payment_intent) = &effect.payment_intent
                    && !bind_payment_intent(tx, &binding, payment_intent).await?
                {
                    self.review_event(tx, merchant, event, "payment_intent_conflict")
                        .await?;
                    return Ok((Some(Outcome::Rejected), false));
                }
                if event.kind == "checkout.session.expired" {
                    let now = sqlx::query_scalar("SELECT clock_timestamp()")
                        .fetch_one(&mut **tx)
                        .await?;
                    if crate::order_expiry::cancel_in(
                        tx,
                        binding.order_id,
                        binding.intent,
                        environment,
                        now,
                        true,
                    )
                    .await?
                    {
                        return Ok((Some(Outcome::Applied), false));
                    }
                }
                if *state == EventState::Succeeded {
                    let has_capture: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM stripe_capture_evidence WHERE order_id=$1)",
                    )
                    .bind(binding.order_id)
                    .fetch_one(&mut **tx)
                    .await?;
                    if !has_capture && !expired {
                        return Ok((None, false));
                    }
                    missing_capture = !has_capture;
                }
                *state
            }
            Action::Capture(capture) => {
                if effect.amount.minor_units != binding.minor_units {
                    self.review_event(tx, merchant, event, "capture_amount_mismatch")
                        .await?;
                    return Ok((Some(Outcome::Rejected), false));
                }
                let captured_at = OffsetDateTime::from_unix_timestamp(capture.timestamp)
                    .map_err(|_| Error::InvalidInput)?;
                let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
                    .fetch_one(&mut **tx)
                    .await?;
                if captured_at > now {
                    if captured_at - now <= CAPTURE_CLOCK_SKEW {
                        sqlx::query(
                            "UPDATE stripe_verified_events SET retry_at=GREATEST(retry_at,$4)
                             WHERE environment=$1 AND merchant=$2 AND event_id=$3",
                        )
                        .bind(environment)
                        .bind(merchant)
                        .bind(&event.event_id)
                        .bind(captured_at)
                        .execute(&mut **tx)
                        .await?;
                        return Ok((None, false));
                    }
                    self.review_event(tx, merchant, event, "capture_time_in_future")
                        .await?;
                    return Ok((Some(Outcome::Rejected), false));
                }
                let payment_intent = effect
                    .payment_intent
                    .as_deref()
                    .ok_or(Error::InvalidInput)?;
                if !self
                    .record_capture(tx, merchant, &binding, payment_intent, capture)
                    .await?
                {
                    self.review_event(tx, merchant, event, "capture_binding_conflict")
                        .await?;
                    return Ok((Some(Outcome::Rejected), false));
                }
                sqlx::query("UPDATE stripe_checkouts SET captured_at=$2 WHERE order_id=$1 AND captured_at IS NULL")
                    .bind(binding.order_id).bind(captured_at).execute(&mut **tx).await?;
                EventState::Succeeded
            }
            Action::Dispute(dispute) => {
                if dispute.status == "won" {
                    let mismatch: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT FROM stripe_capture_evidence WHERE order_id=$1 AND capture_id<>$2)
                             OR EXISTS (SELECT FROM stripe_dispute_revisions
                                WHERE order_id=$1 AND dispute_id=$3
                                  AND (capture_id<>$2 OR minor_units<>$4 OR currency<>$5))",
                    ).bind(binding.order_id).bind(&dispute.capture).bind(&dispute.id)
                        .bind(effect.amount.minor_units).bind(&effect.amount.currency)
                        .fetch_one(&mut **tx).await?;
                    if mismatch {
                        self.review_event(tx, merchant, event, "dispute_capture_mismatch")
                            .await?;
                        return Ok((Some(Outcome::Rejected), false));
                    }
                }
                if dispute.status == "won" && self.provider.dispute_reinstatement_enabled {
                    let valid: Option<bool> = sqlx::query_scalar(
                        "SELECT capture_id=$4 AND currency=$5 AND NOT EXISTS (
                             SELECT FROM coin_capture_reversals loss
                             WHERE loss.order_id=c.order_id AND loss.dispute_id=$6 AND loss.phase='lost'
                               AND loss.minor_units<>$7
                         ) FROM stripe_capture_evidence c
                         WHERE order_id=$1 AND environment=$2 AND merchant=$3",
                    )
                    .bind(binding.order_id)
                    .bind(environment)
                    .bind(merchant)
                    .bind(&dispute.capture)
                    .bind(&effect.amount.currency)
                    .bind(&dispute.id)
                    .bind(effect.amount.minor_units)
                    .fetch_optional(&mut **tx)
                    .await?;
                    match valid {
                        Some(true) => {}
                        Some(false) => {
                            self.review_event(tx, merchant, event, "dispute_capture_mismatch")
                                .await?;
                            return Ok((Some(Outcome::Rejected), false));
                        }
                        None => return Ok((None, false)),
                    }
                }
                match self
                    .record_dispute(tx, merchant, event, effect, &binding, dispute)
                    .await?
                {
                    Some(apply) => {
                        if dispute.status == "won" && !binding.delivered {
                            let reinstated = self.provider.dispute_reinstatement_enabled
                                && self
                                    .reinstate_precredit_dispute(
                                        tx, merchant, event, effect, &binding, dispute,
                                    )
                                    .await?;
                            return Ok((
                                Some(if reinstated {
                                    Outcome::Applied
                                } else {
                                    Outcome::Ignored
                                }),
                                false,
                            ));
                        }
                        if !apply {
                            return Ok((Some(Outcome::Ignored), false));
                        }
                    }
                    None => return Ok((None, false)),
                }
                EventState::Chargeback
            }
            Action::Refund {
                capture,
                charge_amount,
                ..
            } => {
                if *charge_amount != binding.minor_units {
                    self.review_event(tx, merchant, event, "refund_amount_mismatch")
                        .await?;
                    return Ok((Some(Outcome::Rejected), false));
                }
                let captured: Option<String> = sqlx::query_scalar(
                    "SELECT capture_id FROM stripe_capture_evidence WHERE order_id=$1",
                )
                .bind(binding.order_id)
                .fetch_optional(&mut **tx)
                .await?;
                let Some(captured) = captured else {
                    return Ok((None, false));
                };
                if captured != *capture {
                    self.review_event(tx, merchant, event, "refund_capture_mismatch")
                        .await?;
                    return Ok((Some(Outcome::Rejected), false));
                }
                EventState::Refunded
            }
        };
        if state == EventState::Pending {
            return Ok((Some(Outcome::Ignored), false));
        }
        let reversal = matches!(state, EventState::Refunded | EventState::Chargeback);
        // Full reversals must also account for any previous incremental effects.
        // Journal a held loss so a later win can retire its exact capture reversal.
        let lost_dispute = matches!(&effect.action, Action::Dispute(d) if d.status == "lost");
        let incremental = reversal
            && (effect.amount.minor_units != binding.minor_units
                || binding.delivered
                || sqlx::query_scalar::<_, bool>(
                    "SELECT o.receipt_id IS NOT NULL OR EXISTS (
                         SELECT FROM coin_capture_reversals WHERE order_id=o.id
                     ) OR ($2 AND o.state='processing' AND o.review_required)
                     FROM coin_purchase_orders o WHERE o.id=$1",
                )
                .bind(binding.order_id)
                .bind(lost_dispute)
                .fetch_one(&mut **tx)
                .await?);
        // A signed full refund while a full held loss alone closes the order is
        // a duplicate reversal, as it was before such losses were journaled: it
        // is ignored, and the win that retires the loss requeues it. Booked
        // refund readbacks keep the journal path that settles their payout.
        if incremental
            && matches!(&effect.action, Action::Refund { payout: None, .. })
            && effect.amount.minor_units == binding.minor_units
            && sqlx::query_scalar::<_, bool>(
                "SELECT o.receipt_id IS NULL AND o.state='chargeback'
                     AND o.code='COIN_ORDER_CHARGEBACK_BEFORE_CREDIT'
                     AND NOT EXISTS (
                         SELECT FROM coin_capture_reversals r WHERE r.order_id=o.id
                           AND (r.phase<>'lost' OR r.minor_units<>$2 OR r.coins<>0
                                OR EXISTS (SELECT FROM stripe_dispute_reinstatements w
                                           WHERE w.order_id=r.order_id AND w.reversal_id=r.id)))
                 FROM coin_purchase_orders o WHERE o.id=$1",
            )
            .bind(binding.order_id)
            .bind(binding.minor_units)
            .fetch_one(&mut **tx)
            .await?
        {
            return Ok((Some(Outcome::Ignored), false));
        }
        let coin_event = CoinEvent {
            event_id: scoped_event_id(environment, merchant, &event.event_id)?,
            intent_id: binding.intent,
            provider_reference: binding.session,
            amount: Amount {
                minor_units: if incremental {
                    effect.amount.minor_units
                } else {
                    binding.minor_units
                },
                currency: binding.currency,
            },
            state,
        };
        if reversal
            && (incremental || matches!(&effect.action, Action::Dispute(d) if d.status == "won"))
        {
            let phase = match &effect.action {
                Action::Refund { .. } => CapturePhase::Refund,
                Action::Dispute(dispute) if dispute.status == "won" => {
                    CapturePhase::Won(&dispute.id)
                }
                Action::Dispute(dispute) => CapturePhase::Lost(&dispute.id, dispute.debit_proven),
                _ => return Err(Error::InvalidInput),
            };
            let payout = match &effect.action {
                Action::Refund { payout, .. } => payout.as_ref(),
                _ => None,
            };
            return self
                .apply_capture_reversal(tx, merchant, event, &coin_event, phase, payout)
                .await;
        }
        match self.coins.verified_webhook_in(tx, &coin_event).await {
            Ok(outcome) => Ok((outcome.map(|_| Outcome::Applied), missing_capture)),
            Err(Error::InvalidInput) => Ok((Some(Outcome::Rejected), false)),
            Err(Error::IllegalTransition) => {
                let current: String =
                    sqlx::query_scalar("SELECT state FROM payment_intents WHERE id=$1")
                        .bind(binding.intent)
                        .fetch_one(&mut **tx)
                        .await?;
                if current == state.as_str()
                    || (current == "chargeback" && state == EventState::Refunded)
                {
                    Ok((Some(Outcome::Ignored), false))
                } else {
                    self.review_event(tx, merchant, event, "illegal_transition")
                        .await?;
                    Ok((Some(Outcome::IllegalTransition), false))
                }
            }
            Err(error) => Err(error),
        }
    }

    async fn reinstate_precredit_dispute(
        &self,
        tx: &mut PgConnection,
        merchant: &str,
        event: &Journal,
        effect: &Effect,
        binding: &Binding,
        dispute: &Dispute,
    ) -> Result<bool, Error> {
        let environment = &self.provider.environment;
        let Some(payment_intent) = binding.payment_intent.as_deref() else {
            return Ok(false);
        };
        let loss: Option<String> = sqlx::query_scalar(
            "SELECT lost.event_id FROM stripe_dispute_revisions won
             JOIN stripe_dispute_revisions lost ON lost.environment=won.environment
                 AND lost.merchant=won.merchant AND lost.dispute_id=won.dispute_id
                 AND lost.order_id=won.order_id AND lost.payer=won.payer
                 AND lost.capture_id=won.capture_id AND lost.minor_units=won.minor_units
                 AND lost.currency=won.currency AND lost.status='lost'
             JOIN stripe_verified_events e ON e.environment=lost.environment AND e.merchant=lost.merchant
                 AND e.event_id=lost.event_id AND e.outcome='applied'
             JOIN stripe_capture_evidence c ON c.order_id=won.order_id AND c.environment=won.environment
                 AND c.merchant=won.merchant AND c.capture_id=won.capture_id AND c.payment_intent=$4
             WHERE won.environment=$1 AND won.merchant=$2 AND won.event_id=$3
                 AND lost.provider_time < won.provider_time
                 AND NOT EXISTS (
                     SELECT FROM stripe_dispute_revisions newer
                     WHERE newer.environment=won.environment AND newer.merchant=won.merchant
                       AND newer.dispute_id=won.dispute_id AND newer.order_id=won.order_id
                       AND newer.status='lost' AND newer.provider_time>=won.provider_time
                 )
             ORDER BY lost.provider_time DESC, lost.event_id LIMIT 1",
        ).bind(environment).bind(merchant).bind(&event.event_id).bind(payment_intent)
            .fetch_optional(&mut *tx).await?;
        let Some(loss) = loss else {
            return Ok(false);
        };

        lock_financial_evidence(tx, payment_intent).await?;
        let (eligible, ignored_refunds): (bool, Vec<String>) = sqlx::query_as(
            "WITH refunds AS (
                 SELECT event_id,outcome FROM stripe_verified_events e
                 WHERE e.environment=$2 AND e.merchant=$3 AND e.kind='charge.refunded'
                   AND e.effect->>'payment_intent'=$4
                   AND e.effect#>>'{amount,currency}'=$5
                   AND e.effect#>>'{amount,minor_units}'=$6::bigint::text
                   AND e.effect#>>'{action,Refund,capture}'=$7
                   AND e.effect#>>'{action,Refund,charge_amount}'=$6::bigint::text
             )
             SELECT o.receipt_id IS NULL
                 AND ((o.state='processing' AND o.review_required)
                   OR (o.state='chargeback' AND o.code='COIN_ORDER_CHARGEBACK_BEFORE_CREDIT'))
                 AND i.state IN ('succeeded','chargeback')
                 AND EXISTS (SELECT FROM payment_events pe WHERE pe.intent_id=i.id
                             AND pe.provider='stripe' AND pe.state='succeeded')
                 AND NOT EXISTS (SELECT FROM refunds WHERE outcome<>'ignored'),
                 ARRAY(SELECT event_id FROM refunds WHERE outcome='ignored')
             FROM coin_purchase_orders o JOIN payment_intents i ON i.id=o.payment_intent_id
             WHERE o.id=$1 FOR UPDATE OF i,o",
        )
        .bind(binding.order_id)
        .bind(environment)
        .bind(merchant)
        .bind(payment_intent)
        .bind(&binding.currency)
        .bind(binding.minor_units)
        .bind(&dispute.capture)
        .fetch_one(&mut *tx)
        .await?;
        if !eligible {
            return Ok(false);
        }

        let loss = scoped_event_id(environment, merchant, &loss)?;
        let retired_loss = sqlx::query(
            "INSERT INTO stripe_dispute_reinstatements(environment,merchant,event_id,order_id,reversal_id,loss_record)
             SELECT $1,$2,$3,$4,r.id,to_jsonb(r) FROM coin_capture_reversals r
             WHERE r.order_id=$4 AND r.event_id=$5 AND r.phase='lost' AND r.dispute_id=$6
               AND r.minor_units=$7 AND r.coins=0 AND r.allocated=0 AND r.debited=0
             ON CONFLICT (reversal_id) DO NOTHING",
        ).bind(environment).bind(merchant).bind(&event.event_id).bind(binding.order_id)
            .bind(&loss).bind(&dispute.id).bind(effect.amount.minor_units)
            .execute(&mut *tx).await?.rows_affected();
        // A backfilled loss can also have a native fence for the same event.
        // When only a native fence exists, preserve it as the reinstatement record.
        let recorded_native_loss = if effect.amount.minor_units == binding.minor_units {
            sqlx::query(
                "WITH retired AS (
                     DELETE FROM coin_purchase_reversals r
                     WHERE order_id=$4 AND provider='stripe' AND provider_event_id=$5
                       AND kind='chargeback' AND outcome='fenced' AND debited=0
                     RETURNING r.id,to_jsonb(r) AS record
                 )
                 INSERT INTO stripe_dispute_reinstatements(environment,merchant,event_id,order_id,reversal_id,loss_record)
                 SELECT $1,$2,$3,$4,id,record FROM retired WHERE $6",
            ).bind(environment).bind(merchant).bind(&event.event_id).bind(binding.order_id)
                .bind(loss).bind(retired_loss == 0).execute(&mut *tx).await?.rows_affected()
        } else {
            0
        };
        if retired_loss == 0 && recorded_native_loss == 0 {
            return Ok(false);
        }
        let (_, _, covered) =
            crate::coin_store::capture_principal_in(tx, binding.order_id, binding.minor_units)
                .await?;
        if covered < binding.minor_units {
            if !ignored_refunds.is_empty() {
                // Keep credit fenced until recovery applies the verified refund.
                sqlx::query(
                    "UPDATE stripe_verified_events SET outcome='pending',retry_at=clock_timestamp()
                     WHERE environment=$1 AND merchant=$2 AND event_id=ANY($3) AND outcome='ignored'",
                )
                .bind(environment)
                .bind(merchant)
                .bind(&ignored_refunds)
                .execute(&mut *tx)
                .await?;
            }
            sqlx::query(
                "UPDATE payment_intents SET state='succeeded',updated_at=now()
                 WHERE id=$1 AND state='chargeback'",
            )
            .bind(binding.intent)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE coin_purchase_orders SET state='processing',code=$2,review_required=true,
                     revision=revision+1,updated_at=now()
                 WHERE id=$1 AND state='chargeback' AND code='COIN_ORDER_CHARGEBACK_BEFORE_CREDIT'",
            )
            .bind(binding.order_id)
            .bind(crate::coin::REVIEW_CODE)
            .execute(&mut *tx)
            .await?;
        }
        Ok(true)
    }

    async fn close_unbound_checkout(
        &self,
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        merchant: &str,
        event: &Journal,
        effect: &Effect,
        order: Uuid,
        session: &str,
    ) -> Result<Option<Outcome>, Error> {
        let environment = &self.provider.environment;
        let request: Option<(Uuid, Uuid, i64, String)> = sqlx::query_as(
            "SELECT r.request_key,o.payer_account_id,r.minor_units,r.currency
             FROM stripe_checkout_requests r JOIN stripe_checkouts s USING(order_id)
             JOIN coin_purchase_orders o ON o.id=r.order_id
             WHERE r.order_id=$1 AND r.environment=$2 AND r.merchant=$3
               AND s.session_id IS NULL AND s.captured_at IS NULL
               AND o.environment=$2 AND o.payment_intent_id=r.request_key
               AND o.minor_units=r.minor_units AND o.currency=r.currency
               AND o.stripe_checkout_started_at IS NOT NULL
               AND (r.status='pending' OR (r.status='review' AND EXISTS (
                   SELECT FROM audit_log WHERE action='stripe.payment_review' AND target=$1::uuid::text
                     AND after->>'reason'='provider_key_expiring'
               )))
             FOR UPDATE OF r",
        )
        .bind(order).bind(environment).bind(merchant)
        .fetch_optional(&mut **tx).await?;
        let Some((intent, payer, amount, currency)) = request else {
            return Ok(None);
        };
        if effect.amount.minor_units != amount || effect.amount.currency != currency {
            self.review_event(tx, merchant, event, "checkout_binding_mismatch")
                .await?;
            return Ok(Some(Outcome::Rejected));
        }

        // An authenticated unpaid expiry can close the original request. It
        // never supplies a payable URL or permits a fresh creation POST.
        let mut attempt = tx.begin().await?;
        let bound = sqlx::query(
            "INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
             VALUES($1,$2,'stripe',$3,$4,$5,'pending') ON CONFLICT DO NOTHING",
        )
        .bind(intent).bind(payer).bind(session).bind(amount).bind(&currency)
        .execute(&mut *attempt).await?.rows_affected();
        if bound != 1 {
            attempt.rollback().await?;
            self.review_event(tx, merchant, event, "conflicting_reference")
                .await?;
            return Ok(Some(Outcome::Rejected));
        }
        let now = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut *attempt)
            .await?;
        if !crate::order_expiry::cancel_reviewed_stripe_in(
            &mut attempt,
            order,
            intent,
            environment,
            now,
        )
        .await?
        {
            attempt.rollback().await?;
            return Ok(None);
        }
        let bound = sqlx::query(
            "UPDATE stripe_checkouts SET session_id=$2, checkout_url=NULL WHERE order_id=$1",
        )
        .bind(order)
        .bind(session)
        .execute(&mut *attempt)
        .await;
        if matches!(&bound, Err(sqlx::Error::Database(error)) if error.is_unique_violation()) {
            attempt.rollback().await?;
            self.review_event(tx, merchant, event, "conflicting_reference")
                .await?;
            return Ok(Some(Outcome::Rejected));
        }
        bound?;
        sqlx::query("UPDATE stripe_checkout_requests SET status='bound' WHERE order_id=$1")
            .bind(order)
            .execute(&mut *attempt)
            .await?;
        attempt.commit().await?;
        Ok(Some(Outcome::Applied))
    }

    async fn apply_capture_reversal(
        &self,
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        merchant: &str,
        event: &Journal,
        coin_event: &CoinEvent,
        phase: CapturePhase<'_>,
        payout: Option<&(Uuid, RefundOutcome)>,
    ) -> Result<(Option<Outcome>, bool), Error> {
        let mut attempt = tx.begin().await?;
        // Link the shared reversal journal to the authenticated inbox digest
        // using the same environment/merchant key as payment event deduplication.
        sqlx::query(
            "INSERT INTO stripe_events(event_id,body_sha256,outcome)
             SELECT $4,body_sha256,'pending' FROM stripe_verified_events
             WHERE environment=$1 AND merchant=$2 AND event_id=$3
             ON CONFLICT DO NOTHING",
        )
        .bind(&self.provider.environment)
        .bind(merchant)
        .bind(&event.event_id)
        .bind(&coin_event.event_id)
        .execute(&mut *attempt)
        .await?;
        match self
            .coins
            .capture_reversal_with_payout_in(&mut attempt, coin_event, phase, payout)
            .await
        {
            Ok(None) if payout.is_some_and(|(_, outcome)| outcome.closed_dispute().is_none()) => {
                // Leave both records unresolved when the loss itself has to wait.
                attempt.rollback().await?;
                Ok((None, false))
            }
            Ok(outcome) => {
                attempt.commit().await?;
                Ok((outcome, false))
            }
            Err(Error::InvalidInput | Error::IllegalTransition) => {
                attempt.rollback().await?;
                Ok((Some(Outcome::Rejected), false))
            }
            Err(error) => Err(error),
        }
    }

    async fn record_capture(
        &self,
        db: &mut PgConnection,
        merchant: &str,
        binding: &Binding,
        payment_intent: &str,
        capture: &Capture,
    ) -> Result<bool, Error> {
        let timestamp = OffsetDateTime::from_unix_timestamp(capture.timestamp)
            .map_err(|_| Error::InvalidInput)?;
        let environment = &self.provider.environment;
        let inserted = sqlx::query(
            "INSERT INTO stripe_capture_evidence(order_id,environment,merchant,capture_id,payment_intent,
                                                  captured_at,method,market,authentication,minor_units,currency)
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) ON CONFLICT DO NOTHING",
        )
        .bind(binding.order_id).bind(environment).bind(merchant).bind(&capture.id).bind(payment_intent)
        .bind(timestamp).bind(&capture.method).bind(&capture.market).bind(&capture.authentication)
        .bind(binding.minor_units).bind(&binding.currency)
        .execute(&mut *db).await?.rows_affected();
        if inserted == 1 {
            return Ok(true);
        }
        // charge.captured and charge.succeeded can name the same capture.
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM stripe_capture_evidence WHERE order_id=$1 AND
                 environment=$2 AND merchant=$3 AND capture_id=$4 AND payment_intent=$5
                 AND method=$6 AND market=$7 AND authentication=$8 AND minor_units=$9 AND currency=$10)",
        )
        .bind(binding.order_id).bind(environment).bind(merchant).bind(&capture.id).bind(payment_intent)
        .bind(&capture.method).bind(&capture.market).bind(&capture.authentication)
        .bind(binding.minor_units).bind(&binding.currency)
        .fetch_one(db).await?)
    }

    async fn record_dispute(
        &self,
        db: &mut PgConnection,
        merchant: &str,
        journal: &Journal,
        effect: &Effect,
        binding: &Binding,
        dispute: &Dispute,
    ) -> Result<Option<bool>, Error> {
        let timestamp = OffsetDateTime::from_unix_timestamp(dispute.timestamp)
            .map_err(|_| Error::InvalidInput)?;
        let persisted: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT FROM stripe_dispute_revisions WHERE environment=$1 AND merchant=$2 AND event_id=$3
             )",
        )
        .bind(&self.provider.environment).bind(merchant).bind(&journal.event_id)
        .fetch_one(&mut *db).await?;
        if !persisted {
            // Trust at quote and credit uses the same payer Wallet lock. Commit
            // the revision before reversal routing takes its sorted Wallet locks.
            sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE")
                .bind(binding.payer)
                .execute(&mut *db)
                .await?;
            sqlx::query(
                "INSERT INTO wallet_accounts(account_id) VALUES($1) ON CONFLICT DO NOTHING",
            )
            .bind(binding.payer)
            .execute(&mut *db)
            .await?;
            sqlx::query("SELECT account_id FROM wallet_accounts WHERE account_id=$1 FOR UPDATE")
                .bind(binding.payer)
                .execute(&mut *db)
                .await?;
            sqlx::query(
                "INSERT INTO stripe_dispute_revisions(environment,merchant,event_id,dispute_id,order_id,payer,
                                                    capture_id,provider_time,status,reason,minor_units,currency)
                 VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)",
            )
            .bind(&self.provider.environment).bind(merchant).bind(&journal.event_id).bind(&dispute.id)
            .bind(binding.order_id).bind(binding.payer).bind(&dispute.capture).bind(timestamp)
            .bind(&dispute.status).bind(&dispute.reason).bind(effect.amount.minor_units)
            .bind(&effect.amount.currency).execute(&mut *db).await?;
            if !matches!(dispute.status.as_str(), "lost" | "won") {
                return Ok(Some(false));
            }
            if dispute.status == "lost" {
                return Ok(None);
            }
        }
        if dispute.status == "won" {
            if !self.provider.dispute_reinstatement_enabled {
                return Ok(Some(false));
            }
            let eligible: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT FROM coin_capture_reversals WHERE order_id=$1 AND dispute_id=$2 AND phase='lost'
                 ) AND NOT EXISTS (
                     SELECT FROM stripe_dispute_revisions
                     WHERE order_id=$1 AND environment=$3 AND merchant=$4 AND dispute_id=$2
                       AND status='lost' AND provider_time >= $5
                 )",
            )
            .bind(binding.order_id)
            .bind(&dispute.id)
            .bind(&self.provider.environment)
            .bind(merchant)
            .bind(timestamp)
            .fetch_one(&mut *db)
            .await?;
            if eligible && !persisted && (binding.delivered || binding.terminal_before_credit) {
                return Ok(None);
            }
            return Ok(Some(eligible));
        }
        if dispute.status != "lost" {
            return Ok(Some(false));
        }
        let (capture, superseded): (Option<String>, bool) = sqlx::query_as(
            "SELECT (SELECT capture_id FROM stripe_capture_evidence
                     WHERE order_id=$1 AND environment=$2 AND merchant=$3 AND payment_intent=$9
                       AND currency=$8 AND minor_units=$10),
                    EXISTS (
                     SELECT FROM stripe_dispute_revisions WHERE environment=$2 AND merchant=$3
                       AND dispute_id=$4 AND order_id=$1 AND status IN ('won','withdrawn','prevented')
                       AND provider_time >= $5 AND capture_id=$6 AND minor_units=$7 AND currency=$8
                    )",
        )
        .bind(binding.order_id)
        .bind(&self.provider.environment)
        .bind(merchant)
        .bind(&dispute.id)
        .bind(timestamp)
        .bind(&dispute.capture)
        .bind(effect.amount.minor_units)
        .bind(&effect.amount.currency)
        .bind(&effect.payment_intent)
        .bind(binding.minor_units)
        .fetch_one(&mut *db)
        .await?;
        if superseded {
            return Ok(Some(false));
        }
        if capture.as_deref().is_some_and(|id| id != dispute.capture) {
            self.review_event(db, merchant, journal, "dispute_capture_mismatch")
                .await?;
            return Ok(Some(false));
        }
        Ok(capture.map(|_| true))
    }

    /// Discover the original session for a charge which arrived before checkout
    /// emitted its PaymentIntent binding. Both reads use authenticated Stripe APIs.
    async fn recover_binding(&self, merchant: &str, event: &str) -> Result<(), Error> {
        let payment_intent: Option<String> = sqlx::query_scalar(
            "SELECT effect->>'payment_intent' FROM stripe_verified_events
             WHERE environment=$1 AND merchant=$2 AND event_id=$3 AND outcome='pending'
               AND NOT (effect->'action' ? 'Checkout')
               AND NOT EXISTS (
                 SELECT FROM stripe_checkout_requests r JOIN stripe_checkouts s USING(order_id)
                 WHERE r.environment=$1 AND r.merchant=$2 AND r.status='bound'
                   AND s.payment_intent=effect->>'payment_intent'
               )",
        )
        .bind(&self.provider.environment)
        .bind(merchant)
        .bind(event)
        .fetch_optional(&self.provider.pool)
        .await?
        .flatten();
        let Some(payment_intent) = payment_intent else {
            return Ok(());
        };
        if !stripe_id(&payment_intent, "pi_") {
            return Err(Error::InvalidInput);
        }
        #[derive(Deserialize)]
        struct Page {
            data: Vec<RemoteSession>,
            has_more: bool,
        }
        #[derive(Deserialize)]
        struct RemoteSession {
            id: String,
            livemode: bool,
            payment_intent: String,
            client_reference_id: String,
        }
        // Transient errors leave the event eligible for a later attempt.
        if self.provider.verify_merchant(merchant).await.is_err() {
            return Ok(());
        }
        let Ok(page) = self
            .provider
            .get::<Page>(&format!(
                "checkout/sessions?payment_intent={payment_intent}&limit=2"
            ))
            .await
        else {
            return Ok(());
        };
        let [session] = page.data.as_slice() else {
            return Ok(());
        };
        if page.has_more
            || session.livemode != self.provider.live
            || session.payment_intent != payment_intent
            || !stripe_id(&session.id, "cs_")
        {
            return Ok(());
        }
        let Some(order) = crate::coin::canonical_id(&session.client_reference_id) else {
            return Ok(());
        };
        let mut tx = self.provider.pool.begin().await?;
        let binding: Option<Binding> = sqlx::query_as(
            "SELECT r.order_id,o.payer_account_id AS payer,o.payment_intent_id AS intent,
                    s.session_id AS session,s.payment_intent,r.minor_units,r.currency,
                    o.receipt_id IS NOT NULL AS delivered,
                    o.code='COIN_ORDER_CHARGEBACK_BEFORE_CREDIT' AS terminal_before_credit
             FROM stripe_checkout_requests r JOIN stripe_checkouts s USING(order_id)
             JOIN coin_purchase_orders o ON o.id=r.order_id
             WHERE r.environment=$1 AND r.merchant=$2 AND r.order_id=$3
               AND s.session_id=$4 AND r.status='bound' FOR UPDATE OF r",
        )
        .bind(&self.provider.environment)
        .bind(merchant)
        .bind(order)
        .bind(&session.id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(binding) = binding {
            bind_payment_intent(&mut tx, &binding, &payment_intent).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

async fn bind_payment_intent(
    db: &mut PgConnection,
    binding: &Binding,
    intent: &str,
) -> Result<bool, Error> {
    if let Some(existing) = &binding.payment_intent {
        return Ok(existing == intent);
    }
    let mut attempt = sqlx::Acquire::begin(db).await?;
    let result = sqlx::query("UPDATE stripe_checkouts SET payment_intent=$2 WHERE order_id=$1")
        .bind(binding.order_id)
        .bind(intent)
        .execute(&mut *attempt)
        .await;
    match result {
        Ok(_) => {
            attempt.commit().await?;
            Ok(true)
        }
        Err(sqlx::Error::Database(error)) if error.is_unique_violation() => {
            attempt.rollback().await?;
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

/// The worker builds this input from the existing merchant-bound capture.
#[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
pub(crate) struct RefundReadback {
    pub capture_id: String,
    pub payment_intent: String,
    pub principal: i64,
}

#[derive(sqlx::FromRow)]
pub(crate) struct PendingDisputeLoss {
    pub event_id: String,
    pub full_debit: bool,
}

impl StripeProvider {
    /// Find a signed loss for this exact merchant-bound capture that has not
    /// yet been applied. A later successful dispute revision supersedes it.
    pub(crate) async fn pending_dispute_loss(
        &self,
        order: Uuid,
    ) -> Result<Option<PendingDisputeLoss>, Error> {
        let mut connection = self.pool.acquire().await?;
        self.pending_dispute_loss_in(&mut connection, order).await
    }

    pub(crate) async fn pending_dispute_loss_in(
        &self,
        connection: &mut PgConnection,
        order: Uuid,
    ) -> Result<Option<PendingDisputeLoss>, Error> {
        let merchant = self.merchant().ok_or(Error::Disabled)?;
        Ok(sqlx::query_as(
            "SELECT d.event_id, (d.minor_units=c.minor_units AND
                    COALESCE((e.effect->'action'->'Dispute'->>'debit_proven')::bool,false)) AS full_debit
             FROM stripe_dispute_revisions d
             JOIN stripe_verified_events e USING(environment,merchant,event_id)
             JOIN stripe_capture_evidence c USING(order_id,environment,merchant,capture_id)
             WHERE d.order_id=$1 AND d.environment=$2 AND d.merchant=$3 AND d.status='lost'
               AND e.outcome IN ('pending','review')
               AND NOT EXISTS (
                   SELECT FROM stripe_dispute_revisions w
                   WHERE w.environment=d.environment AND w.merchant=d.merchant
                     AND w.dispute_id=d.dispute_id AND w.order_id=d.order_id
                     AND w.provider_time>=d.provider_time AND w.status IN ('won','withdrawn','prevented')
               )
             ORDER BY d.minor_units DESC, d.provider_time DESC, d.event_id LIMIT 1",
        ).bind(order).bind(&self.environment).bind(merchant).fetch_optional(connection).await?)
    }

    pub(crate) async fn apply_dispute_refund_readback(
        &self,
        event_id: &str,
        refund: &crate::refund_policy::Refund,
        outcome: RefundOutcome,
    ) -> Result<(), Error> {
        let merchant = self.merchant().ok_or(Error::Disabled)?;
        crate::refund_policy::record_dispute_refund_readback(
            &self.pool,
            &self.environment,
            refund,
            &scoped_event_id(&self.environment, merchant, event_id)?,
            outcome,
        )
        .await?;
        let service = self.refund_readback_service();
        match service.process_event(merchant, event_id, true).await? {
            Delivery::Accepted {
                outcome: Outcome::Applied,
                ..
            }
            | Delivery::Replay {
                outcome: Outcome::Applied,
                ..
            } => Ok(()),
            _ => Err(Error::Unavailable),
        }
    }

    fn refund_readback_service(&self) -> Service {
        Service {
            provider: self.clone(),
            coins: std::sync::Arc::new(crate::coin_store::CoinPurchases::with_stripe(
                self.pool.clone(),
                crate::coin::CoinSettings {
                    enabled: true,
                    environment: self.environment.clone(),
                    origin: String::new(),
                    packages: Vec::new(),
                },
                self.clone(),
                std::sync::Arc::new(super::settlement::Host(self.pool.clone())),
            )),
        }
    }

    /// Send authoritative cumulative refund readback through the same journal and
    /// transaction as signed refunds. This event namespace is local only.
    pub(crate) async fn apply_refund_readback(
        &self,
        capture: RefundReadback,
        refunded: i64,
        refund: &crate::refund_policy::Refund,
        outcome: RefundOutcome,
    ) -> Result<(), Error> {
        let merchant = self.merchant().ok_or(Error::Disabled)?;
        let service = self.refund_readback_service();
        let effect = Effect {
            payment_intent: Some(capture.payment_intent),
            amount: Amount {
                minor_units: refunded,
                currency: refund.amount.currency.clone(),
            },
            action: Action::Refund {
                capture: capture.capture_id,
                charge_amount: capture.principal,
                payout: Some((refund.request_id, outcome)),
            },
        };
        let digest = Sha256::digest(serde_json::to_vec(&effect).map_err(|_| Error::InvalidInput)?);
        let event = Journal {
            event_id: format!("refund-readback:{:x}", digest),
            kind: "charge.refunded".into(),
            effect: Some(effect),
        };
        match service.ingest(merchant, &event, &digest).await? {
            Delivery::Queued { .. } if refund.coins > 0 => Ok(()),
            Delivery::Accepted { .. }
            | Delivery::Replay {
                outcome: Outcome::Applied | Outcome::Ignored,
                ..
            } => Ok(()),
            _ => Err(Error::Unavailable),
        }
    }
}
