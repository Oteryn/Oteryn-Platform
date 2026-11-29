CREATE TABLE payment_reconciliation_runs (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    environment text NOT NULL,
    merchant text NOT NULL,
    window_start timestamptz NOT NULL,
    window_end timestamptz NOT NULL,
    CHECK (window_start < window_end),
    UNIQUE (environment, merchant, window_end)
);

CREATE TABLE payment_reconciliation_discrepancies (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    first_run_id uuid NOT NULL REFERENCES payment_reconciliation_runs(id),
    environment text NOT NULL,
    merchant text NOT NULL,
    kind text NOT NULL CHECK (kind IN ('charge', 'refund', 'dispute', 'payout')),
    reference text NOT NULL,
    reason text NOT NULL CHECK (reason IN ('missing_local', 'missing_provider',
        'amount_mismatch', 'binding_mismatch', 'status_mismatch', 'missing_local_reversal', 'payout_unverifiable')),
    local_evidence jsonb,
    provider_evidence jsonb,
    evidence_sha256 text NOT NULL CHECK (evidence_sha256 ~ '^[0-9a-f]{64}$'),
    created_at timestamptz NOT NULL DEFAULT now(),
    resolved_at timestamptz,
    resolved_by uuid,
    resolution_note text,
    CHECK ((resolved_at IS NULL) = (resolved_by IS NULL)
        AND (resolved_at IS NULL) = (resolution_note IS NULL)
        AND (resolution_note IS NULL OR char_length(btrim(resolution_note)) BETWEEN 10 AND 500)),
    UNIQUE (environment, merchant, kind, reference, reason, evidence_sha256)
);

CREATE INDEX payment_reconciliation_open
    ON payment_reconciliation_discrepancies (id) WHERE resolved_at IS NULL;

CREATE INDEX stripe_capture_reconciliation_window
    ON stripe_capture_evidence (environment, merchant, captured_at);
CREATE INDEX stripe_dispute_reconciliation_window
    ON stripe_dispute_revisions (environment, merchant, provider_time);
CREATE INDEX coin_capture_refund_reconciliation_window
    ON coin_capture_reversals (created_at, order_id) WHERE phase = 'refund';
CREATE INDEX stripe_order_refund_reconciliation_window
    ON coin_purchase_reversals (created_at, order_id) WHERE kind = 'refund' AND provider = 'stripe';
CREATE INDEX stripe_dispatched_refund_reconciliation_window
    ON audit_log (created_at, target) WHERE action = 'coin_purchase.refund_dispatched';
