-- Serialize with A3, restore and the alarm worker during the backfill.
SELECT id FROM character_restore_locks WHERE id = 1 FOR UPDATE;

CREATE OR REPLACE FUNCTION support_enforcement_track_result() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM support_enforcement_result_candidates
    WHERE operation_id = NEW.operation_id
      AND NEW.received_at <= published_at + interval '5 minutes';
    RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION support_enforcement_track_replacement_result() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM support_enforcement_result_candidates
    WHERE operation_id = NEW.operation_id
      AND NEW.received_at <= published_at + interval '5 minutes'
      AND NEW.result_epoch = (
          SELECT max(new_generation) FROM support_enforcement_reopens
          WHERE operation_id = NEW.operation_id
      );
    RETURN NEW;
END $$;

-- Recover candidates erased by a late first receipt, including superseded
-- history. Legacy alarms do not identify the result epoch, so only recover
-- operations without an existing E7 alarm. Keep any currently queued reopen.
WITH first_receipts AS (
    SELECT operation_id, min(received_at) AS received_at
    FROM support_enforcement_results GROUP BY operation_id
    UNION ALL
    SELECT operation_id, min(received_at) AS received_at
    FROM support_enforcement_replacement_results GROUP BY operation_id, result_epoch
)
INSERT INTO support_enforcement_result_candidates (operation_id, published_at)
SELECT DISTINCT command.operation_id, command.created_at
FROM first_receipts receipt
JOIN support_enforcement_commands command USING (operation_id)
WHERE receipt.received_at > command.created_at + interval '5 minutes'
  AND NOT EXISTS (
      SELECT 1 FROM audit_log
      WHERE action = 'support.enforcement_result_overdue' AND target = command.operation_id::text
  )
ON CONFLICT (operation_id) DO NOTHING;
