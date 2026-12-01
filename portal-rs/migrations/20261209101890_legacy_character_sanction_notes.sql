-- Legacy character sanctions use the export journal for public text.
-- Moderator notes belong to the private staff projection.
CREATE TABLE support_legacy_character_sanction_notes (
    sanction_id uuid PRIMARY KEY REFERENCES support_appeal_workflows(sanction_id),
    owner_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    moderator_notes text CHECK (char_length(moderator_notes) BETWEEN 1 AND 8000)
);

CREATE OR REPLACE VIEW support_staff_enforcement AS
SELECT s.id, s.account_id, s.category, s.status, s.public_reason, s.moderator_notes,
       s.created_at, floor(extract(epoch FROM s.effective_at))::bigint AS effective_at,
       floor(extract(epoch FROM s.expires_at))::bigint AS expires_at,
       s.lock_version + (coalesce(a.version, 1) - 1) AS lock_version,
       nullif(a.status, 'none') AS appeal_status, a.message, a.outcome,
       NULL::uuid AS character_id, NULL::text AS profile
FROM sanctions s LEFT JOIN support_appeal_workflows a
    ON a.sanction_id = s.id AND a.owner_id = s.account_id
UNION ALL
SELECT a.sanction_id, a.owner_id, 'restriction',
       CASE WHEN d.revoked THEN 'revoked' ELSE 'active' END,
       d.reason_text, n.moderator_notes, a.created_at, d.starts_at_ms / 1000, d.ends_at_ms / 1000,
       d.decision_revision + (a.version - 1), nullif(a.status, 'none'), a.message, a.outcome,
       d.character_id, CASE d.kind WHEN 1 THEN 'MUTE' WHEN 2 THEN 'JAIL' END
FROM support_appeal_workflows a
JOIN LATERAL (
    SELECT account_id, character_id, kind, revoked, reason_text, starts_at_ms, ends_at_ms, decision_revision
    FROM support_sanction_export_revisions
    WHERE sanction_stream_id = a.sanction_id
    ORDER BY decision_revision DESC LIMIT 1
) d ON d.account_id = a.owner_id AND d.kind IN (1, 2)
LEFT JOIN support_legacy_character_sanction_notes n
    ON n.sanction_id = a.sanction_id AND n.owner_id = a.owner_id
WHERE NOT EXISTS (SELECT 1 FROM sanctions s WHERE s.id = a.sanction_id);
