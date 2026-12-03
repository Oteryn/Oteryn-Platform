SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE;
LOCK TABLE support_enforcement_commands IN EXCLUSIVE MODE;
LOCK TABLE support_enforcement_results, support_enforcement_replacement_results IN SHARE ROW EXCLUSIVE MODE;

CREATE OR REPLACE FUNCTION support_enforcement_track_result() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    epoch bigint := 0;
    alarm_id uuid;
BEGIN
    IF TG_TABLE_NAME = 'support_enforcement_replacement_results' THEN
        epoch := NEW.result_epoch;
    END IF;
    WITH claimed AS (
        DELETE FROM support_enforcement_result_candidates
        WHERE operation_id = NEW.operation_id AND result_epoch = epoch
        RETURNING operation_id, published_at, result_epoch
    ), alarms AS (
        INSERT INTO audit_log (action, target, before, after, request_id, created_at)
        SELECT 'support.enforcement_result_overdue', operation_id::text, 'null'::jsonb,
               jsonb_build_object('published_at', published_at, 'result_epoch', result_epoch),
               operation_id, NEW.received_at
        FROM claimed
        WHERE NEW.received_at >= published_at + interval '5 minutes'
        RETURNING id
    )
    SELECT id INTO alarm_id FROM alarms;
    IF alarm_id IS NOT NULL THEN
        PERFORM pg_notify('oteryn_operator_alerts', alarm_id::text);
    END IF;
    RETURN NEW;
END $$;
