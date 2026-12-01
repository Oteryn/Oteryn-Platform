-- Order with restore and A3 before backfilling existing reopens.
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

CREATE FUNCTION support_enforcement_track_replacement_result() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM support_enforcement_result_candidates
    WHERE operation_id = NEW.operation_id
      AND NEW.result_epoch = (
          SELECT max(new_generation) FROM support_enforcement_reopens
          WHERE operation_id = NEW.operation_id
      );
    RETURN NEW;
END $$;

CREATE TRIGGER support_enforcement_track_replacement_result
    AFTER INSERT ON support_enforcement_replacement_results
    FOR EACH ROW EXECUTE FUNCTION support_enforcement_track_replacement_result();

INSERT INTO support_enforcement_result_candidates (operation_id, published_at)
SELECT command.operation_id, command.created_at
FROM (SELECT DISTINCT operation_id FROM support_enforcement_reopens) reopened
JOIN support_enforcement_commands command USING (operation_id)
WHERE NOT EXISTS (
    SELECT 1 FROM support_enforcement_current_results result
    WHERE result.operation_id = command.operation_id
)
ON CONFLICT (operation_id) DO NOTHING;
