-- A Stripe refund can settle after its creation window has been reconciled.
CREATE TABLE stripe_reconciliation_pending_refunds (
    environment text NOT NULL,
    merchant text NOT NULL,
    refund_id text NOT NULL,
    capture_id text NOT NULL,
    PRIMARY KEY (environment, merchant, refund_id)
);
