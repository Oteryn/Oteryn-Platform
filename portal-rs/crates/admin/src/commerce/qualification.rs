//! Read-only evidence for staff payment reconciliation.
use super::{http::Locale, *};
use oteryn_payments::{
    coin::{CoinSettings, Price},
    provider_webhook::WebhookSettings,
};

pub(super) struct Qualification {
    pub checkout: String,
    pub webhook: String,
    pub payment: Option<Vec<Fact>>,
    pub events: Vec<Vec<Fact>>,
    pub intent_id: Option<Uuid>,
    pub event_id: Option<String>,
}

pub(super) struct Fact {
    pub label: String,
    pub value: String,
}

fn status(locale: Locale, key: Option<&str>) -> String {
    locale.text(key.unwrap_or("qualification-no-record"))
}

impl Qualification {
    pub async fn load(
        pool: &PgPool,
        locale: Locale,
        intent: Option<&str>,
        event: Option<&str>,
    ) -> Result<Self, Error> {
        let intent_id = intent
            .map(|id| oteryn_payments::coin::canonical_id(id).ok_or(Error::Invalid))
            .transpose()?;
        if event.is_some_and(|id| id.len() > 128 || !id.bytes().all(|b| b.is_ascii_graphic())) {
            return Err(Error::Invalid);
        }
        let lookup = |key: &str| std::env::var(key).ok();
        let settings = CoinSettings::from_lookup(lookup);
        let configured = |value| {
            locale.text(if value {
                "qualification-sandbox-configured"
            } else {
                "unavailable"
            })
        };
        let checkout = configured(settings.enabled && !settings.packages.is_empty());
        let webhook =
            configured(settings.enabled && WebhookSettings::from_lookup(lookup).is_some());
        let payment = match intent_id {
            Some(id) => payment(pool, locale, id).await?,
            None => None,
        };
        let event_facts = match event {
            Some(id) => delivery(pool, locale, id).await?,
            None => Vec::new(),
        };
        Ok(Self {
            checkout,
            webhook,
            payment,
            events: event_facts,
            intent_id,
            event_id: event.map(str::to_owned),
        })
    }
}

