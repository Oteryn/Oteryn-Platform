-- Serialize candidate cleanup with restore and receipt admission.
SELECT id FROM character_restore_locks WHERE id = 1 FOR UPDATE;

-- Only a receipt in the active epoch can retire a reopened candidate.
CREATE OR REPLACE FUNCTION support_enforcement_track_result() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM support_enforcement_current_results WHERE operation_id = NEW.operation_id
    ) THEN
        DELETE FROM support_enforcement_result_candidates WHERE operation_id = NEW.operation_id;
    END IF;
    RETURN NEW;
END $$;
DELETE FROM support_enforcement_result_candidates candidate
WHERE EXISTS (
    SELECT 1 FROM support_enforcement_current_results result
    WHERE result.operation_id = candidate.operation_id
);
