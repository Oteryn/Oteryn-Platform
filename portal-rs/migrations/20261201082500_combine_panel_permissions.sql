-- Install the combined catalogue and restore grants preserved by the earlier
-- compatibility migrations, including grants on manually configured roles.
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
        $check$
        ALTER TABLE role_permissions ADD CONSTRAINT role_permissions_permission_check
        CHECK ((%s) OR permission IN (
        'account.email.edit',
        'account.flags.edit',
        'account.security.kick',
        'account.status.edit',
        'admin.access',
        'admin.analytics.export',
        'admin.analytics.view',
        'admin.flags.view',
        'admin.health.view',
        'admin.rate_limits.view',
        'admin.roles.grant',
        'admin.roles.manage',
        'audit.view',
        'cms.news.manage',
        'cms.pages.manage',
        'downloads.manage',
        'events.manage',
        'events.publish',
        'game.analytics.export',
        'game.analytics.player',
        'game.analytics.read',
        'game.analytics.relink',
        'game.analytics.sql',
        'game.audit.read',
        'game.db.admin',
        'game.db.backup',
        'game.db.query',
        'game.db.read',
        'game.economy.moderate',
        'game.economy.read',
        'game.node.admin',
        'game.node.deploy',
        'game.node.ops',
        'game.node.read',
        'game.ops.logs.read',
        'game.ops.read',
        'game.ops.write',
        'game.player.manage',
        'game.player.moderate',
        'game.player.read',
        'game.player.value.write',
        'game.sanction.ban',
        'game.sanction.enforce',
        'game.sanction.read',
        'game.sanction.write',
        'game.staff.admin',
        'game.world.admin',
        'game.world.config',
        'game.world.events',
        'game.world.ops',
        'game.world.read',
        'game_catalog.access',
        'game_catalog.overrides.manage',
        'game_catalog.profiles.manage',
        'game_catalog.snapshots.activate',
        'game_catalog.snapshots.import',
        'game_catalog.snapshots.view',
        'game_catalog.translations.manage',
        'marketplace.manage',
        'media.manage',
        'ops.playerdata_binding_conflict.read',
        'payments.coin_hold.release',
        'payments.reconcile',
        'portal.access',
        'portal.announcements.manage',
        'portal.settings.manage',
        'products.premium.manage',
        'puzzles.publish',
        'store.catalog.activate',
        'store.catalog.import',
        'store.codes.generate',
        'support.content.manage',
        'support.enforcement.manage',
        'support.reports.manage',
        'support.reports.review',
        'support.tickets.manage',
        'wiki.access',
        'wiki.articles.manage',
        'wiki.categories.manage',
        'wiki.publish'
    ))
        $check$,
        current_check
    );
END $$;

INSERT INTO role_permissions (role_id, permission)
SELECT role_id, permission FROM portal_panel_merge_grants
ON CONFLICT DO NOTHING;
DROP TABLE portal_panel_merge_grants;
