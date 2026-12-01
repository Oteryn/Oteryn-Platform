-- The claim and all immutable daily rows commit with the operator audit entry.
CREATE TABLE puzzles_publications (
    id uuid PRIMARY KEY,
    document_sha256 bytea NOT NULL CHECK (octet_length(document_sha256) = 32)
);

ALTER TABLE puzzles_daily ADD COLUMN publication_id uuid REFERENCES puzzles_publications(id);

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
        CHECK ((%s) OR permission IN ('puzzles.publish'))
        $check$,
        current_check
    );
END $$;

INSERT INTO role_permissions (role_id, permission)
SELECT id, 'puzzles.publish' FROM roles
WHERE key = 'platform_admin' AND built_in
ON CONFLICT DO NOTHING;
