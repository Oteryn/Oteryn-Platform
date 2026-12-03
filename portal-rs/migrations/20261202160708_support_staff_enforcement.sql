ALTER TABLE support_enforcement_decisions
    ADD COLUMN moderator_notes text CHECK (char_length(moderator_notes) <= 8000);

CREATE TABLE support_staff_enforcement_requests (
    request_id uuid PRIMARY KEY,
    payload_digest bytea NOT NULL CHECK (octet_length(payload_digest) = 32)
);
