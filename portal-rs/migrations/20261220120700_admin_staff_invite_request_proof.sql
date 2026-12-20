ALTER TABLE staff_invites ADD COLUMN request_proof bytea
    CHECK (request_proof IS NULL OR (request_key IS NOT NULL AND octet_length(request_proof) = 32));
