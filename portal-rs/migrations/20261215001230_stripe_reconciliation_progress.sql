CREATE TABLE stripe_reconciliation_progress (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    environment text NOT NULL,
    merchant text NOT NULL,
    window_start timestamptz NOT NULL,
    window_end timestamptz NOT NULL,
    generation bigint NOT NULL DEFAULT 0,
    cursor jsonb NOT NULL DEFAULT '{"phase":"charges","after":null,"statement_after":null}',
    CHECK (window_start < window_end),
    UNIQUE (environment, merchant)
);

CREATE TABLE stripe_reconciliation_seen (
    scan_id uuid NOT NULL REFERENCES stripe_reconciliation_progress(id) ON DELETE CASCADE,
    stream text NOT NULL,
    reference text NOT NULL,
    PRIMARY KEY (scan_id, stream, reference)
);

CREATE TABLE stripe_reconciliation_observations (
    scan_id uuid NOT NULL REFERENCES stripe_reconciliation_progress(id) ON DELETE CASCADE,
    kind text NOT NULL,
    reference text NOT NULL,
    reason text,
    local_evidence jsonb,
    provider_evidence jsonb,
    evidence_sha256 text NOT NULL,
    PRIMARY KEY (scan_id, kind, reference)
);

CREATE TABLE stripe_reconciliation_statement_entries (
    scan_id uuid NOT NULL REFERENCES stripe_reconciliation_progress(id) ON DELETE CASCADE,
    reference text NOT NULL,
    entry text NOT NULL,
    component boolean NOT NULL,
    valid boolean NOT NULL,
    net bigint NOT NULL,
    PRIMARY KEY (scan_id, reference)
);
