-- Extend the existing capability constraint without removing any grant.
-- Keep all permissions already permitted on upgraded installations.
DO $$
DECLARE
    current_check text;
BEGIN
    SELECT pg_get_expr(conbin, conrelid)
    INTO STRICT current_check
    FROM pg_constraint
    WHERE conrelid = 'role_permissions'::regclass
        AND conname = 'role_permissions_permission_check';

    ALTER TABLE role_permissions DROP CONSTRAINT role_permissions_permission_check;
    EXECUTE format(
        $check$
        ALTER TABLE role_permissions ADD CONSTRAINT role_permissions_permission_check
        CHECK ((%s) OR permission IN (
            'admin.roles.grant', 'admin.roles.manage', 'ops.playerdata_binding_conflict.read',
            'support.reports.review', 'puzzles.publish'
        ))
        $check$,
        current_check
    );
END $$;

ALTER TABLE audit_log ADD COLUMN staff_reason text
    CHECK (char_length(staff_reason) BETWEEN 8 AND 500);

-- Preserve grants for current role managers while allowing the action permission
-- to be revoked independently.
INSERT INTO role_permissions (role_id, permission)
SELECT role_id, 'admin.roles.grant'
FROM role_permissions
WHERE permission = 'admin.roles.manage'
ON CONFLICT DO NOTHING;
