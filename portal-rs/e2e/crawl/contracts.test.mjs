import assert from 'node:assert/strict';
import { test } from 'node:test';
import { projectionPaths, redirectDestination, staffDenied, unavailableView } from './contracts.mjs';

const url = path => new URL(path, 'https://localhost');

test('Game login history requires an explicit localized authority refusal for signed-in actors', () => {
  for (const actor of ['player', 'platform_admin']) {
    assert.ok(projectionPaths(actor).includes('account/game-logins'));
    assert.deepEqual(unavailableView(url('/en/account/game-logins'), actor, 'pl'), {
      selector: 'h1',
      text: 'Temporarily unavailable',
      reason: 'No accepted Game login ownership and baseline authority',
      layout: ['section.op-shell__hero:has(> p.op-eyebrow + h1 + p + div > a)'],
      filters: false,
    });
    assert.equal(unavailableView(url('/pl/account/game-logins'), actor, 'en').text, 'Usługa chwilowo niedostępna');
  }
  assert.equal(unavailableView(url('/en/account/game-logins'), 'anonymous', 'en'), undefined);
  assert.equal(unavailableView(url('/en/account/game-logins/other'), 'player', 'en'), undefined);
});

test('staff audit is reachable only for a signed-in staff actor', () => {
  const audit = url('/admin/console/audit?lang=en');
  assert.equal(redirectDestination(audit, 'anonymous', 'en'), '/login?next=%2Fadmin%2Fconsole%2Faudit%3Flang%3Den');
  assert.equal(redirectDestination(url('/admin'), 'anonymous', 'en'), '/login?next=%2Fadmin');
  assert.equal(redirectDestination(url('/admin?lang=pl'), 'anonymous', 'pl'), '/login?next=%2Fadmin%3Flang%3Dpl');
  assert.equal(redirectDestination(audit, 'player', 'en'), undefined);
  assert.equal(staffDenied('admin/console/audit', 'player'), true);
  assert.equal(staffDenied('admin/console/audit', 'platform_admin'), false);
});

test('anonymous Game catalog visits redirect to sign-in with the admin landing page', () => {
  for (const page of ['agents', 'analytics-catalog']) {
    const target = url(`/console/${page}?lang=en`);
    assert.equal(redirectDestination(target, 'anonymous', 'en'), '/login?next=%2Fadmin');
    assert.equal(redirectDestination(target, 'game_master_senior', 'en'), undefined);
  }
});

test('staff sign-in preserves supported console and role confirmation destinations', () => {
  for (const page of ['dashboard', 'worlds', 'nodes', 'database']) {
    assert.equal(
      redirectDestination(url(`/console/${page}?lang=en`), 'anonymous', 'en'),
      `/login?next=%2Fconsole%2F${page}%3Flang%3Den`,
    );
  }
  assert.equal(redirectDestination(url('/pl/admin/roles/confirm'), 'anonymous', 'pl'), '/login?next=%2Fpl%2Fadmin%2Froles%2Fconfirm');
  assert.equal(redirectDestination(url('/admin/analytics'), 'anonymous', 'en'), undefined);
});

test('privacy export requires localized password confirmation before disclosing account data', () => {
  const route = url('/en/account/privacy/export');
  assert.equal(redirectDestination(route, 'anonymous', 'pl'), '/en/login');
  assert.equal(redirectDestination(route, 'player', 'pl'), '/en/account/sudo?return_to=export');
});

test('season pass uses the localized unavailable status', () => {
  assert.equal(unavailableView(url('/pl/pass'), 'player', 'en').text, 'Przepustka sezonowa jest obecnie niedostępna.');
  assert.equal(unavailableView(url('/en/pass'), 'player', 'pl').text, 'The season pass is currently unavailable.');
});

test('an unavailable route does not excuse errors on another route or request variant', () => {
  assert.ok(unavailableView(url('/en/atlas'), 'anonymous', 'en'));
  assert.equal(unavailableView(url('/en/atlas/typo'), 'anonymous', 'en'), undefined);
  assert.equal(unavailableView(url('/en/atlas?invalid=1'), 'anonymous', 'en'), undefined);
  assert.equal(unavailableView(url('/en/account/journal/reports?other=1'), 'player', 'en'), undefined);
});
