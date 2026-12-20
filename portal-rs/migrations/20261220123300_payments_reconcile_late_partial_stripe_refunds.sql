-- Reconcile legacy full refunds even when an older partial refund arrived
-- later. Keep the original migration valid for databases that applied it.
--
-- The webhook locks the order before writing a capture reversal. Lock the
-- candidate orders before taking the snapshot used to check the journal.
SELECT o.id FROM coin_purchase_orders o
JOIN payment_intents i ON i.id = o.payment_intent_id
WHERE o.state = 'processing' AND o.review_required AND o.receipt_id IS NULL
  AND o.code = 'COIN_ORDER_REVERSAL_REVIEW_REQUIRED'
  AND o.environment IN ('stripe:testing', 'stripe:preprod', 'stripe:production')
  AND i.provider = 'stripe' AND i.state = 'refunded'
ORDER BY o.id
FOR UPDATE OF o;

WITH repaired AS (
    UPDATE coin_purchase_orders o
    SET state = 'refunded', code = 'COIN_ORDER_REFUNDED_BEFORE_CREDIT',
        review_required = false, revision = revision + 1, updated_at = now()
    FROM payment_intents i, coin_purchase_reversals r, stripe_capture_evidence c
    JOIN stripe_checkouts s ON s.order_id = c.order_id AND s.payment_intent = c.payment_intent
    WHERE o.state = 'processing' AND o.review_required AND o.receipt_id IS NULL
      AND o.code = 'COIN_ORDER_REVERSAL_REVIEW_REQUIRED'
      AND o.environment IN ('stripe:testing', 'stripe:preprod', 'stripe:production')
      AND i.id = o.payment_intent_id AND i.state = 'refunded' AND i.provider = 'stripe'
      AND i.account_id = o.payer_account_id AND i.provider_reference = s.session_id
      AND i.amount = o.minor_units AND i.currency = o.currency
      AND c.order_id = o.id AND c.environment = o.environment
      AND c.minor_units = o.minor_units AND c.currency = o.currency
      AND r.order_id = o.id AND r.payer_account_id = o.payer_account_id AND r.coins = o.coins
      AND r.provider = 'stripe' AND r.kind = 'refund' AND r.outcome = 'fenced'
      AND r.debited = 0 AND NOT r.partial
      AND EXISTS (
          SELECT FROM payment_events p
          WHERE p.intent_id = i.id AND p.provider = r.provider AND p.state = 'refunded'
            AND p.provider_event_id = r.provider_event_id
      )
      AND EXISTS (
          SELECT FROM stripe_verified_events e
          WHERE e.environment = c.environment AND e.merchant = c.merchant
            AND e.kind = 'charge.refunded' AND e.outcome = 'applied'
            AND e.effect->>'payment_intent' = c.payment_intent
            AND e.effect#>>'{amount,currency}' = c.currency
            AND e.effect#>>'{amount,minor_units}' = c.minor_units::text
            AND e.effect#>>'{action,Refund,capture}' = c.capture_id
            AND e.effect#>>'{action,Refund,charge_amount}' = c.minor_units::text
            -- Match scoped_event_id: SHA-256 of the compact JSON tuple.
            AND r.provider_event_id = 'stripe:' || encode(sha256(convert_to(
                format('[%s,%s,%s]', to_json(e.environment), to_json(e.merchant), to_json(e.event_id)),
                'UTF8')), 'hex')
      )
      -- Refund amounts are cumulative. A smaller authenticated snapshot of
      -- the same charge is compatible with the bound full refund above.
      AND NOT EXISTS (
          SELECT FROM coin_capture_reversals j
          WHERE j.order_id = o.id AND NOT (
              j.phase = 'refund' AND j.payer = o.payer_account_id
              AND j.coins = 0 AND j.allocated = 0 AND j.debited = 0
              AND j.minor_units < c.minor_units
              AND EXISTS (
                  SELECT FROM stripe_verified_events e
                  JOIN stripe_events linked ON linked.event_id = j.event_id
                      AND linked.body_sha256 = e.body_sha256 AND linked.outcome = 'applied'
                  WHERE e.environment = c.environment AND e.merchant = c.merchant
                    AND e.kind = 'charge.refunded' AND e.outcome = 'applied'
                    AND e.effect->>'payment_intent' = c.payment_intent
                    AND e.effect#>>'{amount,currency}' = c.currency
                    AND e.effect#>>'{amount,minor_units}' = j.minor_units::text
                    AND e.effect#>>'{action,Refund,capture}' = c.capture_id
                    AND e.effect#>>'{action,Refund,charge_amount}' = c.minor_units::text
                    AND e.effect#>'{action,Refund,payout}' IS NULL
                    AND j.event_id = 'stripe:' || encode(sha256(convert_to(
                        format('[%s,%s,%s]', to_json(e.environment), to_json(e.merchant), to_json(e.event_id)),
                        'UTF8')), 'hex')
              )
          )
      )
      AND NOT EXISTS (SELECT FROM stripe_pre_credit_refunds
                      WHERE order_id = o.id AND outcome IS DISTINCT FROM 'refused')
      AND NOT EXISTS (SELECT FROM invoices WHERE intent_id = i.id)
      AND NOT EXISTS (SELECT FROM wallet_operations WHERE id = i.id)
      AND NOT EXISTS (SELECT FROM wallet_purchase_lots WHERE purchase_id = o.id)
    RETURNING o.id, i.id AS intent_id
)
INSERT INTO audit_log(action, target, before, after, request_id)
SELECT 'coin_purchase.pre_credit_reversal_reconciled', id::text,
       '{"state":"processing"}', '{"state":"refunded"}', intent_id
FROM repaired;
