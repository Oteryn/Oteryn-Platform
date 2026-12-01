-- Reconcile only after in-flight notices and their receipts commit. This is
-- the same exclusive fence the notice handler holds when counting participants.
SELECT id FROM character_restore_locks WHERE id = 1 FOR UPDATE;

WITH evidence AS (
    SELECT restore_event_id, new_receipt_id IS NOT NULL AS resolved
    FROM character_restore_reopens
    UNION ALL
    SELECT restore_event_id, resolved_receipt_id IS NOT NULL
    FROM store_reconcile_state
    UNION ALL
    -- As in the Enforcement participant, a terminal result can resolve
    -- reopens from its own epoch and earlier epochs of the same operation.
    SELECT event.restore_event_id, EXISTS (
        SELECT 1 FROM support_enforcement_replacement_results r
        WHERE r.operation_id = reopen.operation_id AND r.terminal
          AND r.result_epoch >= reopen.new_generation
    )
    FROM support_enforcement_restore_events event
    JOIN support_enforcement_reopens reopen USING (new_generation)
), totals AS (
    SELECT restore_event_id, count(*) AS reopened, bool_and(resolved) AS all_resolved
    FROM evidence
    GROUP BY restore_event_id
), completion AS (
    SELECT n.restore_event_id,
           n.reopened_count = coalesce(t.reopened, 0)
               AND coalesce(t.all_resolved, true) AS complete
    FROM character_restore_notices n
    LEFT JOIN totals t USING (restore_event_id)
)
UPDATE character_restore_notices n
SET acknowledged_at = CASE WHEN c.complete THEN clock_timestamp() END
FROM completion c
WHERE n.restore_event_id = c.restore_event_id
  AND (n.acknowledged_at IS NOT NULL) <> c.complete;
