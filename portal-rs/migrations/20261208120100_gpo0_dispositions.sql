CREATE TABLE admin_control_dispositions (
    disposition_id uuid PRIMARY KEY CHECK (disposition_id::text ~ '-7[0-9a-f]{3}-[89ab]'),
    environment text NOT NULL,
    dispatch_ref bigint NOT NULL,
    frame bytea NOT NULL CHECK (octet_length(frame) BETWEEN 1 AND 1048576),
    publication_proof bytea NOT NULL CHECK (octet_length(publication_proof) BETWEEN 1 AND 1536),
    accepted_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    UNIQUE (environment, dispatch_ref),
    FOREIGN KEY (environment, dispatch_ref)
        REFERENCES admin_control_deliveries(environment, dispatch_ref)
);
