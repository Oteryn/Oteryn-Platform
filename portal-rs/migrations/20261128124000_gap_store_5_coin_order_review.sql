-- Keep the checkout's terminal state and its provider binding for late event audit.
ALTER TABLE coin_purchase_orders
    ADD COLUMN sandbox_expired_at timestamptz
    CHECK (sandbox_expired_at IS NULL OR (state = 'failed' AND NOT review_required));

CREATE INDEX coin_purchase_awaiting_payer
    ON coin_purchase_orders (payer_account_id, environment, id)
    WHERE state = 'awaiting_payment';

-- Reconciliation proves that the succeeded intent has admitted provider evidence.
CREATE INDEX payment_events_succeeded_intent
    ON payment_events (intent_id, provider)
    WHERE state = 'succeeded';
