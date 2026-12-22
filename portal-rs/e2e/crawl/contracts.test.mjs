import assert from 'node:assert/strict';
import { test } from 'node:test';
import {
  distantPeriod, documentLocale, documentType, mountedByGame, projectionPaths, redirectDestination, refusedInPlace, staffDenied, unavailableView,
} from './contracts.mjs';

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

test('staff sign-in preserves console and role confirmation destinations', () => {
  for (const page of ['dashboard', 'worlds', 'nodes', 'database', 'agents', 'analytics-catalog']) {
    assert.equal(
      redirectDestination(url(`/console/${page}?lang=en`), 'anonymous', 'en'),
      `/login?next=%2Fconsole%2F${page}%3Flang%3Den`,
    );
    assert.equal(redirectDestination(url(`/console/${page}?lang=en`), 'game_master_senior', 'en'), undefined);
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

test('account pages send a visitor to sign-in and a signed-in player away from it', () => {
  assert.equal(redirectDestination(url('/pl/mfa'), 'anonymous', 'en'), '/pl/login');
  assert.equal(redirectDestination(url('/en/account/journal/reports/weekly-note'), 'anonymous', 'en'),
    '/en/login?report=%2Fen%2Faccount%2Fjournal%2Freports%2Fweekly%2Dnote');
  assert.equal(redirectDestination(url('/en/login'), 'player', 'pl'), '/en/');
  assert.equal(redirectDestination(url('/en/login'), 'anonymous', 'pl'), undefined);
});

test('refusals and missing pages are declared for one route and actor only', () => {
  assert.equal(refusedInPlace('support/appeals', 'anonymous'), true);
  assert.equal(refusedInPlace('support/appeals', 'player'), false);
  assert.equal(refusedInPlace('account/journal/status', 'player'), true);
  assert.equal(refusedInPlace('account/journal/status', 'platform_admin'), false);
  assert.equal(mountedByGame('account/privacy/delete', 'player'), true);
  assert.equal(mountedByGame('account/privacy/delete', 'anonymous'), false);
  assert.equal(redirectDestination(url('/en/account/characters/new'), 'anonymous', 'en'), undefined);
  assert.equal(mountedByGame('account/characters', 'player'), false);
});

test('filters keep the unavailable view only on the pages that own them', () => {
  assert.ok(unavailableView(url('/en/online?world=1'), 'anonymous', 'en'));
  assert.ok(unavailableView(url('/en/guilds?q=&page=1'), 'anonymous', 'en'));
  assert.ok(unavailableView(url('/en/account/journal/reports?week=1'), 'player', 'en'));
  assert.equal(unavailableView(url('/en/guilds?world=1'), 'anonymous', 'en'), undefined);
  assert.equal(unavailableView(url('/en/houses?world=1'), 'anonymous', 'en'), undefined);
});

test('only links to feeds, exports and assets skip the browser page checks', () => {
  assert.equal(documentType('news/rss.xml'), 'application/rss+xml');
  assert.equal(documentType('admin/charts/web-sessions.csv'), 'text/csv');
  assert.equal(documentType('news'), undefined);
  assert.equal(documentType('admin/charts'), undefined);
});

test('period links are followed one step in each direction', () => {
  const now = new Date('2026-12-22T00:00:00Z');
  const month = value => distantPeriod(url(`/en/events/calendar/month?month=${value}`), now);
  assert.deepEqual(['2026-10', '2026-11', '2026-12', '2027-01', '2027-02'].map(month), [true, false, false, false, true]);
  assert.equal(distantPeriod(url('/en/events/calendar/month'), now), false);
  const week = days => distantPeriod(url(`/en/account/journal/reports?week=${now.getTime() / 1000 - days * 86_400}`), now);
  assert.deepEqual([8, 15, 22].map(week), [false, false, true]);
  assert.equal(distantPeriod(url('/en/news?month=1990-01'), now), false);
});

test('staff pages follow the browser language unless the page belongs to one edition', () => {
  const locale = path => documentLocale(url(path), 'en');
  assert.equal(locale('/admin/news'), 'en');
  assert.equal(locale('/admin/news?lang=pl'), 'pl');
  assert.equal(locale('/admin/pages/rules/pl'), 'en');
  assert.equal(locale('/admin/pages/terms-of-service/pl'), 'pl');
  assert.equal(locale('/admin/pages/rules/preview/pl/1'), 'pl');
  assert.equal(locale('/admin/world-status/pl/1'), 'pl');
  assert.equal(locale('/'), 'pl');
});
