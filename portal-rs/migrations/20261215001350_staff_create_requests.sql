-- A receipt and its create operation commit in the same transaction.
-- Keep receipts independently of mutable, expired or deleted domain records.
CREATE TABLE staff_create_requests (
    operation text NOT NULL CHECK (operation IN ('announcement', 'newsletter', 'incident', 'privileged_grant')),
    actor uuid NOT NULL,
    request_key uuid NOT NULL CHECK (request_key <> '00000000-0000-0000-0000-000000000000'),
    input_hash bytea NOT NULL CHECK (octet_length(input_hash) = 32),
    result_id uuid NOT NULL,
    PRIMARY KEY (operation, actor, request_key)
);
