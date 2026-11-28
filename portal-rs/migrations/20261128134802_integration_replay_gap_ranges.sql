-- Queued gaps can be durable while their records still await application.
-- Keep their identities while the producer issues a later, disjoint gap.
DROP INDEX pd_g9_unreconciled_gap;
CREATE UNIQUE INDEX pd_g9_unreconciled_gap
    ON pd_g9_commands(source_authority, account_id, stream_generation, gap_from_revision)
    WHERE gap_from_revision IS NOT NULL AND reconciled_at IS NULL;
