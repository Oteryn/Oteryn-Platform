-- Take the same fences as receipt ingestion before repairing existing timers.
SELECT id FROM character_restore_locks WHERE id = 1 FOR SHARE;
SELECT singleton FROM support_enforcement_counter WHERE singleton FOR UPDATE;

-- A restored operation can lose its confirmation while an earlier restriction survives.
CREATE FUNCTION support_rearm_enforcement_timer(stream uuid) RETURNS void LANGUAGE sql AS $$
    WITH confirmed AS (
        SELECT c.operation_id, c.position, c.decision_revision, r.state
        FROM support_enforcement_commands c
        JOIN support_enforcement_current_results r ON r.operation_id = c.operation_id
        WHERE c.sanction_stream_id = stream
          AND r.terminal AND r.state IN ('APPLIED', 'REPLACED', 'REVOKED', 'EXPIRED')
        ORDER BY c.position DESC
        LIMIT 1
    )
    UPDATE support_character_enforcement_decisions d
    SET reconcile_at_ms = d.expires_at_ms
    FROM confirmed c
    WHERE d.operation_id = c.operation_id AND c.state IN ('APPLIED', 'REPLACED')
      AND d.reconcile_at_ms IS NULL AND d.expiry_blocked_by IS NULL
      AND NOT EXISTS (
          SELECT 1 FROM support_enforcement_commands expiry
          WHERE expiry.sanction_stream_id = stream AND expiry.position > c.position
            AND expiry.decision_revision = c.decision_revision AND expiry.intent = 'EXPIRE'
      );
$$;

CREATE FUNCTION support_rearm_enforcement_timer_on_restore_refusal()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM support_rearm_enforcement_timer(c.sanction_stream_id)
    FROM support_enforcement_commands c
    WHERE c.operation_id = NEW.operation_id;
    RETURN NEW;
END;
$$;

-- This trigger follows support_arm_enforcement_timer, which clears the refused timer.
CREATE TRIGGER support_rearm_enforcement_timer_on_restore_refusal
AFTER INSERT ON support_enforcement_replacement_results
FOR EACH ROW WHEN (NEW.terminal AND NEW.state = 'REJECTED')
EXECUTE FUNCTION support_rearm_enforcement_timer_on_restore_refusal();

-- Repair streams that already received a refusal in their current restore epoch.
SELECT support_rearm_enforcement_timer(refused.sanction_stream_id)
FROM (
    SELECT DISTINCT c.sanction_stream_id
    FROM support_enforcement_commands c
    JOIN support_enforcement_replacement_results r ON r.operation_id = c.operation_id
    WHERE r.terminal AND r.state = 'REJECTED'
      AND r.result_epoch = (
          SELECT max(reopen.new_generation)
          FROM support_enforcement_reopens reopen WHERE reopen.operation_id = r.operation_id
      )
) refused;
