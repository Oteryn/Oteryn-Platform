-- A consumed link can reissue the same anonymous cookie to its original
-- browser for a short period. Neither browser cookie is stored here.
CREATE TABLE web_verification_session_retries (
    predecessor_hash bytea PRIMARY KEY CHECK (octet_length(predecessor_hash) = 32),
    predecessor_csrf text NOT NULL CHECK (length(predecessor_csrf) = 64),
    token_hash bytea NOT NULL UNIQUE REFERENCES account_email_tokens(token_hash) ON DELETE CASCADE,
    successor_id uuid NOT NULL UNIQUE REFERENCES web_sessions(session_id) ON DELETE CASCADE,
    nonce text NOT NULL CHECK (length(nonce) = 64),
    expires_at timestamptz NOT NULL
);
