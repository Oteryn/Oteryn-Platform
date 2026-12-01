-- A fresh install can inherit the original-history marker through CREATE
-- TABLE LIKE. Replacement receipts derive their marker from later reopens.
ALTER TABLE support_enforcement_replacement_results
    DROP COLUMN IF EXISTS superseded_by_restore_event_id;

-- Preserve the contract's active epochs and the staff restore's attribution
-- for original and replacement receipts.
CREATE OR REPLACE VIEW support_enforcement_current_results AS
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
