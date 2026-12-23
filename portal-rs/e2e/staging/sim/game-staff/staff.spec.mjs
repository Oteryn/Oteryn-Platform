import { randomUUID } from 'node:crypto';
import { TOTP } from 'otpauth';
import { setTimeout as delay } from 'node:timers/promises';
import {
  baseURL, staffURL, expect, get, local, mailLink, mailReady, mailValue,
  password, ready, submit, submitPost, test, withStagingLock,
} from './helpers.mjs';

// Keep these expectations aligned with the built-in Game roles in admin RBAC.
const viewerGrants = [
  'game.ops.read', 'game.world.read', 'game.node.read', 'game.db.read',
  'game.analytics.read', 'game.audit.read',
];
const playerGrants = ['game.player.read'];
const roles = {
  'game-admin': viewerGrants,
  'game-analyst': ['game.analytics.read', 'game.analytics.player'],
  'game-viewer': viewerGrants,
  'game-support': [...viewerGrants, ...playerGrants],
  'game-operator': viewerGrants,
  'game-master-senior': [...viewerGrants, ...playerGrants],
  'game-release': [],
  'game-security': ['game.analytics.read', 'game.analytics.player', 'game.audit.read'],
  'game-dba': ['game.db.read'],
};

const ops = [
  { path: '/console/dashboard', grant: 'game.ops.read', title: ['Pulpit', 'Dashboard'] },
  { path: '/console/worlds', grant: 'game.world.read', title: ['Światy', 'Worlds'], detail: ['Szczegóły świata', 'World details'] },
  { path: '/console/nodes', grant: 'game.node.read', title: ['Węzły i hosty', 'Nodes and hosts'], detail: ['Szczegóły węzła', 'Node details'] },
  { path: '/console/database', grant: 'game.db.read', title: ['Baza danych', 'Database'] },
];
const analytics = [
  ['', 'characters_created_daily', 'Przegląd analityki administratora', 'Admin analytics overview'],
  ['/creatures', 'boss_kills_daily', 'Zgony stworzeń i bossów według świata', 'Creature and boss deaths by world'],
  ['/activity', 'world_activity_hourly', 'Aktywność godzinowa — dokładna liczba ONLINE', 'Hourly activity — exact ONLINE concurrency'],
  ['/levels', 'level_distribution_daily', 'Dzienny rozkład poziomów', 'Daily level distribution'],
  ['/health', null, 'Stan źródła analitycznego', 'Analytics feed health'],
  ['/economy', null, 'Analityka gospodarki', 'Economy analytics'],
];
const protectedPages = [
  '/admin/roles', '/admin/players', '/admin/console/approvals',
  '/admin/support/tickets', '/admin/moderation/reports', '/admin/moderation/enforcement',
  '/admin/moderation/enforcement/create', '/admin/news', '/admin/pages', '/admin/media',
  '/admin/wiki', '/admin/announcements', '/admin/events', '/admin/events/create',
  '/admin/commerce',
];
const controlPlayers = '/admin/console/players';
const controlAudit = '/admin/console/audit';

test.use({ baseURL: staffURL });
test.beforeEach(async ({ request }) => {
  if (!staffURL) throw new Error('Set STAGING_STAFF_URL for the staff projects');
  await ready(request);
});

async function resetStaffPassword(page, lang, email, pass) {
  const forgot = `/${lang}/forgot-password`;
  expect((await page.goto(baseURL + forgot)).status(), 'Reset request page').toBe(200);
  const since = Date.now() - 2_000;
  expect(await submitPost(page, forgot, { email }), 'Reset request redirects').toBe(302);
  await expect(page.getByRole('status')).toHaveText(local(
    lang,
    'Jeśli konto z tym adresem istnieje, wysłaliśmy link do zresetowania hasła.',
    'If an account exists for that email, a password reset link has been sent.',
  ));
  const link = await mailValue(page.request, email, [
    'Zresetuj hasło do Oteryn', 'Reset your Oteryn password',
  ], since, body => mailLink(body, /^\/(pl|en)\/reset-password\/[a-f0-9]+$/));
  expect(Boolean(link), 'Reset mail arrived').toBe(true);
  const resetLang = new URL(link).pathname.split('/')[1];
  const reset = `/${resetLang}/reset-password`;
  expect((await page.goto(link)).status(), 'Reset link opens').toBe(200);
  const fields = { email, password: pass, password_confirmation: pass };
  expect(await submitPost(page, reset, { ...fields, password_confirmation: `x${pass}` },
    { retryPage: link }), 'Mismatched confirmation redirects').toBe(302);
  await expect(page.getByRole('alert')).toHaveText(local(
    resetLang,
    'Link jest nieprawidłowy lub wygasł albo hasła nie są identyczne. W razie potrzeby poproś o nowy link.',
    'This password reset link is invalid or expired, or the passwords do not match. Request a new link if needed.',
  ));
  expect(await submitPost(page, reset, fields, { retryPage: link }), 'Password reset redirects').toBe(302);
  await expect(page).toHaveURL(baseURL + `/${resetLang}/login`);
}

