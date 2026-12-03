-- Repair completed Stripe payouts where an earlier verified external refund
-- and the exact-lot payout together returned the capture principal.
WITH completed AS (
    SELECT o.id AS order_id,i.id AS intent_id
    FROM coin_purchase_orders o
    JOIN payment_intents i ON i.id=o.payment_intent_id
    JOIN stripe_capture_evidence c ON c.order_id=o.id
    JOIN stripe_checkouts s ON s.order_id=o.id AND c.payment_intent=s.payment_intent
                           AND i.provider_reference=s.session_id
    JOIN wallet_operations w ON w.reference_id=o.id AND w.account_id=o.payer_account_id
                             AND w.reason='coin-purchase-refund'
    JOIN wallet_lot_allocations l ON l.operation_id=w.id AND l.purchase_id=o.id
                                 AND w.amount=-l.coins
    JOIN audit_log a ON a.request_id=w.id AND a.target=o.id::text
                    AND a.action='coin_purchase.refund_dispatched'
    JOIN coin_capture_reversals r ON r.order_id=o.id AND r.phase='refund'
         AND a.after->'prior_capture_refunded_minor'=to_jsonb(r.minor_units)
    WHERE o.state='paid' AND o.code='COIN_ORDER_PARTIALLY_REFUNDED'
      AND i.state='succeeded' AND i.provider='stripe' AND i.account_id=o.payer_account_id
      AND c.environment=o.environment AND c.minor_units=i.amount AND c.currency=i.currency
      AND o.minor_units=i.amount AND o.currency=i.currency
      AND a.after->'amount'->>'currency'=i.currency
      AND a.after->'amount'->'minor_units'=to_jsonb(i.amount-r.minor_units)
      AND a.after->'amount'->'minor_units'=to_jsonb(floor(i.amount::numeric*l.coins/o.coins))
), refunded AS (
    UPDATE payment_intents i SET state='refunded',updated_at=now()
    FROM completed c WHERE i.id=c.intent_id AND i.state='succeeded'
    RETURNING c.order_id
)
UPDATE coin_purchase_orders o SET state='refunded',
    code=CASE WHEN o.review_required THEN o.code ELSE 'COIN_ORDER_REFUNDED' END,
    revision=o.revision+1,updated_at=now()
FROM refunded r WHERE o.id=r.order_id AND o.state='paid'
    AND o.code='COIN_ORDER_PARTIALLY_REFUNDED';
