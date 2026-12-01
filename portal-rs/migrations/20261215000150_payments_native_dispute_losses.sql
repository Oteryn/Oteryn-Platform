-- Bind a native pre-credit fence to the exact verified loss that created it.
-- The provider event key uses the same compact JSON tuple as scoped_event_id.
CREATE VIEW stripe_native_dispute_losses AS
SELECT r.id, r.order_id, r.provider_event_id AS event_id, r.payer_account_id AS payer,
       d.dispute_id, d.minor_units, r.created_at, e.body_sha256,
       COALESCE((e.effect->'action'->'Dispute'->>'debit_proven')::boolean, false)
           AS dispute_debit_proven
FROM coin_purchase_reversals r
JOIN coin_purchase_orders o ON o.id=r.order_id AND o.payer_account_id=r.payer_account_id
JOIN payment_intents i ON i.id=o.payment_intent_id AND i.provider=r.provider
    AND i.account_id=r.payer_account_id AND i.state='chargeback'
JOIN payment_events p ON p.intent_id=i.id AND p.provider=r.provider
    AND p.provider_event_id=r.provider_event_id AND p.state='chargeback'
JOIN stripe_capture_evidence c ON c.order_id=o.id AND c.environment=o.environment
    AND c.currency=i.currency AND c.minor_units=i.amount
JOIN stripe_dispute_revisions d ON d.order_id=c.order_id AND d.environment=c.environment
    AND d.merchant=c.merchant AND d.capture_id=c.capture_id AND d.payer=r.payer_account_id
    AND d.currency=c.currency AND d.minor_units=c.minor_units AND d.status='lost'
JOIN stripe_verified_events e ON e.environment=d.environment AND e.merchant=d.merchant
    AND e.event_id=d.event_id
WHERE r.kind='chargeback' AND r.provider='stripe' AND r.outcome='fenced'
  AND NOT r.partial AND r.debited=0 AND r.bazaar_allocated=0
  AND o.receipt_id IS NULL AND o.state IN ('processing', 'chargeback')
  AND e.outcome='applied' AND e.effect->>'payment_intent'=c.payment_intent
  AND r.provider_event_id='stripe:' || encode(sha256(convert_to(
      array_to_json(ARRAY[d.environment,d.merchant,d.event_id])::text, 'UTF8')), 'hex')
  AND NOT EXISTS (SELECT FROM invoices WHERE intent_id=i.id)
  AND NOT EXISTS (SELECT FROM wallet_operations WHERE id=i.id)
  AND NOT EXISTS (SELECT FROM wallet_purchase_lots WHERE purchase_id=o.id);
