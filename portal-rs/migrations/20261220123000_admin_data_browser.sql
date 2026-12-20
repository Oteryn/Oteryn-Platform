DO $$
DECLARE
    current_check text;
BEGIN
    SELECT pg_get_expr(conbin, conrelid)
      INTO STRICT current_check
      FROM pg_constraint
     WHERE conrelid = 'role_permissions'::regclass AND conname = 'role_permissions_permission_check';

    ALTER TABLE role_permissions DROP CONSTRAINT role_permissions_permission_check;
    EXECUTE format(
        'ALTER TABLE role_permissions ADD CONSTRAINT role_permissions_permission_check
         CHECK ((%s) OR permission IN (''admin.data.view'', ''admin.data.manage''))',
        current_check
    );
END $$;

CREATE FUNCTION restrict_admin_data_grants() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.permission IN ('admin.data.view', 'admin.data.manage') AND NOT EXISTS (
        SELECT 1 FROM roles WHERE id = NEW.role_id AND key = 'platform_admin' AND built_in
    ) THEN
        RAISE EXCEPTION 'data browser permissions require the built-in platform_admin role' USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END $$;

CREATE TRIGGER admin_data_grants
    BEFORE INSERT OR UPDATE ON role_permissions
    FOR EACH ROW EXECUTE FUNCTION restrict_admin_data_grants();

INSERT INTO role_permissions (role_id, permission)
SELECT id, permission
FROM roles CROSS JOIN (VALUES ('admin.data.view'), ('admin.data.manage')) AS grants(permission)
WHERE key = 'platform_admin' AND built_in
ON CONFLICT DO NOTHING;
