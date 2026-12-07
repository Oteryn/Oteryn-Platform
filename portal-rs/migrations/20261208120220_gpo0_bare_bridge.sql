CREATE TABLE admin_control_legacy_mappings (
    environment text NOT NULL,
    dispatch_ref bigint NOT NULL,
    original_request_id uuid NOT NULL REFERENCES admin_control_requests(request_id),
    delivered_event_id uuid NOT NULL REFERENCES audit_log(id),
    signing_event_id uuid REFERENCES audit_log(id),
    evidence bytea NOT NULL,
    receipt bytea NOT NULL CHECK (octet_length(receipt) BETWEEN 1 AND 524288),
    receipt_sha256 text NOT NULL,
    recorded_at timestamptz NOT NULL,
    PRIMARY KEY (environment, dispatch_ref),
    UNIQUE (environment, original_request_id),
    UNIQUE (environment, delivered_event_id),
    FOREIGN KEY (environment, dispatch_ref)
        REFERENCES admin_control_deliveries(environment, dispatch_ref)
);

CREATE TABLE admin_control_ingress_continuations (
    environment text NOT NULL,
    dispatch_ref bigint NOT NULL,
    publisher text NOT NULL,
    owner_epoch bigint NOT NULL CHECK (owner_epoch BETWEEN 1 AND 9007199254740991),
    statement bytea NOT NULL,
    recorded_at timestamptz NOT NULL,
    PRIMARY KEY (environment, dispatch_ref, owner_epoch),
    FOREIGN KEY (environment, dispatch_ref)
        REFERENCES admin_control_deliveries(environment, dispatch_ref)
);