async fn payment(
    pool: &PgPool,
    locale: Locale,
    id: Uuid,
) -> Result<Option<Vec<Fact>>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT p.state AS payment, p.amount, p.currency, i.id AS receipt,
                c.state AS coin_order, c.review_required, c.id AS coin_order_id, c.exponent,
                w.available_delta AS credit, t.state AS top_up_job,
                CASE WHEN ro.result->>'refund_outcome'='refused' THEN 'refused'
                     ELSE r.state END AS refund,
                f.state AS refund_job, t2.state AS replacement_job,
                COALESCE(v.outcome, CASE WHEN b.debited=b.coins THEN 'debited'
                                        WHEN b.id IS NOT NULL THEN 'shortfall' END) AS reversal,
                COALESCE(v.debited,b.debited) AS debited,
                booking.id AS booking, booking.coins AS refund_coins,
                CASE payout.action
                     WHEN 'coin_purchase.refund_dispatched' THEN 'paid_out'
                     WHEN 'coin_purchase.refund_refused' THEN 'refused'
                     WHEN 'coin_purchase.refund_superseded' THEN 'superseded'
                     ELSE 'queued' END AS exact_refund,
                exact_job.state AS exact_refund_job
         FROM payment_intents p
         LEFT JOIN invoices i ON i.intent_id=p.id AND i.account_id=p.account_id
         LEFT JOIN coin_purchase_orders c ON c.payment_intent_id=p.id AND c.payer_account_id=p.account_id
         LEFT JOIN wallet_operations wo ON wo.id=p.id AND wo.kind='top_up'
         LEFT JOIN wallet_entries w ON w.operation_id=wo.id AND w.account_id=p.account_id
         LEFT JOIN outbox t ON t.kind='wallet.top_up' AND t.idempotency_key=p.id::text
         LEFT JOIN commerce_refunds r ON r.intent_id=p.id
             AND (r.account_id,r.amount,r.currency,r.provider)=(p.account_id,p.amount,p.currency,p.provider)
         LEFT JOIN commerce_operations ro ON ro.id=r.operation_id AND ro.target_id=p.id
         LEFT JOIN outbox f ON f.kind='commerce.refund' AND f.idempotency_key=r.intent_id::text
         LEFT JOIN outbox t2 ON t2.kind='wallet.top_up' AND t2.idempotency_key='refund-refused:' || ro.id::text
             AND r.provider_reference IS NULL AND ro.result->>'refund_outcome'='refused'
             AND t2.payload::text=jsonb_build_object(
                 'intent_id',p.id,'account_id',p.account_id,'amount',p.amount,'currency',p.currency)::text
         LEFT JOIN coin_purchase_reversals v ON v.order_id=c.id AND v.payer_account_id=p.account_id
         LEFT JOIN browser_topup_reversals b ON b.intent_id=p.id AND b.payer=p.account_id AND b.receipt_id=i.id
         LEFT JOIN LATERAL (
             SELECT debit.id,a.coins FROM wallet_lot_allocations a
             JOIN wallet_operations debit ON debit.id=a.operation_id
             WHERE a.purchase_id=c.id AND debit.reference_id=c.id AND debit.account_id=p.account_id
                 AND debit.reason='coin-purchase-refund' AND debit.amount=-a.coins
         ) booking ON true
         LEFT JOIN outbox exact_job ON exact_job.kind=$2 AND exact_job.idempotency_key=c.id::text
             AND exact_job.payload->>'request_id'=booking.id::text
             AND exact_job.payload->>'intent'=p.id::text AND exact_job.payload->>'order'=c.id::text
             AND exact_job.payload->'coins'=to_jsonb(booking.coins)
         LEFT JOIN LATERAL (
             SELECT action FROM audit_log
             WHERE request_id=booking.id AND target=c.id::text
                 AND action IN ('coin_purchase.refund_dispatched','coin_purchase.refund_refused',
                                'coin_purchase.refund_superseded')
             ORDER BY id DESC LIMIT 1
         ) payout ON true
         WHERE p.id=$1",
    )
    .bind(id)
    .bind(oteryn_payments::refund_policy::JOB_KIND)
    .fetch_optional(pool)
    .await?;
    row.map(|r| {
        let fact = |key, value| Fact {
            label: locale.text(key),
            value,
        };
        let state = |column| {
            let value: Option<String> = r.try_get(column)?;
            Ok::<_, sqlx::Error>(value.map_or_else(
                || status(locale, None),
                |value| locale.text(&format!("qualification-state-{value}")),
            ))
        };
        let number = |column| {
            let value: Option<i64> = r.try_get(column)?;
            Ok::<_, sqlx::Error>(value.map_or_else(|| status(locale, None), |n| n.to_string()))
        };
        let identifier = |column| {
            let value: Option<Uuid> = r.try_get(column)?;
            Ok::<_, sqlx::Error>(value.map_or_else(|| status(locale, None), |id| id.to_string()))
        };
        let review = r
            .try_get::<Option<bool>, _>("review_required")?
            .map(|required| {
                if required {
                    "qualification-yes"
                } else {
                    "qualification-no"
                }
            });
        let minor_units: i64 = r.try_get("amount")?;
        let currency: String = r.try_get("currency")?;
        let amount = match r.try_get::<Option<i16>, _>("exponent")? {
            Some(exponent) => Price {
                minor_units,
                currency,
                exponent: u8::try_from(exponent)
                    .map_err(|_| sqlx::Error::Protocol("invalid coin price exponent".into()))?,
            }
            .display(),
            None => super::http::format_refund_amount(minor_units, &currency),
        };
        let mut facts = vec![
            fact("qualification-payment", state("payment")?),
            fact("qualification-price", amount),
            fact("qualification-receipt", identifier("receipt")?),
            fact("qualification-order-id", identifier("coin_order_id")?),
            fact("qualification-order", state("coin_order")?),
            fact("qualification-credit", number("credit")?),
            fact("qualification-top-up-job", state("top_up_job")?),
            fact("qualification-reversal", state("reversal")?),
            fact("qualification-debited", number("debited")?),
            fact("qualification-review", status(locale, review)),
        ];
        if r.try_get::<Option<String>, _>("replacement_job")?.is_some() {
            facts.push(fact(
                "qualification-replacement-job",
                state("replacement_job")?,
            ));
        }
        let booked = r.try_get::<Option<Uuid>, _>("booking")?.is_some();
        if !booked || r.try_get::<Option<String>, _>("refund")?.is_some() {
            facts.push(fact("qualification-refund", state("refund")?));
            facts.push(fact("qualification-refund-job", state("refund_job")?));
        }
        if booked {
            facts.extend([
                fact("qualification-refund-booking", identifier("booking")?),
                fact("qualification-refund-coins", number("refund_coins")?),
                fact("qualification-exact-refund", state("exact_refund")?),
                fact("qualification-refund-job", state("exact_refund_job")?),
            ]);
        }
        Ok(facts)
    })
    .transpose()
}

