-- Backfill deadlines for initial character restrictions that still await a
-- terminal receipt. Serialize with command publication and receipt ingestion.
SELECT singleton FROM support_enforcement_counter WHERE singleton FOR UPDATE;

UPDATE support_character_enforcement_decisions d
SET reconcile_at_ms = d.expires_at_ms
FROM support_enforcement_commands c
WHERE c.operation_id = d.operation_id AND c.intent = 'APPLY'
  AND d.reconcile_at_ms IS NULL AND d.expiry_blocked_by IS NULL
  AND NOT EXISTS (
      SELECT 1 FROM support_enforcement_current_results r
      WHERE r.operation_id = c.operation_id AND r.terminal
  )
  AND NOT EXISTS (
      SELECT 1 FROM support_enforcement_commands successor
      WHERE successor.sanction_stream_id = c.sanction_stream_id
        AND successor.position > c.position
  );
