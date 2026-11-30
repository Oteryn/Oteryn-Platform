CREATE INDEX pd_hunt_sessions_erasure
    ON pd_hunt_sessions (account_id, character_id, character_revision, session_id);
CREATE INDEX pd_progress_goals_erasure
    ON pd_progress_goals (account_id, character_id, id);
CREATE INDEX pd_g9_segment_note_lineage
    ON pd_g9_records (account_id, session_id, character_id) WHERE record_kind='HUNT_SEGMENT';

-- Closure changes account status without firing a foreign-key delete cascade.
-- Requeue affected legacy accounts whose previous job has been acknowledged.
INSERT INTO pd_erasure_jobs(account_id)
SELECT a.id::text FROM accounts a
WHERE a.status='closed'
  AND NOT EXISTS (SELECT 1 FROM pd_erasure_jobs j
                  WHERE j.account_id=a.id::text AND j.character_id IS NULL)
  AND (
    EXISTS (SELECT 1 FROM pd_hunt_sessions h WHERE h.account_id=a.id)
    OR EXISTS (SELECT 1 FROM pd_drop_sessions d WHERE d.account_id=a.id)
    OR EXISTS (SELECT 1 FROM pd_progress_goals g WHERE g.account_id=a.id)
    OR EXISTS (SELECT 1 FROM pd_journal_goals g WHERE g.account_id=a.id)
    OR EXISTS (SELECT 1 FROM pd_report_notes n WHERE n.account_id=a.id)
    OR EXISTS (SELECT 1 FROM pd_weekly_notes n WHERE n.account_id=a.id)
  );
