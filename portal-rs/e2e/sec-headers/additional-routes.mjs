// Response contracts for composed registrations absent from route-expectations.json,
// and for bare samples of routes whose expectation there needs a prepared record.
// The live registration report selects which contracts become scenarios.
const playerRoutes = [
  ['admin', '/{lang}/staff-invite', 403, 'missing invitation credential'],
  ['bazaar', '/{lang}/account/bazaar/{listing}/report', 404, 'missing listing'],
  ['community', '/characters/{name}/skills', 503, 'cold Skills projection'],
  ['community', '/{lang}/characters/{name}/skills', 503, 'cold Skills projection'],
  ...['achievements', 'equipment', 'outfit'].flatMap(family =>
    ['', '/{lang}'].map(prefix => [
      'community', prefix + '/account/characters/{name}/' + family, 404, 'no owned character',
    ])),
  ['community', '/{lang}/account/referrals', 200, 'account referral page'],
  ['community', '/{lang}/referrals/{code}', 403, 'missing invitation'],
  ['forum', '/{lang}/forum/preferences', 200, 'forum profile and notification settings'],
  ['store', '/{lang}/shop/codes', 200, 'code redemption form'],
  ['store', '/{lang}/shop/test-checkout/{intent}', 404, 'missing checkout intent'],
  ['web', '/{lang}/account/consents', 200, 'enabled account consent page'],
  ['web', '/{lang}/account/badges', 200, 'localized badge page'],
  ['identity', '/forgot-password', 200, 'legacy redirect reaches the password reset form'],
  ['payments', '/api/v1/native-account/coin-purchases/balance', 401, 'native bearer required'],
  ['payments', '/api/v1/native-account/coin-purchases/catalogue', 401, 'native bearer required'],
  ['payments', '/api/v1/native-account/coin-purchases/orders', 401, 'native bearer required'],
  ['payments', '/api/v1/native-account/coin-purchases/requests/{request_id}', 401, 'native bearer required'],
  ['payments', '/native-account/coin-checkout/{order_id}', 404, 'missing checkout order'],
  ['payments', '/{lang}/panel/payments/coin-checkout', 200, 'Coin package choice'],
  ['web', '/static', 404, 'static directory has no index'],
  ['web', '/static/', 404, 'static directory has no index'],
  ['web', '/static/{*asset}', 200, 'static stylesheet'],
];

const anonymousRoutes = [
  ['downloads', '/{lang}/download/linux', 404, 'no published Linux release'],
  ['downloads', '/{lang}/download/macos', 404, 'no published macOS release'],
  ['downloads', '/{lang}/download/windows', 404, 'no published Windows release'],
  ['forum', '/{lang}/forum', 200, 'public board index'],
  ['forum', '/{lang}/forum/boards/{id}', 404, 'missing board'],
  ['forum', '/{lang}/forum/posts/{id}', 404, 'missing post'],
  ['forum', '/{lang}/forum/threads/{id}', 404, 'missing thread'],
  ['portal', '/release/worker', 200, 'the local worker has a current heartbeat'],
  ...['achievements', 'areas', 'creatures', 'items', 'loot', 'npcs', 'quests', 'spells'].map(kind =>
    ['wiki', '/wiki/' + kind, 503, 'cold Game catalogue']),
];

const staffRoutes = [
  ['admin', '/admin/client-build', 200, 'client build policy'],
  ['admin', '/admin/control/step-up', 422, 'missing request binding'],
  ['admin', '/admin/registration-policy', 200, 'registration policy form'],
  ['admin', '/admin/roles/invitations', 200, 'role invitation management'],
  ['admin', '/console/commands/step-up', 422, 'missing request binding'],
  ['admin', '/admin/staff-invites', 200, 'staff invitation management'],
  ['content', '/admin/announcements', 200, 'announcement index'],
  ['content', '/admin/announcements/create', 200, 'new announcement form'],
  ['content', '/admin/announcements/{id}/edit', 404, 'missing announcement'],
  ['forum', '/admin/forum', 200, 'staff board index'],
  ['forum', '/admin/forum/boards/{id}', 404, 'missing board'],
  ['forum', '/admin/forum/posts/{id}', 404, 'missing post'],
  ['forum', '/admin/forum/preferences', 200, 'staff forum settings'],
  ['forum', '/admin/forum/threads/{id}', 404, 'missing thread'],
  ['minigames', '/{lang}/admin/pass/operator', 200, 'Pass season operation'],
  ['portal', '/{lang}/admin/store/codes', 200, 'store code issuance form'],
  ['admin', '/admin/support/tickets', 200, 'staff ticket queue'],
  ['admin', '/admin/support/tickets/{id}', 404, 'missing ticket'],
];

const gmRoutes = [
  ['identity', '/admin/console/sanctions/confirm', 400, 'missing language of the sanction review'],
  ['admin', '/admin/console/enforcement', 200, 'Game viewer can open the read-only enforcement search'],
  ['admin', '/console', 303, 'the Game viewer lands on their first authorized console section'],
];

export const additionalRoutes = Object.entries({ anonymous: anonymousRoutes, player: playerRoutes, staff: staffRoutes, gm: gmRoutes })
  .flatMap(([actor, routes]) => routes.map(([crate, route, status, reason]) => ({ actor, crate, route, status, reason })));
