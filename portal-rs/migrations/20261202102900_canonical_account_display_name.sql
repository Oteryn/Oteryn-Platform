-- The profile panel previously wrote a separate field. Recover that edit,
-- including explicit clears, unless staff wrote the canonical field later.
WITH name_edits AS (
    SELECT target,
           max(created_at) FILTER (WHERE action = 'account.profile.updated') AS profile_edit,
           max(created_at) FILTER (WHERE action = 'players.account.edited') AS staff_edit
    FROM audit_log
    WHERE (action = 'account.profile.updated' AND target = actor::text)
       OR (action = 'players.account.edited' AND after->>'field' = 'display-name')
    GROUP BY target
), resolved AS (
    SELECT a.id, CASE
        WHEN a.status = 'closed' THEN ''
        WHEN e.staff_edit IS NOT NULL AND (e.profile_edit IS NULL OR e.staff_edit >= e.profile_edit)
            THEN a.display_name
        ELSE a.profile_display_name
    END AS name
    FROM accounts a LEFT JOIN name_edits e ON e.target = a.id::text
    WHERE (a.status = 'closed' AND (a.display_name <> '' OR a.profile_display_name <> ''))
       OR a.profile_display_name <> ''
       OR (a.display_name <> '' AND e.profile_edit IS NOT NULL)
)
UPDATE accounts a
SET display_name = resolved.name, profile_display_name = ''
FROM resolved
WHERE a.id = resolved.id;
