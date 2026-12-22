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
            'game.player.outfit.correct', 'game.player.item.compensate', 'game.player.item.confiscate'
        ))
        $check$,
        current_check
    );
END $$;
INSERT INTO role_permissions (role_id, permission)
SELECT id, unnest(ARRAY[
    'game.player.outfit.correct', 'game.player.item.compensate', 'game.player.item.confiscate'
]) FROM roles
WHERE key='game_master_senior' AND built_in ON CONFLICT DO NOTHING;
