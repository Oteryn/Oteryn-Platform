SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE;

CREATE INDEX character_restore_archived_receipts
    ON character_restore_receipts (operation_id, recovery_generation, id)
    WHERE superseded_at IS NOT NULL;

-- Reopen notices whose current replacement was only contradictory evidence.
-- The receipt-history trigger archives those exact bytes when clearing the command.
WITH conflicts AS MATERIALIZED (
    SELECT c.id AS operation_id, r.id AS receipt_id
    FROM character_commands c
    JOIN character_restore_receipts r ON r.operation_id=c.id AND r.superseded_at IS NULL
    WHERE c.command IN ('RenameCharacter','ScheduleCharacterDeletion','CancelCharacterDeletion')
      AND c.state='TERMINAL' AND r.receipt_json=c.receipt_json
      AND CASE WHEN r.receipt_json IS JSON OBJECT
          THEN r.receipt_json::jsonb->>'result_code'='CHAR_CMD_OPERATION_CONFLICT'
          ELSE false END
      AND EXISTS (SELECT 1 FROM character_restore_reopens x
                  WHERE x.operation_id=c.id AND x.new_receipt_id=r.id)
), reopens AS (
    UPDATE character_restore_reopens x SET new_receipt_id=NULL
    FROM conflicts c
    WHERE x.operation_id=c.operation_id AND x.new_receipt_id=c.receipt_id
    RETURNING x.restore_event_id
), commands AS (
    UPDATE character_commands c SET receipt_json=NULL,state='PENDING',updated_at=clock_timestamp()
    FROM conflicts x WHERE c.id=x.operation_id
)
UPDATE character_restore_notices SET acknowledged_at=NULL
WHERE restore_event_id IN (SELECT restore_event_id FROM reopens);
