-- An N009-only sanction has a stable local registration in the appeal workflow.
ALTER TABLE player_reports
    ADD COLUMN registered_sanction_id uuid REFERENCES support_appeal_workflows(sanction_id) ON DELETE SET NULL,
    ADD CONSTRAINT player_reports_registered_sanction_link CHECK (
        registered_sanction_id IS NULL OR (sanction_id IS NULL AND enforcement_decision_id IS NULL)
    );

CREATE INDEX player_reports_registered_sanction_id_idx
    ON player_reports (registered_sanction_id) WHERE registered_sanction_id IS NOT NULL;

-- Resolve persisted Platform decisions independently of Game command availability.
-- N009 is a fallback for registered character sanctions with neither local row shape.
CREATE VIEW support_platform_sanctions AS
SELECT s.id, s.account_id, 'legacy'::text AS source, s.category, s.status,
       s.public_reason, s.effective_at, s.expires_at, s.created_at, s.acknowledged_at,
       s.lock_version AS revision,
       s.status <> 'pending' AND (s.expires_at IS NOT NULL OR s.approved_by IS NOT NULL) AS confirmed,
       EXISTS (SELECT 1 FROM support_enforcement_decisions d WHERE d.id = s.id) AS ambiguous
FROM sanctions s
UNION ALL
SELECT d.id, d.account_id, 'typed', lower(d.profile),
       CASE WHEN d.revoked THEN 'revoked' ELSE 'active' END,
       d.public_reason, to_timestamp(d.effective_at_ms::double precision / 1000),
       to_timestamp(d.expires_at_ms::double precision / 1000), d.created_at, NULL::timestamptz,
       d.revision, true, EXISTS (SELECT 1 FROM sanctions s WHERE s.id = d.id)
FROM support_enforcement_decisions d
UNION ALL
SELECT a.sanction_id, a.owner_id, 'registered',
       CASE d.kind WHEN 1 THEN 'mute' WHEN 2 THEN 'jail' END,
       CASE WHEN d.revoked THEN 'revoked' ELSE 'active' END,
       d.reason_text, to_timestamp(d.starts_at_ms::double precision / 1000),
       to_timestamp(d.ends_at_ms::double precision / 1000), a.created_at, a.acknowledged_at,
       d.decision_revision, true, false
FROM support_appeal_workflows a
JOIN LATERAL (
    SELECT account_id, kind, revoked, reason_text, starts_at_ms, ends_at_ms, decision_revision
    FROM support_sanction_export_revisions
    WHERE sanction_stream_id = a.sanction_id
    ORDER BY decision_revision DESC LIMIT 1
) d ON d.account_id = a.owner_id AND d.kind IN (1, 2)
WHERE NOT EXISTS (SELECT 1 FROM sanctions s WHERE s.id = a.sanction_id)
  AND NOT EXISTS (SELECT 1 FROM support_enforcement_decisions t WHERE t.id = a.sanction_id);
