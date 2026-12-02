-- Keep receipt and restore admission on one side of the backfill.
SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE;
LOCK TABLE support_enforcement_commands IN EXCLUSIVE MODE;
LOCK TABLE support_enforcement_results, support_enforcement_replacement_results IN SHARE ROW EXCLUSIVE MODE;

ALTER TABLE support_enforcement_result_candidates
    DROP CONSTRAINT support_enforcement_result_candidates_pkey,
    ADD PRIMARY KEY (operation_id, result_epoch);

-- A timely result resolves its window. A late result leaves the alarm due,
-- even if the worker has yet to run. Later receipts cannot change that outcome.
CREATE OR REPLACE FUNCTION support_enforcement_track_result() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    epoch bigint := 0;
BEGIN
    IF TG_TABLE_NAME = 'support_enforcement_replacement_results' THEN
        epoch := NEW.result_epoch;
    END IF;
    DELETE FROM support_enforcement_result_candidates
    WHERE operation_id = NEW.operation_id AND result_epoch = epoch
      AND NEW.received_at < published_at + interval '5 minutes';
    RETURN NEW;
END $$;

CREATE OR REPLACE TRIGGER support_enforcement_track_replacement_result
    AFTER INSERT ON support_enforcement_replacement_results
    FOR EACH ROW EXECUTE FUNCTION support_enforcement_track_result();

CREATE OR REPLACE FUNCTION support_enforcement_track_reopen() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    opened_at timestamptz;
BEGIN
    SELECT notice.received_at INTO STRICT opened_at
    FROM support_enforcement_restore_events event
    JOIN character_restore_notices notice USING (restore_event_id)
    WHERE event.new_generation = NEW.new_generation;

    -- A superseded window can still owe an alarm if its deadline elapsed.
    DELETE FROM support_enforcement_result_candidates
    WHERE operation_id = NEW.operation_id AND result_epoch < NEW.new_generation
      AND opened_at < published_at + interval '5 minutes';
    INSERT INTO support_enforcement_result_candidates (operation_id, published_at, result_epoch)
    VALUES (NEW.operation_id, opened_at, NEW.new_generation);
    RETURN NEW;
END $$;

CREATE OR REPLACE TRIGGER support_enforcement_track_reopen
    AFTER INSERT ON support_enforcement_reopens
    FOR EACH ROW EXECUTE FUNCTION support_enforcement_track_reopen();

-- The previous queue has one row per operation, so a reopened operation may
-- currently appear with the original publication time and epoch zero.
DELETE FROM support_enforcement_result_candidates;

-- Original and replacement receipts are immutable, so the first stored
-- timestamp is authoritative even for a window that is no longer active.
WITH epochs AS (
    SELECT operation_id, 0::bigint AS result_epoch, created_at AS opened_at
    FROM support_enforcement_commands
    UNION ALL
    SELECT reopen.operation_id, reopen.new_generation, notice.received_at
    FROM support_enforcement_reopens reopen
    JOIN support_enforcement_restore_events event USING (new_generation)
    JOIN character_restore_notices notice USING (restore_event_id)
), windows AS (
    SELECT *, lead(opened_at) OVER (PARTITION BY operation_id ORDER BY result_epoch) AS closed_at
    FROM epochs
), first_receipts AS (
    SELECT operation_id, 0::bigint AS result_epoch, min(received_at) AS received_at
    FROM support_enforcement_results GROUP BY operation_id
    UNION ALL
    SELECT operation_id, result_epoch, min(received_at)
    FROM support_enforcement_replacement_results GROUP BY operation_id, result_epoch
), prior_alarms AS (
    SELECT a.target,
           coalesce(a.after->>'result_epoch', epoch.result_epoch::text, '0') AS result_epoch
    FROM audit_log a
    LEFT JOIN LATERAL (
        SELECT result_epoch FROM epochs
        WHERE operation_id::text = a.target AND opened_at <= a.created_at
        ORDER BY result_epoch DESC LIMIT 1
    ) epoch ON a.after->>'result_epoch' IS NULL
    WHERE a.action = 'support.enforcement_result_overdue'
)
INSERT INTO support_enforcement_result_candidates (operation_id, published_at, result_epoch)
SELECT w.operation_id, w.opened_at, w.result_epoch
FROM windows w
LEFT JOIN first_receipts r USING (operation_id, result_epoch)
WHERE (w.closed_at IS NULL OR w.closed_at >= w.opened_at + interval '5 minutes')
  AND (r.received_at IS NULL OR r.received_at >= w.opened_at + interval '5 minutes')
  AND NOT EXISTS (
      SELECT 1 FROM prior_alarms a
      WHERE a.target = w.operation_id::text AND a.result_epoch = w.result_epoch::text
  )
ON CONFLICT (operation_id, result_epoch) DO NOTHING;
