-- If main has already installed the alarm triggers, free their names before
-- the branch migrations install the equivalent triggers and rebuild the queue.
DO $$
BEGIN
    IF to_regprocedure(format('%I.support_enforcement_track_replacement_result()', current_schema())) IS NOT NULL
        AND to_regclass(format('%I.support_enforcement_overdue_audit', current_schema())) IS NULL
    THEN
        PERFORM id FROM character_restore_locks WHERE id = 1 FOR UPDATE;
        LOCK TABLE support_enforcement_commands IN EXCLUSIVE MODE;
        DROP TRIGGER IF EXISTS support_enforcement_track_reopen ON support_enforcement_reopens;
        DROP TRIGGER IF EXISTS support_enforcement_track_replacement_result
            ON support_enforcement_replacement_results;
        DROP FUNCTION IF EXISTS support_enforcement_track_reopen();
    END IF;
END $$;
