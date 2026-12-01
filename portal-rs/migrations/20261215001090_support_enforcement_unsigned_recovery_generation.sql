-- Widen generation metadata to match Game's unsigned restore fence. Receipt
-- bytes, keys, history, and restore attribution survive the widening.
SELECT id FROM character_restore_locks WHERE id = 1 FOR UPDATE;

DROP VIEW support_enforcement_result_history;
DROP VIEW support_enforcement_current_results;

ALTER TABLE support_enforcement_restore_events
    ALTER COLUMN restored_generation TYPE numeric(20,0),
    ALTER COLUMN new_generation TYPE numeric(20,0),
    ADD CHECK (new_generation <= 18446744073709551615);
ALTER TABLE support_enforcement_reopens
    ALTER COLUMN new_generation TYPE numeric(20,0);

CREATE FUNCTION support_enforcement_unsigned_generation(raw bytea) RETURNS numeric
LANGUAGE sql IMMUTABLE STRICT AS $$
    SELECT (convert_from(raw, 'UTF8')::jsonb ->> 'recovery_generation')::numeric
$$;

ALTER TABLE support_enforcement_results
    ALTER COLUMN recovery_generation TYPE numeric(20,0);
ALTER TABLE support_enforcement_results
    ALTER COLUMN recovery_generation SET EXPRESSION AS (support_enforcement_unsigned_generation(result)),
    ADD CHECK (recovery_generation <= 18446744073709551615);

ALTER TABLE support_enforcement_replacement_results
    ALTER COLUMN recovery_generation TYPE numeric(20,0),
    ALTER COLUMN result_epoch TYPE numeric(20,0);
ALTER TABLE support_enforcement_replacement_results
    ALTER COLUMN recovery_generation SET EXPRESSION AS (support_enforcement_unsigned_generation(result)),
    ADD CHECK (recovery_generation <= 18446744073709551615);

-- Preserve the contract's active epochs and the staff restore's attribution
-- for original and replacement receipts.
CREATE VIEW support_enforcement_current_results AS
SELECT r.operation_id, r.receipt_revision, r.state, r.terminal, r.result, r.result_digest,
       r.recovery_generation
FROM support_enforcement_results r
WHERE r.superseded_by_restore_event_id IS NULL
  AND NOT EXISTS (
      SELECT 1 FROM support_enforcement_reopens reopen WHERE reopen.operation_id = r.operation_id
  )
UNION ALL
SELECT r.operation_id, r.receipt_revision, r.state, r.terminal, r.result, r.result_digest,
       r.recovery_generation
FROM support_enforcement_replacement_results r
WHERE r.result_epoch = (
    SELECT max(reopen.new_generation)
    FROM support_enforcement_reopens reopen
    WHERE reopen.operation_id = r.operation_id
);

CREATE VIEW support_enforcement_result_history AS
SELECT r.operation_id, r.receipt_revision, r.recovery_generation, r.result, r.result_digest,
       coalesce(r.superseded_by_restore_event_id, lost.restore_event_id) AS superseded_by_restore_event_id
FROM support_enforcement_results r
LEFT JOIN LATERAL (
    SELECT e.restore_event_id
    FROM support_enforcement_reopens o
    JOIN support_enforcement_restore_events e USING (new_generation)
    WHERE o.operation_id = r.operation_id
    ORDER BY o.new_generation LIMIT 1
) lost ON true
UNION ALL
SELECT r.operation_id, r.receipt_revision, r.recovery_generation, r.result, r.result_digest,
       lost.restore_event_id
FROM support_enforcement_replacement_results r
LEFT JOIN LATERAL (
    SELECT e.restore_event_id
    FROM support_enforcement_reopens o
    JOIN support_enforcement_restore_events e USING (new_generation)
    WHERE o.operation_id = r.operation_id AND o.new_generation > r.result_epoch
    ORDER BY o.new_generation LIMIT 1
) lost ON true;
