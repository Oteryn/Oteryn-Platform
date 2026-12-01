-- Restore the dispute binding for whole-order Stripe fences that predate
-- dispute-scoped pre-credit losses. Keep the original fence and payment event.
WITH legacy_losses AS MATERIALIZED (
    SELECT f.id, f.order_id, f.provider_event_id, d.payer, d.dispute_id, d.minor_units,
           e.body_sha256, e.effect->'action'->'Dispute'->>'debit_proven' = 'true' AS proved,
           f.created_at, c.environment, c.merchant, c.payment_intent, c.capture_id, c.currency
    FROM coin_purchase_reversals f
    JOIN coin_purchase_orders o ON o.id=f.order_id AND o.payer_account_id=f.payer_account_id
    JOIN payment_intents i ON i.id=o.payment_intent_id AND i.account_id=o.payer_account_id
    JOIN stripe_capture_evidence c ON c.order_id=o.id AND c.environment=o.environment
    JOIN stripe_dispute_revisions d ON d.order_id=o.id AND d.payer=f.payer_account_id
        AND d.environment=c.environment AND d.merchant=c.merchant AND d.capture_id=c.capture_id
        AND d.minor_units=c.minor_units AND d.currency=c.currency AND d.status='lost'
    JOIN stripe_verified_events e ON e.environment=d.environment AND e.merchant=d.merchant AND e.event_id=d.event_id
    JOIN payment_events p ON p.intent_id=i.id AND p.provider=f.provider
        AND p.provider_event_id=f.provider_event_id AND p.state='chargeback'
    WHERE f.provider='stripe' AND f.kind='chargeback' AND f.outcome='fenced' AND NOT f.partial
      AND o.state='processing' AND o.review_required AND o.receipt_id IS NULL
      AND i.provider='stripe' AND i.state='chargeback'
      AND i.amount=o.minor_units AND i.currency=o.currency
      AND c.minor_units=o.minor_units AND c.currency=o.currency
      AND e.outcome='applied' AND e.effect->>'payment_intent'=c.payment_intent
      AND e.effect->'action'->'Dispute'->>'status'='lost'
      AND e.effect->'action'->'Dispute'->>'id'=d.dispute_id
      AND e.effect->'action'->'Dispute'->>'capture'=c.capture_id
      AND f.provider_event_id='stripe:' || encode(sha256(convert_to(
          '[' || to_json(d.environment)::text || ',' || to_json(d.merchant)::text || ','
              || to_json(d.event_id)::text || ']', 'UTF8')), 'hex')
      AND EXISTS (SELECT FROM payment_events s
                  WHERE s.intent_id=i.id AND s.provider='stripe' AND s.state='succeeded')
      AND EXISTS (SELECT FROM wallet_accounts w WHERE w.account_id=d.payer)
      AND NOT EXISTS (SELECT FROM invoices WHERE intent_id=i.id)
      AND NOT EXISTS (SELECT FROM wallet_operations WHERE id=i.id)
      AND NOT EXISTS (SELECT FROM wallet_purchase_lots WHERE purchase_id=o.id)
), linked_events AS (
    INSERT INTO stripe_events(event_id,body_sha256,outcome)
    SELECT provider_event_id,body_sha256,'applied' FROM legacy_losses
    ON CONFLICT DO NOTHING
    RETURNING event_id
), bound_losses AS (
    INSERT INTO coin_capture_reversals(id,order_id,event_id,payer,phase,dispute_id,
                                       minor_units,coins,allocated,debited,dispute_debit_proven,created_at)
    SELECT id,order_id,provider_event_id,payer,'lost',dispute_id,minor_units,0,0,0,
           COALESCE(proved,false),created_at
    FROM legacy_losses l
    WHERE EXISTS (SELECT FROM linked_events e WHERE e.event_id=l.provider_event_id)
       OR EXISTS (SELECT FROM stripe_events e
                  WHERE e.event_id=l.provider_event_id AND e.body_sha256=l.body_sha256)
    ON CONFLICT DO NOTHING
    RETURNING id
)
-- The earlier fence could have caused a subsequent whole-charge refund to be
-- ignored. Reconsider that signed evidence before allowing credit of the capture.
UPDATE stripe_verified_events e SET outcome='pending',retry_at=clock_timestamp()
FROM legacy_losses l JOIN bound_losses b USING (id)
WHERE e.environment=l.environment AND e.merchant=l.merchant AND e.outcome='ignored'
  AND e.effect->>'payment_intent'=l.payment_intent
  AND e.effect->'action'->'Refund'->>'capture'=l.capture_id
  AND e.effect->'action'->'Refund'->>'charge_amount'=l.minor_units::text
  AND e.effect->'amount'->>'minor_units'=l.minor_units::text AND e.effect->'amount'->>'currency'=l.currency;