async function staffFormAction(page, path) {
  const form = page.locator(`main form[method=post]:is([action="${path}"], [action^="${path}?"])`);
  return form.getAttribute('action');
}

async function authenticateStaff(page, lang, role) {
  const key = role.replaceAll('-', '_').toUpperCase();
  const email = process.env[`STAGING_${key}_EMAIL`]?.toLowerCase();
  const secret = process.env[`STAGING_${key}_TOTP`];
  if (!email || !secret) throw new Error(`Set the seeded email and TOTP for ${role}`);

  let phase = 'password reset';
  try {
    const pass = password();
    await resetStaffPassword(page, lang, email, pass);

    phase = 'staff login';
    const login = `/${lang}/login`;
    expect((await page.goto(login)).status(), 'Staff login opens').toBe(200);
    expect(await submitPost(page, await staffFormAction(page, login), { email, password: pass }), 'Login redirects').toBe(302);
    const challenge = `/${lang}/mfa/challenge`;
    await expect(page).toHaveURL(url => url.origin === staffURL && url.pathname === challenge);

    phase = 'MFA refusal';
    expect(await submitPost(page, await staffFormAction(page, challenge), { code: 'invalid' })).toBe(302);
    await expect(page).toHaveURL(url => url.origin === staffURL && url.pathname === challenge);
    await expect(page.getByRole('alert')).toBeVisible();

    phase = 'MFA confirmation';
    // Wait for a new time step so repeated projects never reuse a code.
    await delay(30_000 - (Date.now() % 30_000) + 250);
    const code = new TOTP({ secret }).generate();
    const status = await submitPost(page, await staffFormAction(page, challenge), { code });
    expect([302, 303]).toContain(status);
    await expect(page).toHaveURL(staffURL + '/admin');
  } catch {
    await page.goto(staffURL + `/${lang}/login`).catch(() => page.close());
    throw new Error(`${role} did not complete ${phase}`);
  }
}

function query(path, fields) {
  return `${path}?${new URLSearchParams(fields)}`;
}

async function checkStatus(page, path, expected) {
  const response = await get(page.request, path, 10_000, staffURL);
  // No request or response headers are attached to findings.
  expect(response.status(), path).toBe(expected);
  return response;
}

async function pageHeading(page, lang, title) {
  await expect(page.locator('html')).toHaveAttribute('lang', lang);
  await expect(page.getByRole('heading', { level: 1 })).toHaveText(local(lang, ...title));
}

async function navPaths(page, selector = 'nav a[href]:not([hreflang])') {
  return page.locator(selector).evaluateAll(links => links
    .filter(link => link.origin === location.origin && /^\/(admin|console)(\/|$)/.test(link.pathname))
    .map(link => link.pathname));
}

async function assertOfflineOps(page, lang) {
  const source = page.getByText(local(lang, 'Agent gry', 'Game agent'), { exact: true });
  const gameSections = page.locator('main section').filter({ has: source });
  expect(await gameSections.count()).toBeGreaterThan(0);
  for (const section of await gameSections.all()) {
    await expect(section.locator('.op-badge')).toHaveText(`R0 · ${local(lang, 'Niedostępne', 'Unavailable')}`);
    await expect(section.locator('article')).toHaveCount(0);
  }
  await expect(page.locator('main form[method=post]')).toHaveCount(0);
}

