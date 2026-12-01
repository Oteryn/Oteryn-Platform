-- Serialize trigger installation and backfill with restore and receipt admission.
SELECT id FROM character_restore_locks WHERE id = 1 FOR UPDATE;

CREATE FUNCTION support_enforcement_track_reopen() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO support_enforcement_result_candidates (operation_id, published_at)
    SELECT operation_id, created_at FROM support_enforcement_commands
    WHERE operation_id = NEW.operation_id
    ON CONFLICT (operation_id) DO NOTHING;
    RETURN NEW;
END $$;
CREATE TRIGGER support_enforcement_track_reopen
    AFTER INSERT ON support_enforcement_reopens
    FOR EACH ROW EXECUTE FUNCTION support_enforcement_track_reopen();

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
CREATE TRIGGER support_enforcement_track_result
    AFTER INSERT ON support_enforcement_replacement_results
    FOR EACH ROW EXECUTE FUNCTION support_enforcement_track_result();

DELETE FROM support_enforcement_result_candidates candidate
WHERE EXISTS (
    SELECT 1 FROM support_enforcement_current_results result
    WHERE result.operation_id = candidate.operation_id
);

INSERT INTO support_enforcement_result_candidates (operation_id, published_at)
SELECT command.operation_id, command.created_at
FROM support_enforcement_commands command
JOIN (SELECT DISTINCT operation_id FROM support_enforcement_reopens) reopened USING (operation_id)
WHERE NOT EXISTS (
    SELECT 1 FROM support_enforcement_current_results result
    WHERE result.operation_id = command.operation_id
)
ON CONFLICT (operation_id) DO NOTHING;
