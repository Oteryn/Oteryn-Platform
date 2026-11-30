CREATE TABLE pd_journal_reminder_preferences (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    kind text NOT NULL CHECK (kind IN ('premium', 'boss', 'stamina', 'bazaar')),
    channel text NOT NULL CHECK (channel IN ('email', 'web_push')),
    enabled boolean NOT NULL DEFAULT false,
    consent_revision uuid NOT NULL DEFAULT uuidv7(),
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (account_id, kind, channel)
);
