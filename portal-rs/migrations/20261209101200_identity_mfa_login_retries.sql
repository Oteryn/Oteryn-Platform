-- The previous anonymous cookie can only resolve the original MFA login POST, and only
-- before the new cookie is observed. The original factor is still required.
CREATE TABLE mfa_login_retries (
    previous_hash bytea PRIMARY KEY CHECK (octet_length(previous_hash) = 32),
    purpose text NOT NULL CHECK (purpose IN ('challenge','trusted')),
    previous_csrf text NOT NULL CHECK (length(previous_csrf) = 64),
    session_id uuid NOT NULL REFERENCES web_sessions(session_id) ON DELETE CASCADE,
    login_seen_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL,
    sealed_response bytea NOT NULL
);
CREATE INDEX mfa_login_retries_expiry ON mfa_login_retries (expires_at);
CREATE INDEX mfa_login_retries_session ON mfa_login_retries (session_id);
