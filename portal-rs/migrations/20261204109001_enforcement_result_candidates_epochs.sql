-- Result ingestion takes the shared restore fence and the command row lock.
-- Drain restore notices, command publishers and receipts before rebuilding.
LOCK TABLE character_restore_locks IN EXCLUSIVE MODE;
LOCK TABLE support_enforcement_commands IN EXCLUSIVE MODE;
LOCK TABLE support_enforcement_results, support_enforcement_replacement_results
    IN SHARE ROW EXCLUSIVE MODE;

CREATE INDEX support_enforcement_overdue_audit
    ON audit_log (target, (coalesce(after->>'result_epoch', '0')))
    WHERE action='support.enforcement_result_overdue';

DELETE FROM support_enforcement_result_candidates;
INSERT INTO support_enforcement_result_candidates (operation_id, published_at)
SELECT c.operation_id, c.created_at
FROM support_enforcement_commands c
CROSS JOIN LATERAL (
    SELECT coalesce(max(new_generation), 0) AS value
    FROM support_enforcement_reopens WHERE operation_id=c.operation_id
) epoch
WHERE NOT EXISTS (
    SELECT FROM support_enforcement_current_results r WHERE r.operation_id=c.operation_id
) AND NOT EXISTS (
    SELECT FROM audit_log a WHERE a.target=c.operation_id::text
      AND a.action='support.enforcement_result_overdue'
      AND coalesce(a.after->>'result_epoch', '0')=epoch.value::text
);

CREATE FUNCTION support_enforcement_track_reopen() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO support_enforcement_result_candidates (operation_id, published_at)
    SELECT operation_id, created_at FROM support_enforcement_commands
    WHERE operation_id=NEW.operation_id
    ON CONFLICT (operation_id) DO NOTHING;
    RETURN NEW;
END $$;

CREATE TRIGGER support_enforcement_track_reopen
    AFTER INSERT ON support_enforcement_reopens
    FOR EACH ROW EXECUTE FUNCTION support_enforcement_track_reopen();

CREATE OR REPLACE FUNCTION support_enforcement_track_result() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM support_enforcement_result_candidates c WHERE c.operation_id=NEW.operation_id
      AND EXISTS (SELECT FROM support_enforcement_current_results r WHERE r.operation_id=c.operation_id);
    RETURN NEW;
END $$;

CREATE TRIGGER support_enforcement_track_replacement_result
    AFTER INSERT ON support_enforcement_replacement_results
    FOR EACH ROW EXECUTE FUNCTION support_enforcement_track_result();