async function opsPage(page, lang, entry, allGrants, navigation) {
  const { path, grant, title, detail } = entry;
  const allowed = allGrants.includes(grant);
  await checkStatus(page, query(path, { lang, agent: 'bad agent' }), 400);
  const fields = { lang, agent: 'sim-missing-agent', target: detail ? 'sim-missing-target' : '' };
  const selected = query(path, fields);
  if (!allowed) {
    await checkStatus(page, query(path, { lang }), 403);
    await checkStatus(page, selected, 403);
    return { page: 'refused', filter: 'refused' };
  }
  expect((await page.goto(query(path, { lang }))).status()).toBe(200);
  await pageHeading(page, lang, title);
  const visible = await navPaths(page, 'nav[data-panel=gm] a');
  navigation[path] = visible;
  expect.soft(visible.filter(link => ops.some(candidate => candidate.path === link)), `operation navigation on ${path}`)
    .toEqual(ops.filter(candidate => allGrants.includes(candidate.grant)).map(candidate => candidate.path));
  await assertOfflineOps(page, lang);
  expect(await page.getByRole('main').getByText(local(lang, 'Metryki Platformy', 'Platform metrics'), { exact: true }).count()).toBe(0);

  await submit(page.locator('main form[method=get]'), { agent: fields.agent, target: fields.target });
  await expect(page).toHaveURL(staffURL + selected);
  await assertOfflineOps(page, lang);
  if (detail) await expect(page.getByRole('heading', { level: 2, name: local(lang, ...detail) })).toBeVisible();

  await page.locator(`main a[href^="${path}?"][href*="agent="]`).click();
  await assertOfflineOps(page, lang);
  if (path === '/console/worlds') {
    const anotherTab = await page.context().newPage();
    try {
      expect((await anotherTab.goto(staffURL + selected)).status()).toBe(200);
      await assertOfflineOps(anotherTab, lang);
    } finally {
      await anotherTab.close();
    }
  }
  const otherLang = local(lang, 'en', 'pl');
  await page.locator(`a[hreflang="${otherLang}"]`).click();
  await pageHeading(page, otherLang, title);
  await page.goBack();
  await assertOfflineOps(page, lang);
  return { page: 'unavailable', filter: 'unavailable' };
}

const unknownWorld = '01900000-0000-7000-8000-000000000001';
const range = now => {
  const day = Math.floor(now / 86_400_000);
  const minute = offset => new Date((day + offset) * 86_400_000).toISOString().slice(0, 16);
  return { from: minute(-3), to: minute(-2) };
};

async function assertOfflineAnalytics(page, lang) {
  await expect(page.locator('[data-state=unavailable]')).toHaveText(local(
    lang, 'Niedostępne — wymagana zaakceptowana baza synchronizacji i aktualne dane',
    'Unavailable — accepted resync baseline and fresh evidence required',
  ));
  await expect(page.locator('main tbody tr')).toHaveCount(0);
}

async function analyticsPage(page, lang, entry, allowed, navigation) {
  const [suffix, family, pl, en] = entry;
  const path = '/admin/analytics' + suffix;
  if (!allowed || suffix === '/economy') {
    await checkStatus(page, path, 403);
    await checkStatus(page, path + '/data', 403);
    return { page: 'refused' };
  }
  expect((await page.goto(path)).status()).toBe(200);
  await pageHeading(page, lang, [pl, en]);
  navigation[path] = await navPaths(page);
  expect.soft(navigation[path], `analytics navigation on ${path}`).toEqual(
    ['/admin', ...analytics.filter(([item]) => item !== '/economy').map(([item]) => '/admin/analytics' + item)],
  );
  const health = suffix === '/health';
  if (health) {
    await expect(page.locator('[data-state=unavailable]')).toHaveText(local(
      lang, 'Stan źródła jest niedostępny do czasu wybrania świata.',
      'Feed health is unavailable until you select a world.',
    ));
  } else {
    await assertOfflineAnalytics(page, lang);
  }
  const fields = health ? { world: unknownWorld } : { world: unknownWorld, family, ...range(Date.now()) };
  await submit(page.locator('main form[method=get]'), fields);
  await expectFilters(page, path, fields);
  if (health) {
    expect(await page.locator('main tbody tr[data-state=missing_baseline]').count()).toBeGreaterThan(0);
    await expect(page.locator('main tbody tr:not([data-state=missing_baseline])')).toHaveCount(0);
  } else {
    await assertOfflineAnalytics(page, lang);
  }
  await expect(page.locator('input[name=world]')).toHaveValue(unknownWorld);
  const filteredData = await checkStatus(page, query(path + '/data', fields), 200);
  const payload = await filteredData.json();
  expect(payload.state).toBe('unavailable');
  if (health) {
    expect(payload.feeds.length).toBeGreaterThan(0);
    expect(payload.feeds.every(feed => feed.state === 'missing_baseline')).toBe(true);
  } else {
    expect(payload.cells).toEqual([]);
  }
  if (suffix === '/creatures') {
    await submit(page.locator('main form[method=get]'), { family: 'creature_kills_daily' });
    await expect(page.locator('select[name=family]')).toHaveValue('creature_kills_daily');
    await assertOfflineAnalytics(page, lang);
  }
  await checkStatus(page, query(path, { ...fields, world: 'invalid' }), 400);
  return { page: 'unavailable', filter: 'unavailable' };
}

async function expectFilters(page, path, fields) {
  await expect(page).toHaveURL(url => url.pathname === path &&
    Object.entries(fields).every(([name, value]) => url.searchParams.get(name) === value));
}

async function readNav(page, path, navigation, permitted) {
  const visible = await navPaths(page);
  navigation[path] = visible;
  const refused = visible.filter(link => !permitted.includes(link));
  expect.soft(refused, `navigation on ${path} should only offer accessible pages`).toEqual([]);
}

