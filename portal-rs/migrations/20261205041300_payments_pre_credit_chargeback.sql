-- A capture fully returned before wallet credit has no purchase invoice.
ALTER TABLE coin_purchase_orders DROP CONSTRAINT coin_purchase_orders_check;
ALTER TABLE coin_purchase_orders ADD CONSTRAINT coin_purchase_orders_check CHECK (
    (state = 'awaiting_payment' AND checkout_url IS NOT NULL AND receipt_id IS NULL)
    OR (state IN ('processing', 'failed') AND checkout_url IS NULL AND receipt_id IS NULL)
    OR (state IN ('paid', 'refunded', 'chargeback') AND checkout_url IS NULL AND receipt_id IS NOT NULL)
    OR (state = 'refunded' AND checkout_url IS NULL AND receipt_id IS NULL
        AND code = 'COIN_ORDER_REFUNDED_BEFORE_CREDIT' AND NOT review_required)
    OR (state = 'chargeback' AND checkout_url IS NULL AND receipt_id IS NULL
        AND environment IN ('stripe:testing', 'stripe:preprod', 'stripe:production')
        AND code = 'COIN_ORDER_CHARGEBACK_BEFORE_CREDIT' AND NOT review_required)
);

-- Close historical mixed losses only when the same verified capture already
-- has both completed reversals and a distinct dispute debit.
WITH repaired AS (
    UPDATE coin_purchase_orders o
    SET state = 'chargeback', code = 'COIN_ORDER_CHARGEBACK_BEFORE_CREDIT',
        review_required = false, revision = revision + 1, updated_at = now()
    FROM payment_intents i, stripe_capture_evidence c
    WHERE o.state = 'processing' AND o.receipt_id IS NULL
      AND i.id = o.payment_intent_id AND i.provider = 'stripe'
      AND i.state IN ('succeeded', 'chargeback')
      AND c.order_id = o.id AND c.environment = o.environment
      AND c.environment IN ('stripe:testing', 'stripe:preprod', 'stripe:production')
      AND c.minor_units = o.minor_units AND c.currency = o.currency
      AND NOT EXISTS (SELECT FROM invoices WHERE intent_id = i.id)
      AND NOT EXISTS (SELECT FROM wallet_operations WHERE id = i.id)
      AND NOT EXISTS (SELECT FROM wallet_purchase_lots WHERE purchase_id = o.id)
      AND EXISTS (
          SELECT FROM coin_capture_reversals r WHERE r.order_id = o.id
            AND NOT EXISTS (SELECT FROM stripe_dispute_reinstatements w
                            WHERE w.order_id = o.id AND w.reversal_id = r.id)
          HAVING bool_or(r.dispute_debit_proven)
             AND max(r.minor_units) FILTER (WHERE r.phase = 'lost')::numeric
                 + max(r.minor_units) FILTER (WHERE r.phase = 'refund') >= c.minor_units
             AND sum(r.coins) = 0
      )
    RETURNING o.id, i.id AS intent_id
), intents AS (
    UPDATE payment_intents i SET state = 'chargeback', updated_at = now()
    FROM repaired r WHERE i.id = r.intent_id RETURNING r.id, i.id AS intent_id
)
INSERT INTO audit_log(action, target, before, after, request_id)
SELECT 'coin_purchase.pre_credit_reversal_reconciled', id::text,
       '{"state":"processing"}', '{"state":"chargeback"}', intent_id
FROM intents;
