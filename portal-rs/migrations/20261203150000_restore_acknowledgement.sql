-- Receipt ingestion already holds the shared restore fence. Serialize
-- receipts for different operations of the same notice before counting them.
CREATE FUNCTION acknowledge_character_and_store_restore(events uuid[]) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM restore_event_id FROM character_restore_notices
    WHERE restore_event_id=ANY(events) AND acknowledged_at IS NULL
    ORDER BY restore_event_id FOR NO KEY UPDATE;

    -- When the notice has other participants, the notice handler verifies
    -- their evidence under the exclusive fence before acknowledging.
    UPDATE character_restore_notices n SET acknowledged_at=clock_timestamp()
    WHERE n.restore_event_id=ANY(events) AND n.acknowledged_at IS NULL
      AND n.reopened_count =
          (SELECT count(*) FROM character_restore_reopens r
           WHERE r.restore_event_id=n.restore_event_id AND r.new_receipt_id IS NOT NULL)
        + (SELECT count(*) FROM store_reconcile_state r
           WHERE r.restore_event_id=n.restore_event_id AND r.resolved_receipt_id IS NOT NULL)
      AND NOT EXISTS (SELECT 1 FROM character_restore_reopens r
                      WHERE r.restore_event_id=n.restore_event_id AND r.new_receipt_id IS NULL)
      AND NOT EXISTS (SELECT 1 FROM store_reconcile_state r
                      WHERE r.restore_event_id=n.restore_event_id AND r.resolved_receipt_id IS NULL);
END;
$$;

CREATE OR REPLACE FUNCTION character_restore_acknowledge_resolved() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM acknowledge_character_and_store_restore(ARRAY(
        SELECT DISTINCT restore_event_id FROM resolved WHERE new_receipt_id IS NOT NULL
    ));
    RETURN NULL;
END;
$$;

CREATE FUNCTION store_restore_acknowledge_resolved() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM acknowledge_character_and_store_restore(ARRAY(
        SELECT DISTINCT restore_event_id FROM resolved WHERE resolved_receipt_id IS NOT NULL
    ));
    RETURN NULL;
END;
$$;

CREATE TRIGGER store_restore_acknowledge_resolved AFTER UPDATE ON store_reconcile_state
REFERENCING NEW TABLE AS resolved FOR EACH STATEMENT
EXECUTE FUNCTION store_restore_acknowledge_resolved();

-- The old character-only trigger and repair could have marked these notices
-- acknowledged while a Store participant still needed replacement evidence.
UPDATE character_restore_notices n SET acknowledged_at=NULL
WHERE n.acknowledged_at IS NOT NULL
  AND EXISTS (SELECT 1 FROM store_reconcile_state r
              WHERE r.restore_event_id=n.restore_event_id AND r.resolved_receipt_id IS NULL);
