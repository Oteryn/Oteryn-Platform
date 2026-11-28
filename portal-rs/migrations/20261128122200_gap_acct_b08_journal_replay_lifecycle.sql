-- Prebuilt intents retain their original bytes and receipt history. Managed
-- gaps add typed bounds and reconcile independently of receipt acceptance.
ALTER TABLE pd_g9_commands
    ADD COLUMN gap_from_revision numeric(20,0),
    ADD COLUMN gap_through_revision numeric(20,0),
    ADD COLUMN replay_queued boolean NOT NULL DEFAULT false,
    ADD COLUMN reconciled_at timestamptz;

CREATE UNIQUE INDEX pd_g9_unreconciled_gap
    ON pd_g9_commands(source_authority, account_id, stream_generation)
    WHERE gap_from_revision IS NOT NULL AND reconciled_at IS NULL;

CREATE INDEX pd_g9_unreceipted_commands
    ON pd_g9_commands(source_authority, source_revision, operation_id)
    WHERE receipt IS NULL;

-- Snapshot checks shared by issuance and both delivery reads. Match the
-- account and restore rules in authority::session_fence. The account digest
-- uses store::scope_digest's length-prefixed tuple with no character.
CREATE VIEW pd_g9_replay_streams AS
SELECT s.*
FROM pd_g9_streams s
JOIN accounts a ON a.id=s.account_id
CROSS JOIN (
    SELECT coalesce(max(new_recovery_generation)::numeric,0) AS generation,
           coalesce(bool_or(acknowledged_at IS NULL),false) AS pending
    FROM character_restore_notices
) fence
WHERE s.admitted AND NOT s.blocked AND NOT s.conflicted
  AND s.retention_floor<=s.applied_through
  AND a.status IN ('active','suspended')
  AND EXISTS (SELECT 1 FROM character_restore_locks WHERE id=1)
  AND NOT fence.pending AND fence.generation<=s.recovery_generation
  AND fence.generation<=18446744073709551615
  AND NOT EXISTS (
      SELECT 1 FROM pd_deleted_scopes d
      WHERE d.scope_digest=sha256(convert_to('13:deleted-scope|36:'||s.account_id||'|-','UTF8'))
  )
  -- A gap is account-wide, so its missing character scopes cannot be proven
  -- safe while any erasure is in progress. Ingest checks character tombstones.
  AND NOT EXISTS (SELECT 1 FROM pd_erasure_jobs j WHERE j.account_id=s.account_id::text);

CREATE VIEW pd_g9_deliverable_commands AS
SELECT c.*
FROM pd_g9_commands c
JOIN pd_g9_replay_streams s USING (source_authority, account_id, stream_generation)
WHERE CASE WHEN s.retention_floor=0 THEN true
      ELSE s.retention_floor < coalesce(c.gap_from_revision,
          (convert_from(c.intent,'UTF8')::jsonb->>'from_revision')::numeric)
      END;
