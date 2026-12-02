CREATE TABLE staff_create_receipts (
    operation text NOT NULL,
    actor uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    request_key uuid NOT NULL,
    input_sha256 bytea NOT NULL CHECK (octet_length(input_sha256) = 32),
    result_id uuid NOT NULL,
    PRIMARY KEY (operation, actor, request_key)
);
