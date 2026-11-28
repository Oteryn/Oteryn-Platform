-- One explicitly opted-in browser per account. Generation changes fence queued pushes.
CREATE TABLE pd_journal_push_subscriptions (
    id uuid PRIMARY KEY,
    account_id uuid NOT NULL UNIQUE REFERENCES accounts(id) ON DELETE CASCADE,
    endpoint text NOT NULL UNIQUE CHECK (length(endpoint) BETWEEN 1 AND 2200),
    p256dh text NOT NULL CHECK (length(p256dh) = 87),
    auth text NOT NULL CHECK (length(auth) = 22),
    expires_at_ms bigint CHECK (expires_at_ms > 0),
    consented_at timestamptz NOT NULL DEFAULT statement_timestamp()
);

-- Keep the claim with the intent so the delivery ID cannot be reused.
-- A removed subscription generation has no destination.
CREATE TABLE pd_journal_push_queue (
    intent_id uuid PRIMARY KEY REFERENCES pd_scoped_reminders(id) ON DELETE CASCADE,
    subscription_id uuid NOT NULL,
    claimed boolean NOT NULL DEFAULT false
);
CREATE INDEX pd_journal_push_queue_pending ON pd_journal_push_queue(intent_id) WHERE NOT claimed;
