CREATE TABLE payment_reconciliation_coverage (
    environment text NOT NULL,
    merchant text NOT NULL,
    window_start timestamptz NOT NULL,
    window_end timestamptz NOT NULL,
    covered_through timestamptz,
    progress jsonb,
    revision bigint NOT NULL DEFAULT 0,
    PRIMARY KEY (environment, merchant),
    CHECK (window_start < window_end),
    CHECK ((progress IS NULL AND covered_through IS NOT DISTINCT FROM window_end)
        OR (progress IS NOT NULL AND (covered_through IS NULL OR covered_through < window_end)))
);

CREATE TABLE payment_reconciliation_followups (
    environment text NOT NULL,
    merchant text NOT NULL,
    kind text NOT NULL CHECK (kind IN ('charge', 'refund', 'dispute', 'payout')),
    reference text NOT NULL,
    checked_through timestamptz NOT NULL,
    PRIMARY KEY (environment, merchant, kind, reference),
    FOREIGN KEY (environment, merchant) REFERENCES payment_reconciliation_coverage
        (environment, merchant)
);

CREATE INDEX payment_reconciliation_followups_due
    ON payment_reconciliation_followups (environment, merchant, checked_through, kind, reference);

-- Retain membership across page boundaries until the window is complete.
CREATE TABLE payment_reconciliation_seen (
    environment text NOT NULL,
    merchant text NOT NULL,
    window_end timestamptz NOT NULL,
    stream text NOT NULL,
    reference text NOT NULL,
    PRIMARY KEY (environment, merchant, window_end, stream, reference),
    FOREIGN KEY (environment, merchant) REFERENCES payment_reconciliation_coverage
        (environment, merchant)
);
