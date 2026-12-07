CREATE TABLE admin_control_recovery_authorizations (
    id uuid PRIMARY KEY,
    admin_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    request_id uuid NOT NULL REFERENCES admin_control_requests(request_id) ON DELETE CASCADE,
    dispatch_digest text NOT NULL CHECK (dispatch_digest ~ '^[A-Za-z0-9_-]{42}[AEIMQUYcgkosw048]$'),
    capability text NOT NULL,
    created_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL CHECK (expires_at > created_at AND expires_at <= created_at + interval '300 seconds'),
    consumed_at timestamptz CHECK (consumed_at >= created_at AND consumed_at < expires_at),
    session_id uuid NOT NULL REFERENCES web_sessions(session_id) ON DELETE CASCADE
);

CREATE INDEX admin_control_recovery_target_idx
    ON admin_control_recovery_authorizations (request_id, dispatch_digest, capability)
    WHERE consumed_at IS NULL;
CREATE INDEX admin_control_recovery_session_idx
    ON admin_control_recovery_authorizations (session_id);
CREATE INDEX admin_control_recovery_expiry_idx
    ON admin_control_recovery_authorizations (expires_at);
