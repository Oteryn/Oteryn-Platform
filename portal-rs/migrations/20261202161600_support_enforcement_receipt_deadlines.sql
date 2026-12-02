-- Retain the epoch witness while the legacy single-operation queue is active.
-- The receipt-window upgrade switches the key and rebuilds the derived queue.
ALTER TABLE support_enforcement_result_candidates
    ADD COLUMN result_epoch bigint NOT NULL DEFAULT 0 CHECK (result_epoch >= 0);
