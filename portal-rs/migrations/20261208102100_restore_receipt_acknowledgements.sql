-- Keep the Character and Store trigger entry point. All three receipt
-- writers take the shared restore fence before changing their ledgers.
SELECT id FROM character_restore_locks WHERE id = 1 FOR UPDATE;

CREATE OR REPLACE FUNCTION acknowledge_character_and_store_restore(events uuid[]) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    -- Wait for concurrent receipts to the same notice, then read the
    -- ledgers in a separate statement with a fresh snapshot.
    PERFORM restore_event_id FROM character_restore_notices
    WHERE restore_event_id = ANY(events) AND acknowledged_at IS NULL
    ORDER BY restore_event_id FOR NO KEY UPDATE;

    UPDATE character_restore_notices n SET acknowledged_at = clock_timestamp()
    WHERE n.restore_event_id = ANY(events) AND n.acknowledged_at IS NULL
      AND EXISTS (
          SELECT 1 FROM (
              SELECT r.new_receipt_id IS NOT NULL AS resolved
              FROM character_restore_reopens r WHERE r.restore_event_id = n.restore_event_id
              UNION ALL
              SELECT r.resolved_receipt_id IS NOT NULL
              FROM store_reconcile_state r WHERE r.restore_event_id = n.restore_event_id
              UNION ALL
              SELECT EXISTS (
                  SELECT 1 FROM support_enforcement_replacement_results r
                  WHERE r.operation_id = reopen.operation_id AND r.terminal
                    AND r.result_epoch >= reopen.new_generation
              )
              FROM support_enforcement_restore_events e
              JOIN support_enforcement_reopens reopen USING (new_generation)
              WHERE e.restore_event_id = n.restore_event_id
          ) evidence
          HAVING count(*) = n.reopened_count AND count(*) FILTER (WHERE NOT resolved) = 0
      );
END;
$$;

CREATE FUNCTION enforcement_restore_acknowledge_resolved() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    -- One terminal replacement can answer the same operation in older notices.
    PERFORM acknowledge_character_and_store_restore(ARRAY(
        SELECT DISTINCT e.restore_event_id
        FROM received r
        JOIN support_enforcement_reopens reopen
          ON reopen.operation_id = r.operation_id AND reopen.new_generation <= r.result_epoch
        JOIN support_enforcement_restore_events e USING (new_generation)
        WHERE r.terminal
    ));
    RETURN NULL;
END;
$$;

CREATE TRIGGER enforcement_restore_acknowledge_resolved AFTER INSERT ON support_enforcement_replacement_results
REFERENCING NEW TABLE AS received FOR EACH STATEMENT
EXECUTE FUNCTION enforcement_restore_acknowledge_resolved();

-- Recover notices whose final receipts were committed before this trigger
-- existed. Keep completed timestamps and leave incomplete notices fenced.
SELECT acknowledge_character_and_store_restore(ARRAY(
    SELECT restore_event_id FROM character_restore_notices WHERE acknowledged_at IS NULL
));
