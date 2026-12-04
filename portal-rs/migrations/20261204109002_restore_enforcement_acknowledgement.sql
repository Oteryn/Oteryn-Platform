CREATE VIEW support_enforcement_pending_restore AS
SELECT event.restore_event_id, reopen.operation_id
FROM support_enforcement_restore_events event
JOIN support_enforcement_reopens reopen USING (new_generation)
WHERE NOT EXISTS (
    SELECT FROM support_enforcement_replacement_results r
    WHERE r.operation_id=reopen.operation_id AND r.terminal
      AND r.result_epoch>=reopen.new_generation
);

-- The character-only receipt trigger could acknowledge a multi-participant
-- notice while there was still unresolved enforcement work.
LOCK TABLE character_restore_locks IN EXCLUSIVE MODE;
UPDATE character_restore_notices n SET acknowledged_at=NULL
WHERE n.acknowledged_at IS NOT NULL
  AND EXISTS (SELECT FROM support_enforcement_pending_restore r
              WHERE r.restore_event_id=n.restore_event_id);
