-- The trusted bridge stores verified evidence here, independently of agent POSTs.
CREATE TABLE admin_control_bare_receipts (
    environment text NOT NULL,
    dispatch_ref bigint NOT NULL,
    receipt bytea NOT NULL CHECK (octet_length(receipt) BETWEEN 1 AND 524288),
    receipt_sha256 text NOT NULL CHECK (receipt_sha256 ~ '^[A-Za-z0-9_-]{42}[AEIMQUYcgkosw048]$'),
    -- For a node receipt, the verified bridge projects the receipt-bound fields
    -- using the original operation/version. Agent results bind the whole envelope.
    node_result jsonb CHECK (jsonb_typeof(node_result) = 'object'),
    PRIMARY KEY (environment, dispatch_ref),
    FOREIGN KEY (environment, dispatch_ref)
        REFERENCES admin_control_deliveries(environment, dispatch_ref)
);
