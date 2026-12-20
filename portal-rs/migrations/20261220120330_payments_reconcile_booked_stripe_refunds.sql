-- A historical binding routes already-paid orders through the existing
-- capture and reversal journal. It has no creation request to replay.
ALTER TABLE stripe_checkout_requests
    ADD COLUMN historical_capture_binding boolean NOT NULL DEFAULT false,
    ADD CONSTRAINT stripe_checkout_historical_capture_bound
        CHECK (NOT historical_capture_binding OR (status = 'bound' AND request_body = ''));

CREATE TRIGGER stripe_checkout_historical_capture_immutable
    BEFORE UPDATE OF historical_capture_binding ON stripe_checkout_requests
    FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

CREATE TABLE stripe_refund_capture_retries (
    job_id uuid NOT NULL REFERENCES outbox(id) ON DELETE CASCADE,
    merchant text NOT NULL,
    retry_at timestamptz NOT NULL,
    PRIMARY KEY (job_id, merchant)
);
