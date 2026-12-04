ALTER TABLE stripe_reconciliation_pending_refunds
    ADD COLUMN last_checked timestamptz NOT NULL DEFAULT '-infinity';

CREATE INDEX stripe_reconciliation_pending_refund_revisit
    ON stripe_reconciliation_pending_refunds(environment, merchant, last_checked, refund_id);
