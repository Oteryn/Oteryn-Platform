-- Keep the claim number usable as a fence on both sides of a worker rollback.
-- Invitation mail can credit claims that did not reach delivery.
ALTER TABLE outbox
    ADD COLUMN mail_attempts_credited integer NOT NULL DEFAULT 0
        CHECK (mail_attempts_credited BETWEEN 0 AND attempts),
    ADD COLUMN mail_delivery_attempt integer,
    ADD COLUMN mail_wake_attempt integer;

-- A missing delivery witness on a legacy terminal row is handled at runtime,
-- after matching the live invitation and verifying its issuance credential.
