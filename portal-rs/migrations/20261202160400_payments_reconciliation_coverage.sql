-- NULL coverage on older rows means the original atomic scan completed.
ALTER TABLE payment_reconciliation_runs
    ADD COLUMN covered_until timestamptz,
    ADD COLUMN slice_end timestamptz,
    ADD COLUMN dispute_after text,
    ADD COLUMN page_cursor jsonb,
    ADD CHECK (page_cursor IS NULL OR slice_end IS NOT NULL),
    ADD CHECK (covered_until BETWEEN window_start AND window_end),
    ADD CHECK (slice_end IS NULL OR (slice_end > covered_until AND slice_end <= window_end));

CREATE INDEX stripe_dispute_reconciliation_revisit ON stripe_dispute_revisions
    (environment, merchant, dispute_id, provider_time DESC, event_id DESC);
