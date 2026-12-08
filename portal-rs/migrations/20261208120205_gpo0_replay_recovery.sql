-- Keep the immutable frame binding even when the publisher's authority expires.
CREATE TABLE admin_control_publisher_grants (
    environment text NOT NULL,
    dispatch_ref bigint NOT NULL,
    disposition_id uuid NOT NULL,
    body_sha256 text NOT NULL CHECK (body_sha256 ~ '^[A-Za-z0-9_-]{42}[AEIMQUYcgkosw048]$'),
    statement_hash text NOT NULL CHECK (statement_hash ~ '^[A-Za-z0-9_-]{42}[AEIMQUYcgkosw048]$'),
    agent_id text NOT NULL CHECK (agent_id ~ '^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$'),
    publishing_epoch bigint NOT NULL CHECK (publishing_epoch BETWEEN 1 AND 9007199254740991),
    issued_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL,
    authorization_id uuid,
    signer_key_id text NOT NULL,
    attested_at timestamptz NOT NULL,
    PRIMARY KEY (environment, dispatch_ref),
    FOREIGN KEY (environment, dispatch_ref) REFERENCES admin_control_deliveries(environment, dispatch_ref),
    CHECK (expires_at > issued_at AND expires_at <= issued_at + interval '300 seconds')
);

CREATE TABLE admin_control_install_confirmations (
    environment text NOT NULL REFERENCES admin_control_admission(environment),
    admission_generation bigint NOT NULL CHECK (admission_generation BETWEEN 1 AND 9007199254740991),
    statement_hash text NOT NULL CHECK (statement_hash ~ '^[A-Za-z0-9_-]{42}[AEIMQUYcgkosw048]$'),
    recorded_at timestamptz NOT NULL,
    PRIMARY KEY (environment, admission_generation)
);
