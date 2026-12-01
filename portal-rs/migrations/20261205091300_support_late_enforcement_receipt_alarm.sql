-- A3 already holds the shared restore fence and the command row lock, in
-- the same order as the overdue scan. Whichever path retires the candidate
-- first owns the deadline check for this result epoch.
CREATE OR REPLACE FUNCTION support_enforcement_track_result() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    alarm_id uuid;
BEGIN
    WITH retired AS (
        DELETE FROM support_enforcement_result_candidates c
        WHERE c.operation_id = NEW.operation_id
          AND EXISTS (SELECT FROM support_enforcement_current_results r
                      WHERE r.operation_id = c.operation_id)
        RETURNING c.operation_id, c.published_at
    ), alarm AS (
        INSERT INTO audit_log (action, target, before, after, request_id, created_at)
        SELECT 'support.enforcement_result_overdue', c.operation_id::text, 'null'::jsonb,
               jsonb_build_object('published_at', c.published_at, 'result_epoch', epoch.value),
               c.operation_id, NEW.received_at
        FROM retired c
        CROSS JOIN LATERAL (
            SELECT coalesce(max(new_generation), 0) AS value
            FROM support_enforcement_reopens WHERE operation_id = c.operation_id
        ) epoch
        WHERE c.published_at <= NEW.received_at - interval '5 minutes'
          AND NOT EXISTS (
              SELECT FROM audit_log a WHERE a.target = c.operation_id::text
                AND a.action = 'support.enforcement_result_overdue'
                AND coalesce(a.after->>'result_epoch', '0') = epoch.value::text
          )
        RETURNING id
    )
    SELECT id INTO alarm_id FROM alarm;

    IF alarm_id IS NOT NULL THEN
        PERFORM pg_notify('oteryn_operator_alerts', alarm_id::text);
    END IF;
    RETURN NEW;
END $$;
