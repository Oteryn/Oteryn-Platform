CREATE TABLE admin_control_replay_evidence (
    environment text NOT NULL REFERENCES admin_control_admission(environment),
    history_ref text NOT NULL CHECK (history_ref ~ '^[A-Za-z0-9_-]{42}[AEIMQUYcgkosw048]$'),
    original_request_id uuid NOT NULL REFERENCES admin_control_requests(request_id),
    receipt_sha256 text NOT NULL CHECK (receipt_sha256 ~ '^[A-Za-z0-9_-]{42}[AEIMQUYcgkosw048]$'),
    evidence bytea NOT NULL CHECK (octet_length(evidence) BETWEEN 1 AND 16384),
    receipt bytea NOT NULL CHECK (octet_length(receipt) BETWEEN 1 AND 524288),
    recorded_at timestamptz NOT NULL,
    PRIMARY KEY (environment, history_ref)
);

CREATE TABLE admin_control_replay_grants (
    environment text NOT NULL,
    dispatch_ref bigint NOT NULL,
    history_ref text NOT NULL,
    principal uuid NOT NULL,
    session_hash bytea NOT NULL CHECK (octet_length(session_hash) = 32),
    mfa_hash bytea NOT NULL CHECK (octet_length(mfa_hash) = 32),
    issued_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL,
    revoked_at timestamptz,
    item bytea NOT NULL CHECK (octet_length(item) BETWEEN 1 AND 1048576),
    PRIMARY KEY (environment, dispatch_ref),
    FOREIGN KEY (environment, dispatch_ref) REFERENCES admin_control_deliveries(environment, dispatch_ref),
    FOREIGN KEY (environment, history_ref) REFERENCES admin_control_replay_evidence(environment, history_ref),
    CHECK (expires_at > issued_at AND expires_at <= issued_at + interval '300 seconds')
);

CREATE INDEX admin_control_replay_pending
    ON admin_control_deliveries (environment, agent_id, owner_epoch, dispatch_ref)
    WHERE mode = 'replay_only' AND outcome IS NULL;
