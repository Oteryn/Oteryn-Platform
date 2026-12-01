CREATE TABLE stripe_checkout_requests (
    order_id uuid PRIMARY KEY REFERENCES stripe_checkouts(order_id),
    environment text NOT NULL,
    merchant text NOT NULL,
    request_key uuid NOT NULL,
    minor_units bigint NOT NULL CHECK (minor_units > 0),
    currency text NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    request_body text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    retry_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    status text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending','bound','review')),
    UNIQUE (environment, merchant, request_key)
);
CREATE INDEX stripe_checkout_requests_pending
    ON stripe_checkout_requests(environment, merchant, retry_at, order_id)
    WHERE status = 'pending';

CREATE TABLE stripe_verified_events (
    environment text NOT NULL,
    merchant text NOT NULL,
    event_id text NOT NULL,
    kind text NOT NULL,
    body_sha256 bytea NOT NULL CHECK (octet_length(body_sha256) = 32),
    effect jsonb,
    outcome text NOT NULL DEFAULT 'pending' CHECK (outcome IN (
        'pending','applied','ignored','rejected','unknown_order','illegal_transition','review'
    )),
    received_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    retry_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (environment, merchant, event_id)
);
CREATE INDEX stripe_verified_events_pending
    ON stripe_verified_events(environment, merchant, retry_at, event_id)
    WHERE outcome = 'pending';

CREATE TABLE stripe_capture_evidence (
    order_id uuid PRIMARY KEY REFERENCES stripe_checkout_requests(order_id),
    environment text NOT NULL,
    merchant text NOT NULL,
    capture_id text NOT NULL,
    payment_intent text NOT NULL,
    captured_at timestamptz NOT NULL,
    method text NOT NULL,
    market text NOT NULL,
    authentication text NOT NULL,
    minor_units bigint NOT NULL CHECK (minor_units > 0),
    currency text NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    UNIQUE (environment, merchant, capture_id),
    UNIQUE (environment, merchant, payment_intent)
);

CREATE TABLE stripe_dispute_revisions (
    environment text NOT NULL,
    merchant text NOT NULL,
    event_id text NOT NULL,
    dispute_id text NOT NULL,
    order_id uuid NOT NULL REFERENCES stripe_checkout_requests(order_id),
    payer uuid NOT NULL REFERENCES accounts(id),
    capture_id text NOT NULL,
    provider_time timestamptz NOT NULL,
    status text NOT NULL CHECK (status IN (
        'open','inquiry','won','lost','withdrawn'
    )),
    reason text NOT NULL,
    minor_units bigint NOT NULL CHECK (minor_units > 0),
    currency text NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    PRIMARY KEY (environment, merchant, event_id),
    FOREIGN KEY (environment, merchant, event_id)
        REFERENCES stripe_verified_events(environment, merchant, event_id)
);
CREATE INDEX stripe_dispute_revisions_payer ON stripe_dispute_revisions(payer);
CREATE INDEX stripe_dispute_revisions_order ON stripe_dispute_revisions(order_id);
CREATE INDEX stripe_dispute_revisions_history
    ON stripe_dispute_revisions(environment, merchant, dispute_id, provider_time DESC);

CREATE INDEX stripe_verified_events_pending_intent
    ON stripe_verified_events(environment, merchant, (effect->>'payment_intent'))
    WHERE outcome = 'pending';

CREATE TRIGGER stripe_checkout_request_binding_immutable
    BEFORE UPDATE OF order_id, environment, merchant, request_key, minor_units, currency, request_body
    ON stripe_checkout_requests FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();
CREATE TRIGGER stripe_verified_event_binding_immutable
    BEFORE UPDATE OF environment, merchant, event_id, kind, body_sha256, effect
    ON stripe_verified_events FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();
CREATE TRIGGER stripe_capture_evidence_immutable
    BEFORE UPDATE OR DELETE OR TRUNCATE
    ON stripe_capture_evidence FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();
CREATE TRIGGER stripe_dispute_revisions_immutable
    BEFORE UPDATE OR DELETE OR TRUNCATE
    ON stripe_dispute_revisions FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();
