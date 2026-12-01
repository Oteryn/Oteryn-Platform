-- The restore notice uses uint64. Enforcement A3 receipts and reopens still
-- use signed bigint epochs. Reinstall their foreign key after widening
-- the notice columns.
DROP VIEW support_enforcement_result_history;

ALTER TABLE support_enforcement_reopens
    DROP CONSTRAINT support_enforcement_reopens_new_generation_fkey;

ALTER TABLE support_enforcement_restore_events
    ALTER COLUMN restored_generation TYPE numeric,
    ALTER COLUMN new_generation TYPE numeric,
    ADD CHECK (restored_generation = trunc(restored_generation)),
    ADD CHECK (new_generation = trunc(new_generation) AND new_generation <= 18446744073709551615);

ALTER TABLE support_enforcement_reopens
    ADD FOREIGN KEY (new_generation) REFERENCES support_enforcement_restore_events(new_generation);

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
