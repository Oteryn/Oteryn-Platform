-- A legacy staff revocation could commit an N009 row and its Game command
-- against a typed stream without updating the typed decision. Recover only
-- revocations backed by both the current export and the legacy command audit.
WITH retained_revocations AS (
    SELECT d.id, e.decision_revision
    FROM support_enforcement_decisions d
    JOIN LATERAL (
        SELECT * FROM support_sanction_export_revisions
        WHERE sanction_stream_id = d.id
        ORDER BY decision_revision DESC LIMIT 1
    ) e ON e.revoked AND e.account_id = d.account_id AND e.character_id = d.character_id
       AND e.kind = CASE d.profile WHEN 'MUTE' THEN 1 WHEN 'JAIL' THEN 2 END
    JOIN LATERAL (
        SELECT * FROM support_enforcement_commands
        WHERE sanction_stream_id = d.id
        ORDER BY decision_revision DESC, position DESC LIMIT 1
    ) c ON c.intent = 'REVOKE' AND c.decision_revision = e.decision_revision
       AND c.account_id = d.account_id AND c.character_id = d.character_id
       AND c.profile = d.profile
    JOIN audit_log a ON a.action = 'support.enforcement_command_issued'
       AND a.target = d.id::text AND a.after->>'operation_id' = c.operation_id::text
    WHERE NOT d.revoked AND NOT d.local_only AND c.decision_revision > d.command_revision
)
UPDATE support_enforcement_decisions d
SET revision = greatest(d.revision + 1, r.decision_revision),
    command_revision = r.decision_revision,
    revoked = true
FROM retained_revocations r
WHERE d.id = r.id;
