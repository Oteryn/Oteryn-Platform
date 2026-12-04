-- Keep unresolved provider refunds in subsequent scans after their creation
-- date drops out of the Stripe list window. No payment effects are applied.
CREATE TABLE stripe_reconciliation_pending_refunds (
    environment text NOT NULL,
    merchant text NOT NULL,
    refund_id text NOT NULL,
    charge_id text NOT NULL,
    PRIMARY KEY (environment, merchant, refund_id)
);
