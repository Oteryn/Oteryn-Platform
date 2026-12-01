-- Verified observations are staged until reconciliation commits its run.
CREATE TABLE stripe_reconciliation_pages (
    environment text NOT NULL,
    merchant text NOT NULL,
    window_start timestamptz NOT NULL,
    resource text NOT NULL CHECK (char_length(resource) BETWEEN 1 AND 512),
    page jsonb NOT NULL,
    observed_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (environment,merchant,window_start,resource)
);
