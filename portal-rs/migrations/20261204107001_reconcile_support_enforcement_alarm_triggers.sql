-- The next enforcement migration rebuilds the candidate queue and reinstalls
-- these triggers under its restore fence. Remove the duplicate definitions
-- from the preceding migration before that rebuild.
SELECT id FROM character_restore_locks WHERE id=1 FOR UPDATE;
LOCK TABLE support_enforcement_commands IN EXCLUSIVE MODE;

DROP TRIGGER IF EXISTS support_enforcement_track_reopen ON support_enforcement_reopens;
DROP TRIGGER IF EXISTS support_enforcement_track_replacement_result
    ON support_enforcement_replacement_results;
DROP FUNCTION IF EXISTS support_enforcement_track_reopen();