async function playerLookup(page, lang, allowed, navigation, permitted) {
  const path = query(controlPlayers, { lang });
  const response = await page.goto(path);
  expect(response.status()).toBe(allowed ? 200 : 403);
  if (!allowed) return { page: 'refused' };
  await pageHeading(page, lang, ['Gracze', 'Players']);
  await readNav(page, controlPlayers, navigation, permitted);
  await expect(page.locator('main form[method=post]')).toHaveCount(0);
  const character = `sim-${randomUUID()}`;
  await submit(page.locator('main form[method=get]'), { character });
  await expectFilters(page, controlPlayers, { lang, character });
  await expect(page.locator('main section li')).toHaveText(Array(3).fill(local(lang, 'Niedostępne', 'Unavailable')));
  expect((await page.reload()).status()).toBe(200);
  await expect(page.locator('main section li')).toHaveText(Array(3).fill(local(lang, 'Niedostępne', 'Unavailable')));
  expect((await page.goto(query(controlPlayers, { lang, character: 'invalid id' }))).status()).toBe(400);
  return { page: 'unavailable', filter: 'unavailable' };
}

async function auditPage(page, lang, allowed, navigation, permitted) {
  const path = query(controlAudit, { lang });
  const response = await page.goto(path);
  expect(response.status()).toBe(allowed ? 200 : 403);
  if (!allowed) return { page: 'refused' };
  await pageHeading(page, lang, ['Audyt', 'Audit']);
  await readNav(page, controlAudit, navigation, permitted);
  const fields = {
    request_id: randomUUID(), admin: randomUUID(),
    operation: 'world.list', target: 'sim-missing-world',
  };
  await submit(page.locator('main form[method=get]'), fields);
  await expect(page).toHaveURL(staffURL + query(controlAudit, { lang, ...fields }));
  await expect(page.locator('main section li')).toHaveText([local(lang, 'Niedostępne', 'Unavailable')]);
  await checkStatus(page, query(controlAudit, { lang, request_id: 'invalid-id' }), 400);
  return { page: 'unavailable', filter: 'unavailable' };
}

async function inspectRole(page, lang, role, grants, info) {
  const panel = await page.goto(query('/admin', { lang }));
  expect(panel.status(), 'Staff home status after MFA').toBe(200);
  await pageHeading(page, lang, ['Panel zespołu', 'Staff panel']);
  await expect(page.locator('main form[method=post]')).toHaveCount(0);
  const matrix = { '/admin': { page: 'allowed' } };
  const navigation = { '/admin': await navPaths(page) };
  try {
    for (const path of protectedPages) {
      await checkStatus(page, path, 403);
      matrix[path] = { page: 'refused' };
    }
    const readsPolicy = grants.includes('game.ops.read');
    await checkStatus(page, '/admin/console/access', readsPolicy ? 200 : 403);
    matrix['/admin/console/access'] = { page: readsPolicy ? 'allowed' : 'refused' };
    for (const path of ['/admin/world', `/admin/${lang}/bazaar`]) {
      // Both routers are unmounted when their feature flags are disabled.
      const status = (await get(page.request, path, 10_000, staffURL)).status();
      expect([403, 404], path).toContain(status);
      matrix[path] = { page: status === 403 ? 'refused' : 'unavailable' };
    }
    for (const entry of ops) {
      matrix[entry.path] = await test.step(entry.path, () => opsPage(page, lang, entry, grants, navigation));
    }
    for (const entry of analytics) {
      const path = '/admin/analytics' + entry[0];
      matrix[path] = await test.step(path, () => analyticsPage(page, lang, entry,
        grants.includes('game.analytics.player'), navigation));
    }
    const lookup = grants.includes('game.player.read');
    const audit = grants.includes('game.audit.read');
    const permitted = [lookup && controlPlayers, audit && controlAudit].filter(Boolean);
    matrix[controlPlayers] = await playerLookup(page, lang, lookup, navigation, permitted);
    matrix[controlAudit] = await auditPage(page, lang, audit, navigation, permitted);
  } finally {
    await info.attach('role-page-matrix', {
      body: JSON.stringify({ role, matrix, navigation }, null, 2),
      contentType: 'application/json',
    });
  }
}

for (const [role, grants] of Object.entries(roles)) {
  test(`${role} staff navigation, pages and filters`, async ({ page }, info) => {
    const { lang } = info.project.metadata;
    await mailReady(page.request);
    // Keep resets and authenticator time steps serialized across projects.
    await withStagingLock('staff', async () => {
      await authenticateStaff(page, lang, role);
      await inspectRole(page, lang, role, grants, info);
    });
  });
}
