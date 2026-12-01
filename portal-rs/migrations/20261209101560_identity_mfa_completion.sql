-- A completion receipt can only return the original session and device proof.
-- Session deletion also deletes its receipt, including during ordinary expiry cleanup.
CREATE TABLE browser_mfa_completions (
    source_hash text NOT NULL CHECK (length(source_hash) = 64),
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    session_id uuid NOT NULL UNIQUE REFERENCES web_sessions(session_id) ON DELETE CASCADE,
    session_hash bytea NOT NULL CHECK (octet_length(session_hash) = 32),
    last_seen_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL,
    sealed bytea NOT NULL,
    PRIMARY KEY (source_hash, account_id)
);
CREATE INDEX browser_mfa_completions_account_idx ON browser_mfa_completions(account_id);
