ALTER TABLE coin_purchase_orders
    ADD COLUMN cancelled_at timestamptz,
    ADD COLUMN expiry_checked_at timestamptz,
    ADD CHECK (cancelled_at IS NULL OR (state = 'failed' AND checkout_url IS NULL));

CREATE INDEX coin_purchase_orders_expiry
    ON coin_purchase_orders (environment, created_at, id)
    WHERE state = 'awaiting_payment' AND NOT review_required;
