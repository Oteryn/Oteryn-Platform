-- Allow staff to grant three more attempts without recycling the worker's
-- lease generation. Existing rows and the limit on fresh jobs remain valid.
ALTER TABLE outbox
    DROP CONSTRAINT outbox_max_attempts_check,
    ADD CONSTRAINT outbox_max_attempts_check CHECK (
        max_attempts >= 1 AND (
            max_attempts <= 100
            OR (kind = 'wallet.top_up' AND max_attempts <= attempts::bigint + 3)
        )
    );