async fn delivery(pool: &PgPool, locale: Locale, id: &str) -> Result<Vec<Vec<Fact>>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT 'test' AS provider, NULL::text AS environment, NULL::text AS merchant,
                e.event_type, e.outcome, p.id AS payment_id
         FROM payment_provider_webhook_events e
         LEFT JOIN payment_intents p ON p.provider='test' AND p.provider_reference=e.order_reference
             AND EXISTS (SELECT 1 FROM coin_purchase_orders c WHERE c.payment_intent_id=p.id)
         WHERE e.event_id=$1
         UNION ALL
         SELECT 'stripe', e.environment, e.merchant, e.kind, e.outcome, payment.id
         FROM stripe_verified_events e
         LEFT JOIN stripe_checkouts s ON s.payment_intent=e.effect->>'payment_intent'
         LEFT JOIN stripe_checkout_requests r ON r.order_id=s.order_id AND r.status='bound'
             AND r.environment=e.environment AND r.merchant=e.merchant
         LEFT JOIN coin_purchase_orders c ON c.id=r.order_id
         LEFT JOIN payment_intents payment ON payment.id=c.payment_intent_id AND payment.provider='stripe'
             AND payment.provider_reference=s.session_id AND payment.account_id=c.payer_account_id
             AND (payment.amount,payment.currency)=(r.minor_units,r.currency)
         WHERE e.event_id=$1
         UNION ALL
         SELECT 'stripe', NULL, NULL,
                CASE WHEN cr.phase='refund' THEN 'refund'
                     WHEN cr.id IS NOT NULL OR e.won_dispute IS NOT NULL
                         OR e.pending_loss_order IS NOT NULL THEN 'chargeback' END,
                e.outcome, c.payment_intent_id
         FROM stripe_events e
         LEFT JOIN coin_capture_reversals cr ON cr.event_id=e.event_id
         LEFT JOIN coin_purchase_orders c ON c.id=COALESCE(cr.order_id,e.pending_loss_order)
         WHERE e.event_id=$1 AND NOT EXISTS (
             SELECT FROM stripe_verified_events qualified
             WHERE qualified.event_id=e.event_id AND qualified.body_sha256=e.body_sha256
         )
         ORDER BY provider,environment,merchant",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|r| {
            let kind: Option<String> = r.try_get("event_type")?;
            let outcome: String = r.try_get("outcome")?;
            let payment: Option<Uuid> = r.try_get("payment_id")?;
            let fact = |key, value| Fact {
                label: locale.text(key),
                value,
            };
            let mut facts = vec![fact("qualification-provider", r.try_get("provider")?)];
            for (column, key) in [
                ("environment", "qualification-environment"),
                ("merchant", "qualification-merchant"),
            ] {
                if let Some(value) = r.try_get(column)? {
                    facts.push(fact(key, value));
                }
            }
            let kind_label = match kind.as_deref() {
                Some("refund" | "charge.refunded") => "qualification-refund",
                Some(kind) if kind == "chargeback" || kind.starts_with("charge.dispute.") => {
                    "qualification-state-chargeback"
                }
                _ => "qualification-other-event",
            };
            facts.extend([
                fact("qualification-event-type", locale.text(kind_label)),
                fact(
                    "qualification-event-result",
                    locale.text(&format!("qualification-state-{outcome}")),
                ),
                fact(
                    "qualification-intent-id",
                    payment.map_or_else(|| status(locale, None), |id| id.to_string()),
                ),
            ]);
            Ok(facts)
        })
        .collect()
}
