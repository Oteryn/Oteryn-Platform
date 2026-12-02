-- Qualified Stripe increments already journaled before the first credit
-- can consume all captured principal while the intent still says succeeded.
-- Preserve the order's review fence and Wallet state.
WITH covered AS (
    SELECT o.payment_intent_id,
           max(r.minor_units) FILTER (WHERE r.phase = 'refund') AS refunded,
           max(r.minor_units) FILTER (WHERE r.phase = 'lost') AS disputed,
           bool_or(r.dispute_debit_proven) AS distinct_debit,
           o.minor_units AS principal
    FROM coin_purchase_orders o
    JOIN stripe_capture_evidence c ON c.order_id = o.id
        AND c.environment = o.environment AND c.minor_units = o.minor_units
        AND c.currency = o.currency
    JOIN stripe_checkouts s ON s.order_id = o.id AND s.payment_intent = c.payment_intent
    JOIN payment_intents p ON p.id = o.payment_intent_id AND p.provider = 'stripe'
        AND p.provider_reference = s.session_id AND p.account_id = o.payer_account_id
        AND p.state = 'succeeded' AND p.amount = o.minor_units AND p.currency = o.currency
    JOIN coin_capture_reversals r ON r.order_id = o.id AND r.payer = o.payer_account_id
    WHERE o.receipt_id IS NULL AND o.state = 'processing' AND o.review_required
    GROUP BY o.id
    HAVING bool_and(r.coins = 0)
)
UPDATE payment_intents p SET state = 'chargeback', updated_at = now()
FROM covered
WHERE p.id = covered.payment_intent_id
    AND p.state = 'succeeded'
    AND covered.distinct_debit
    AND covered.refunded BETWEEN 1 AND covered.principal - 1
    AND covered.disputed BETWEEN 1 AND covered.principal - 1
    AND covered.disputed >= covered.principal - covered.refunded;
