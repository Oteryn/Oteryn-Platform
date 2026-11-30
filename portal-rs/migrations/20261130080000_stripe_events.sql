-- Preserve the creation key across timeouts and bind remote identifiers to one
-- local operation. Neither checkout URLs nor provider response bodies are audited.
ALTER TABLE coin_purchase_orders ADD COLUMN stripe_checkout_started_at timestamptz;

CREATE TABLE stripe_checkouts (
    order_id uuid PRIMARY KEY REFERENCES coin_purchase_orders(id),
    session_id text UNIQUE,
    checkout_url text,
    payment_intent text UNIQUE,
    captured_at timestamptz,
    CHECK (checkout_url IS NULL OR session_id IS NOT NULL),
    CHECK (captured_at IS NULL OR payment_intent IS NOT NULL)
);

CREATE TABLE stripe_events (
    event_id text PRIMARY KEY,
    body_sha256 bytea NOT NULL CHECK (octet_length(body_sha256) = 32),
    won_dispute text,
    outcome text NOT NULL CHECK (outcome IN (
        'pending', 'applied', 'ignored', 'unknown_order', 'rejected', 'illegal_transition'
    ))
);

CREATE INDEX stripe_events_won_dispute ON stripe_events(won_dispute) WHERE won_dispute IS NOT NULL;
