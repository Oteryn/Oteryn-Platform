-- Staff review covers admission sanctions, registered export sanctions and
-- typed decisions. Typed decisions also appear in the export journal, so use
-- their own projection to preserve their local state and review version.
CREATE VIEW support_staff_sanction_queue AS
SELECT legacy.*
FROM support_staff_enforcement legacy
WHERE NOT EXISTS (SELECT 1 FROM support_enforcement_decisions d WHERE d.id = legacy.id)
UNION ALL
SELECT s.id, s.account_id, s.category, s.status, s.title, s.moderator_notes, s.created_at,
       floor(extract(epoch FROM s.effective_at))::bigint,
       floor(extract(epoch FROM s.expires_at))::bigint,
       s.lock_version + (coalesce(a.version, 1) - 1), nullif(a.status, 'none'),
       a.message, a.outcome, d.character_id, d.profile
FROM support_enforcement_decisions d
JOIN support_staff_sanctions s ON s.id = d.id AND s.account_id = d.account_id
    AND s.category = d.profile
LEFT JOIN support_appeal_workflows a ON a.sanction_id = d.id AND a.owner_id = d.account_id;
