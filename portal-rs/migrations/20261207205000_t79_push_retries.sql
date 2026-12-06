-- Bazaar delivery uses the exact preference revision that the scheduler read.
-- Legacy Journal work keeps its existing subscription and timestamp fences.
-- Existing claimed rows remain terminal. Only confirmed retryable responses
-- reopen a claim, under its current attempt number.
ALTER TABLE pd_journal_push_queue
    ADD COLUMN attempts integer NOT NULL DEFAULT 0 CHECK (attempts BETWEEN 0 AND 5),
    ADD COLUMN retry_at timestamptz NOT NULL DEFAULT '-infinity',
    ADD COLUMN consent_revision uuid;
