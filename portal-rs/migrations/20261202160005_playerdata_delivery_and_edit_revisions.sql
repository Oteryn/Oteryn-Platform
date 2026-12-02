-- Keep note editor revisions even when the owner clears the last note.
ALTER TABLE accounts
    ADD COLUMN pd_weekly_note_revision bigint NOT NULL DEFAULT 0,
    ADD COLUMN pd_report_note_revision bigint NOT NULL DEFAULT 0,
    ADD COLUMN pd_report_email_revision bigint NOT NULL DEFAULT 0;

-- Editing consent and starting a new contribution era are independent events.
ALTER TABLE pd_places_preferences
    ADD COLUMN edit_revision bigint NOT NULL DEFAULT 1;

ALTER TABLE pd_report_deliveries
    ADD COLUMN handoff_started_at timestamptz,
    ADD COLUMN handoff_confirmed_at timestamptz,
    ADD CONSTRAINT pd_report_delivery_confirmed_handoff
        CHECK (handoff_confirmed_at IS NULL OR handoff_started_at IS NOT NULL);

-- An older worker may have handed attempted jobs to SMTP without recording it.
UPDATE pd_report_deliveries d
SET handoff_started_at = o.updated_at
FROM outbox o
WHERE o.kind = 'journal.weekly-email.deliver' AND o.attempts > 0
  AND o.idempotency_key = d.account_id::text || ':' || d.week_start::text;

-- A G-9 session note follows its retained source. Also find notes whose
-- lineage was already discarded by an older retention worker.
CREATE FUNCTION pd_expired_report_session_notes(cutoff bigint)
RETURNS TABLE(account_id uuid, target_id uuid) LANGUAGE sql STABLE AS $$
    SELECT n.account_id,n.target_id FROM pd_report_notes n
    WHERE n.target_kind='session'
      AND NOT EXISTS (
          SELECT 1 FROM pd_erasure_jobs j WHERE j.account_id=n.account_id::text
      )
      AND NOT EXISTS (
          SELECT 1 FROM pd_g9_records s
          WHERE s.account_id=n.account_id AND s.session_id=n.target_id
            AND s.record_kind='HUNT_SEGMENT'
          GROUP BY s.source_authority,s.stream_generation
          HAVING bool_and(s.expires_at>cutoff AND s.record IS NOT NULL)
      )
      AND (
          EXISTS (
              SELECT 1 FROM pd_g9_records s JOIN pd_g9_streams g
                  USING (source_authority,account_id,stream_generation)
              WHERE s.account_id=n.account_id AND s.session_id=n.target_id
                AND s.record_kind='HUNT_SEGMENT'
          ) OR (
              NOT EXISTS (
                  SELECT 1 FROM pd_g9_records s
                  WHERE s.account_id=n.account_id AND s.session_id=n.target_id
                    AND s.record_kind='HUNT_SEGMENT'
              )
              AND NOT EXISTS (
                  SELECT 1 FROM pd_hunt_sessions h
                  WHERE h.account_id=n.account_id AND h.session_id=n.target_id
              )
              AND NOT EXISTS (
                  SELECT 1 FROM pd_drop_sessions d
                  WHERE d.account_id=n.account_id AND d.session_id=n.target_id
              )
          )
      )
$$;
