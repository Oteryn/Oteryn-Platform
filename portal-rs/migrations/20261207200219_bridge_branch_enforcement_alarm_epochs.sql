-- On a fresh database or an upgrade from the branch, the next migration
-- replaces these equivalent triggers. Main upgrades already applied it.
DO $$
BEGIN
    IF to_regprocedure(format('%I.support_enforcement_track_replacement_result()', current_schema())) IS NULL
        AND to_regprocedure(format('%I.support_enforcement_track_reopen()', current_schema())) IS NOT NULL
    THEN
        PERFORM id FROM character_restore_locks WHERE id = 1 FOR UPDATE;
        LOCK TABLE support_enforcement_commands IN EXCLUSIVE MODE;
        DROP TRIGGER IF EXISTS support_enforcement_track_reopen ON support_enforcement_reopens;
        DROP TRIGGER IF EXISTS support_enforcement_track_replacement_result
            ON support_enforcement_replacement_results;
        DROP FUNCTION IF EXISTS support_enforcement_track_reopen();
    END IF;
END $$;
