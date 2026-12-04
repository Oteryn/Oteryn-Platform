-- Reconcile the indexed pending alarm queue with the active receipt epoch.
-- Use the same order as receipt ingress and restore.
SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE;
LOCK TABLE support_enforcement_commands IN EXCLUSIVE MODE;

CREATE FUNCTION support_enforcement_track_reopen() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO support_enforcement_result_candidates(operation_id, published_at)
    SELECT operation_id, created_at FROM support_enforcement_commands
    WHERE operation_id=NEW.operation_id
    ON CONFLICT (operation_id) DO NOTHING;
    RETURN NEW;
END $$;

CREATE TRIGGER support_enforcement_track_reopen
    AFTER INSERT ON support_enforcement_reopens
    FOR EACH ROW EXECUTE FUNCTION support_enforcement_track_reopen();

CREATE TRIGGER support_enforcement_track_replacement_result
    AFTER INSERT ON support_enforcement_replacement_results
    FOR EACH ROW EXECUTE FUNCTION support_enforcement_track_result();

-- Restore could already have reopened operations whose first receipt retired
-- the original queue entry. Only the latest epoch is eligible for an alarm.
INSERT INTO support_enforcement_result_candidates(operation_id, published_at)
SELECT c.operation_id, c.created_at FROM support_enforcement_commands c
JOIN (SELECT DISTINCT operation_id FROM support_enforcement_reopens) r USING(operation_id)
WHERE NOT EXISTS (
    SELECT 1 FROM support_enforcement_current_results cr WHERE cr.operation_id=c.operation_id
)
ON CONFLICT (operation_id) DO NOTHING;

DELETE FROM support_enforcement_result_candidates p
WHERE EXISTS (
    SELECT 1 FROM support_enforcement_current_results cr WHERE cr.operation_id=p.operation_id
);
