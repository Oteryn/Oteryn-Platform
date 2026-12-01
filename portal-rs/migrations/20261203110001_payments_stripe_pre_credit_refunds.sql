CREATE TABLE stripe_pre_credit_refunds (
    order_id uuid PRIMARY KEY REFERENCES coin_purchase_orders(id),
    request_id uuid NOT NULL UNIQUE,
    outcome text CHECK (outcome IN ('paid','refused','superseded'))
);

-- A verified full return before wallet credit has no purchase invoice.
ALTER TABLE coin_purchase_orders DROP CONSTRAINT coin_purchase_orders_check;
ALTER TABLE coin_purchase_orders ADD CONSTRAINT coin_purchase_orders_check CHECK (
    (state = 'awaiting_payment' AND checkout_url IS NOT NULL AND receipt_id IS NULL)
    OR (state IN ('processing', 'failed') AND checkout_url IS NULL AND receipt_id IS NULL)
    OR (state IN ('paid', 'refunded', 'chargeback') AND checkout_url IS NULL AND receipt_id IS NOT NULL)
    OR (state = 'refunded' AND checkout_url IS NULL AND receipt_id IS NULL
        AND code = 'COIN_ORDER_REFUNDED_BEFORE_CREDIT' AND NOT review_required)
);
