CREATE TABLE stripe_reconciliation_windows (
    environment text NOT NULL,
    merchant text NOT NULL,
    window_end timestamptz NOT NULL,
    PRIMARY KEY (environment, merchant, window_end)
);

-- Retain only the fields decoded by the reconciliation adapter.
CREATE TABLE stripe_reconciliation_readbacks (
    environment text NOT NULL,
    merchant text NOT NULL,
    window_end timestamptz NOT NULL,
    resource text NOT NULL,
    evidence jsonb NOT NULL,
    PRIMARY KEY (environment, merchant, window_end, resource),
    FOREIGN KEY (environment, merchant, window_end)
        REFERENCES stripe_reconciliation_windows ON DELETE CASCADE
);
