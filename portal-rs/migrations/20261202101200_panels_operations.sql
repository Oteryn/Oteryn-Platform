-- Extend the permission vocabulary and seed the built-in Platform administrator.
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
        CHECK ((%s) OR permission IN ('admin.rate_limits.view', 'admin.flags.view', 'admin.health.view'))
        $check$,
        current_check
    );
END $$;

INSERT INTO role_permissions (role_id, permission)
SELECT id, permission
FROM roles
CROSS JOIN (VALUES ('admin.rate_limits.view'), ('admin.flags.view'), ('admin.health.view')) AS added(permission)
WHERE key = 'platform_admin'
ON CONFLICT DO NOTHING;
