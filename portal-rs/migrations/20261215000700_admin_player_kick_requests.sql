-- Receipts must survive retries, account removal, and unrelated generation advances.
-- Existing audit and stream rows predate request keys and need no backfill.
CREATE TABLE admin_player_kick_requests (
    request_id uuid PRIMARY KEY,
    actor_id uuid NOT NULL,
    target_id uuid NOT NULL,
    reason_digest bytea NOT NULL CHECK (octet_length(reason_digest) = 32),
    native_security_generation bigint NOT NULL CHECK (native_security_generation > 0)
);
