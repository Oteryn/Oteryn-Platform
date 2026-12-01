SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE;

-- Trace backwards from outstanding service reopens. A historical conflict that
-- answered an older notice and was then superseded is still missing a decision.
-- Follow only archived conflict answers so earlier authoritative reopens stay closed.
WITH RECURSIVE reopen_chain AS (
    SELECT x.restore_event_id, x.operation_id, x.superseded_receipt_id, x.new_receipt_id
    FROM character_restore_reopens x
    JOIN character_commands c ON c.id=x.operation_id
    WHERE x.new_receipt_id IS NULL AND c.state='PENDING' AND c.receipt_json IS NULL
      AND c.command IN ('RenameCharacter','ScheduleCharacterDeletion','CancelCharacterDeletion')
    UNION
    SELECT x.restore_event_id, x.operation_id, x.superseded_receipt_id, x.new_receipt_id
    FROM reopen_chain pending
    JOIN character_restore_receipts r
      ON r.id=pending.superseded_receipt_id AND r.operation_id=pending.operation_id
    JOIN character_restore_reopens x
      ON x.operation_id=r.operation_id AND x.new_receipt_id=r.id AND x.superseded_receipt_id<r.id
    WHERE r.superseded_at IS NOT NULL
      AND CASE WHEN pg_input_is_valid(r.receipt_json, 'jsonb')
          THEN r.receipt_json::jsonb->>'result_code'='CHAR_CMD_OPERATION_CONFLICT'
          ELSE false END
), anchors AS (
    -- Outstanding reopens must share one origin for the next restore to carry
    -- them forward. The receipt table keeps every archived conflict intact.
    SELECT operation_id, min(superseded_receipt_id) AS receipt_id
    FROM reopen_chain
    GROUP BY operation_id
    HAVING count(new_receipt_id)>0
), repaired AS (
    UPDATE character_restore_reopens x
    SET new_receipt_id=NULL, superseded_receipt_id=a.receipt_id
    FROM reopen_chain chain JOIN anchors a USING (operation_id)
    WHERE x.restore_event_id=chain.restore_event_id AND x.operation_id=chain.operation_id
      AND (x.new_receipt_id IS NOT NULL OR x.superseded_receipt_id<>a.receipt_id)
    RETURNING x.restore_event_id
)
UPDATE character_restore_notices n SET acknowledged_at=NULL
WHERE n.acknowledged_at IS NOT NULL
  AND n.restore_event_id IN (SELECT restore_event_id FROM repaired);
