-- One predicate for receipt reconciliation, notice replay and historical repair.
CREATE VIEW support_enforcement_outstanding_restore_operations AS
SELECT event.restore_event_id, reopen.operation_id
FROM support_enforcement_restore_events event
JOIN support_enforcement_reopens reopen USING (new_generation)
WHERE NOT EXISTS (
    SELECT 1 FROM support_enforcement_replacement_results r
    WHERE r.operation_id=reopen.operation_id AND r.terminal
      AND r.result_epoch >= reopen.new_generation
);

-- The original character-receipt trigger could acknowledge a mixed notice
-- before the enforcement participant had received terminal replacements.
UPDATE character_restore_notices n SET acknowledged_at=NULL
WHERE n.acknowledged_at IS NOT NULL
  AND EXISTS (SELECT 1 FROM support_enforcement_outstanding_restore_operations pending
              WHERE pending.restore_event_id=n.restore_event_id);
