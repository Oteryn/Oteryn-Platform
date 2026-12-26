import {spawnSync} from 'node:child_process';
import {readFile} from 'node:fs/promises';
import {fileURLToPath} from 'node:url';
import {testWithIsolatedSource as test, expect} from '../fixtures.mjs';
import {csrfRejected, isolatedClientSourceHeaders, submit} from '../helpers.mjs';
import {run as withPortal} from '../api/harness.mjs';
import {query, seededAccount, seededLogin, seededStaff} from '../staff-rbac-helpers.mjs';

const shell = '#portal-header, #podglad-konta, footer.foot';
const unavailableReads = new Set([
  'online', 'rankings/experience', 'guilds', 'houses', 'deaths', 'wiki', 'wiki/creatures',
  'atlas', 'atlas/delivery', 'atlas/bestiary', 'wiki/places', 'stats/guilds', 'stats/rankings/yesterday',
  'account/dashboard', 'account/journal/reports', 'account/game-logins', 'pass',
]);

async function crawlShell(page, lang, { signedIn = false } = {}) {
  const targets = await page.locator(shell).locator('a[href]').evaluateAll(anchors => anchors.map(link => ({
    url: link.href, label: link.textContent.trim() || link.getAttribute('aria-label'),
  })));
  const current = new URL(page.url());
  const visited = new Set();
  const sourceHeaders = isolatedClientSourceHeaders();
  for (const {url, label} of targets) {
    const target = new URL(url);
    if (target.origin !== current.origin || visited.has(url)) continue;
    visited.add(url);
    expect(label, url).toBeTruthy();
    if (target.pathname === current.pathname && target.search === current.search && target.hash) {
      expect(await page.locator(`[id="${target.hash.slice(1)}"]`).count(), url).toBe(1);
      continue;
    }
    const section = target.pathname.replace(`/${lang}/`, '');
    const exportRequiresSudo = signedIn && section === 'account/privacy/export';
    const response = await page.request.get(url, {
      headers: {...sourceHeaders, accept: 'text/html'}, ...(exportRequiresSudo ? {maxRedirects: 0} : {}),
    });
    expect(new URL(response.url()).origin, url).toBe(current.origin);
    // Guests reach a sign-in page before Bestiary reads the Game character feed.
    const unavailable = unavailableReads.has(section) && (section !== 'atlas/bestiary' || signedIn);
    const expectedStatus = exportRequiresSudo ? 303 : unavailable ? 503 : 200;
    expect(response.status(), url).toBe(expectedStatus);
    if (exportRequiresSudo) expect(response.headers().location).toBe(`/${lang}/account/sudo?return_to=export`);
    if (target.hash) {
      expect(await response.text(), url).toContain(`id="${target.hash.slice(1)}"`);
    }
    if (response.status() === 503) {
      expect(response.headers()['cache-control'], url).toContain('no-store');
      expect(await response.text(), url).toContain('id="portal-header"');
    }
  }
}

async function openNav(page, info) {
  if (info.project.use.viewport.width === 390) {
    await page.locator('.om-fallback-menu > summary').click();
  }
}

test('guest, player and staff can follow the localized portal navigation', async ({page, browser}, info) => {
  test.setTimeout(180_000);
  const lang = info.project.metadata.locale;
  const route = suffix => `/${lang}/${suffix}`;
  // The local league producer publishes its initial snapshot after the listener starts.
  await expect.poll(async () => (await page.request.get(route('league'))).status(), {
    timeout: 30_000,
  }).toBe(200);
  expect((await page.goto(route('news'))).status()).toBe(200);
  await openNav(page, info);
  await page.locator(`#portal-navigation a[href="${route('start')}"]`).click();
  await expect(page).toHaveURL(route('start'));
  await expect(page.locator('html')).toHaveAttribute('lang', lang);
  await expect(page.locator('#jak-zaczac')).toBeVisible();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  await expect(page.locator(`a[href="${route('account/privacy/export')}"]`)).toHaveCount(0);
  await expect(page.locator(`a[href="${route('atlas/places')}"]`)).toHaveCount(0);
  await expect(page.locator(`a[href="${route('pass')}"]`)).toHaveCount(0);
  await expect(page.locator(`#portal-navigation a[href="${route('bazaar')}"]`)).toHaveCount(1);
  await page.locator(`#jak-zaczac a[href="${route('download')}"]`).click();
  await expect(page).toHaveURL(route('download'));
  await expect(page.locator('main h1')).toHaveText(lang === 'pl' ? 'Pobierz klienta' : 'Client downloads');
  await expect(page.locator('main a[href^="https://downloads.oteryn.com"]')).toHaveCount(0);
  await crawlShell(page, lang);
  for (const [legacy, canonical] of [['/getting-started', '/pl/start'], ['/download', '/pl/download']]) {
    const response = await page.request.get(legacy);
    expect(response.status(), legacy).toBe(200);
    expect(new URL(response.url()).pathname).toBe(canonical);
  }
  expect((await page.request.get(route('download/unknown-channel'))).status()).toBe(404);
  expect((await page.request.get(route('account/privacy/export'), {maxRedirects: 0})).headers().location).toBe(route('login'));

  const player = await seededAccount(lang);
  await seededLogin(page, lang, player);
  const exportChallenge = await page.request.get(route('account/privacy/export'), {maxRedirects: 0});
  expect(exportChallenge.status()).toBe(303);
  expect(exportChallenge.headers().location).toBe(`${route('account/sudo')}?return_to=export`);
  await page.goto(route('start'));
  await crawlShell(page, lang, { signedIn: true });
  await openNav(page, info);
  const menu = page.locator('.om-fallback-account');
  await menu.locator('summary').click();
  for (const suffix of ['mfa', 'account/security/email', 'account/consents', 'account/privacy/export', 'account/badges', 'account/bazaar']) {
    await expect(menu.locator(`a[href="${route(suffix)}"]`)).toBeVisible();
  }
  await menu.locator(`a[href="${route('mfa')}"]`).click();
  await expect(page).toHaveURL(route('mfa'));
  await expect(page.locator('main form[action$="/mfa/enroll"]')).toBeVisible();
  await page.goto(route('start'));
  await openNav(page, info);
  await menu.locator('summary').click();
  await menu.locator(`a[href="${route('account/privacy/export')}"]`).click();
  await expect(page).toHaveURL(`${route('account/sudo')}?return_to=export`);
  await csrfRejected(page, page.url(), {current_password: player.password});
  await submit(page, 'main form', {current_password: 'incorrect test password'});
  await expect(page).toHaveURL(`${route('account/sudo')}?return_to=export`);
  await expect(page.locator('main [role="alert"]')).toBeVisible();
  await submit(page, 'main form', {current_password: player.password});
  await expect(page).toHaveURL(route('account/privacy/export'));
  await csrfRejected(page, page.url());
  const exportReady = page.waitForEvent('download');
  await page.locator('main form button[type=submit]:not([formaction])').click();
  const exported = await exportReady;
  expect(exported.suggestedFilename()).toBe('account-data.json');
  expect(await exported.failure()).toBeNull();
  const exportData = JSON.parse(await readFile(await exported.path(), 'utf8'));
  expect(exportData.account.email).toBe(player.email);
  expect((await page.request.get('/admin/roles', {maxRedirects: 0})).status()).toBe(403);

  const staff = await browser.newContext({
    baseURL: new URL(page.url()).origin,
    ignoreHTTPSErrors: true,
    locale: lang,
    viewport: info.project.use.viewport,
  });
  try {
    const screen = await staff.newPage();
    await seededStaff(screen, lang, 'platform_admin');
    expect((await screen.goto(`/admin?lang=${lang}`)).status()).toBe(200);
    const roles = screen.locator(`main a[href="/admin/roles?lang=${lang}"]`).first();
    await expect(roles).toBeVisible();
    await roles.click();
    await expect(screen).toHaveURL(/\/admin\/roles/);
    await screen.goto(route('start'));
    await crawlShell(screen, lang, { signedIn: true });
  } finally {
    await staff.close();
  }
});

test('flag-disabled destinations stay out of guest and player navigation', async ({page}, info) => {
  test.setTimeout(180_000);
  const lang = info.project.metadata.locale;
  await isolatedPortal(info, {
    OTERYN_BAZAAR_ENABLED: 'false',
    OTERYN_DOWNLOADS_ENABLED: 'false',
    OTERYN_ACCOUNT_OVERVIEW_ENABLED: 'false',
    OTERYN_ACCOUNT_MFA: 'false',
    OTERYN_ACCOUNT_EMAIL_CHANGE: 'false',
    OTERYN_ACCOUNT_EXPORT_ENABLED: 'false',
  }, async portal => {
    const route = suffix => `${portal.origin}/${lang}/${suffix}`;
    expect((await page.goto(route('start'))).status()).toBe(200);
    for (const suffix of ['bazaar', 'download']) {
      await expect(page.locator(`a[href="/${lang}/${suffix}"]`)).toHaveCount(0);
    }
    expect((await page.request.get(route('download'))).status()).toBe(404);
    await loginOnPortal(page, portal, lang);
    expect((await page.goto(route('start'))).status()).toBe(200);
    await openNav(page, info);
    const menu = page.locator('.om-fallback-account');
    await menu.locator('summary').click();
    for (const path of ['/account', ...['account/bazaar', 'mfa', 'account/security/email', 'account/privacy/export'].map(suffix => `/${lang}/${suffix}`)]) {
      await expect(menu.locator(`a[href="${path}"]`)).toHaveCount(0);
    }
  });
});

async function isolatedPortal(info, portalOptions, exercise) {
  const port = 18900 + info.parallelIndex * 10;
  await withPortal({
    harnessEnv: {
      PORTAL_E2E_HTTP_PORT: String(port),
      PORTAL_E2E_INTERNAL_PORT: String(port + 1),
      PORTAL_E2E_ADMISSION_PORT: String(port + 2),
      PORTAL_E2E_GATEWAY_PORT: String(port + 3),
      PORTAL_API_NATIVE_PORT: String(port + 4),
      PORTAL_API_SMTP_PORT: String(port + 5),
      PORTAL_E2E_KEEP_DATABASE: '0',
    },
    portalOptions,
  }, exercise);
}

async function loginOnPortal(page, portal, lang) {
  // The isolated harness supplies its own account and origin.
  const target = `${portal.origin}/${lang}/login`;
  expect((await page.goto(target)).status()).toBe(200);
  const form = page.locator('main form');
  await form.locator('[name="email"]').fill(portal.account.email);
  await form.locator('[name="password"]').fill(portal.account.password);
  await form.locator('button[type="submit"]').click();
  await expect(page).toHaveURL(`${portal.origin}/${lang}/`);
}

test('i18n-parity preserves the destination and localizes the download entry', async ({page}, info) => {
  const lang = info.project.metadata.locale;
  const other = lang === 'pl' ? 'en' : 'pl';
  const labels = {en: 'Client downloads', pl: 'Pobierz klienta'};
  expect((await page.goto(`/${lang}/download`)).status()).toBe(200);
  await expect(page.locator('main h1')).toHaveText(labels[lang]);
  await page.locator(`footer .foot-langs a[hreflang="${other}"]`).click();
  await expect(page).toHaveURL(`/${other}/download`);
  await expect(page.locator('html')).toHaveAttribute('lang', other);
  await expect(page.locator('main h1')).toHaveText(labels[other]);
});

test('the guide opens a signed stable client release', async ({page}, info) => {
  test.setTimeout(180_000);
  const lang = info.project.metadata.locale;
  await isolatedPortal(info, {OTERYN_DOWNLOADS_ENABLED: 'true'}, async portal => {
    const [actor] = await query(
      "INSERT INTO account_roles(account_id, role_id) SELECT a.id, r.id FROM accounts a CROSS JOIN roles r WHERE a.email=$1 AND r.key='platform_admin' RETURNING account_id",
      [portal.account.email], portal.databaseURL,
    );
    const bundle = fileURLToPath(new URL('../../crates/downloads/tests/fixtures/origin-v1/stable', import.meta.url));
    const published = spawnSync(
      process.env.PORTAL_E2E_BINARY,
      ['downloads-publish', '--channel', 'stable', '--actor', actor.account_id, '--dir', bundle],
      {env: {...process.env, OTERYN_DATABASE_URL: portal.databaseURL,
        OTERYN_DOWNLOADS_ENABLED: 'true', OTERYN_DOWNLOADS_ROOT_STABLE: `${bundle}/metadata/1.root.json`}},
    );
    expect(published.status, 'the signed stable bundle was published').toBe(0);
    const start = `${portal.origin}/${lang}/start`;
    expect((await page.goto(start)).status()).toBe(200);
    await page.locator(`#jak-zaczac a[href="/${lang}/download"]`).click();
    await page.locator(`main a[href="/${lang}/download/stable"]`).click();
    await expect(page).toHaveURL(`${portal.origin}/${lang}/download/stable`);
    const artifact = `/${lang}/download/stable/rel-a/windows/x86_64`;
    const digest = 'bc4a71180870f7945155fbb02f4b0a2e3faa2a62d6d31b7039013055ed19869a';
    const link = page.locator('main').getByRole('link', {name: 'Windows (x86_64)'});
    await expect(link).toHaveAttribute('href', artifact);
    await expect(page.locator('main code')).toHaveText(digest);
    await expect(page.locator('main')).toContainText(lang === 'pl' ? 'Rozmiar pliku 7 B' : 'Download size 7 bytes');
    const redirect = await page.request.get(new URL(artifact, portal.origin).href, {maxRedirects: 0});
    expect(redirect.status()).toBe(307);
    expect(redirect.headers()['cache-control']).toBe('no-store');
    expect(redirect.headers().location).toBe(
      `https://downloads.oteryn.com/updates/stable/targets/channels/stable/releases/rel-a/windows/x86_64/${digest}.client.zip`,
    );
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
    const legacy = await page.request.get(`${portal.origin}/download/stable`);
    expect(legacy.status()).toBe(200);
    expect(new URL(legacy.url()).pathname).toBe('/pl/download/stable');
    expect((await page.request.get(`${portal.origin}/${lang}/download/beta`)).status()).toBe(404);

    await seedReleaseState(portal, 2, false);
    for (const suffix of ['download', 'download/stable']) {
      const response = await page.request.get(`${portal.origin}/${lang}/${suffix}`, {headers: {accept: 'text/html'}});
      expect(response.status()).toBe(503);
      expect(response.headers()['cache-control']).toBe('no-store');
    }

    await seedReleaseState(portal, 3, true);
    expect((await page.request.get(`${portal.origin}/${lang}/download/stable`)).status()).toBe(404);
  });
});

async function seedReleaseState(portal, revision, expired) {
  const [channel] = await query(`
    WITH fixture AS (
      INSERT INTO client_releases (
        id, channel_id, policy_revision, release_id, release_sequence, version_display,
        policy, policy_file, metadata, versions, artifacts, expires_at, published_by
      )
      SELECT gen_random_uuid(), r.channel_id, $1, r.release_id, r.release_sequence,
        r.version_display, r.policy, r.policy_file, r.metadata, r.versions,
        CASE WHEN $2 THEN r.artifacts ELSE '{}'::jsonb END,
        CASE WHEN $2 THEN now() ELSE r.expires_at END, r.published_by
      FROM client_releases r JOIN client_channels c ON c.id = r.channel_id
      WHERE c.name = 'stable' AND r.policy_revision = 1
      RETURNING id, channel_id
    )
    UPDATE client_channels c SET active_publication_id = fixture.id
    FROM fixture WHERE c.id = fixture.channel_id RETURNING c.name
  `, [revision, expired], portal.databaseURL);
  expect(channel?.name).toBe('stable');
}

test('independent player pages hide links and resources for disabled features', async ({page}, info) => {
  test.setTimeout(180_000);
  const lang = info.project.metadata.locale;
  await isolatedPortal(info, {
    OTERYN_ATLAS_ENABLED: 'false',
    OTERYN_ATLAS_BESTIARY_ENABLED: 'false',
    OTERYN_ATLAS_DELIVERY_ENABLED: 'false',
    OTERYN_JOURNAL_REPORTS_ENABLED: 'false',
    OTERYN_PLAYERDATA_GAME_LOGIN_HISTORY_ENABLED: 'false',
    OTERYN_PLAYERDATA_PROGRESS_READ_ENABLED: 'true',
    OTERYN_PLAYERDATA_PLACES_AGGREGATE: 'true',
    PORTAL_WIKI_ENTITIES_ENABLED: 'false',
    PORTAL_WIKI_PLACES_ENABLED: 'false',
  }, async portal => {
    const route = suffix => `${portal.origin}/${lang}/${suffix}`;
    const href = suffix => `/${lang}/${suffix}`;
    const bestiary = 'atlas/bestiary';
    const reports = 'account/journal/reports';
    const logins = 'account/game-logins';
    const hidden = suffix => expect(page.locator(`a[href="${href(suffix)}"]`)).toHaveCount(0);

    expect((await page.goto(route('search'))).status()).toBe(200);
    for (const suffix of ['atlas', 'atlas/delivery', 'wiki/places']) await hidden(suffix);
    await expect(page.locator('select[name=kind] option[value=world]')).toHaveCount(0);
    expect((await page.request.get(route('search?kind=world&q=dragon'))).status()).toBe(503);
    expect((await page.request.get(route('atlas'))).status()).toBe(404);
    expect((await page.goto(route(bestiary))).status()).toBe(200);
    await expect(page.locator(`main a[href="${href('login')}"]`)).toBeVisible();
    await hidden('wiki/places');
    expect((await page.goto(route('wiki/places'))).status()).toBe(503);
    expect((await page.goto(route('atlas/delivery'))).status()).toBe(404);
    await expect(page.locator('link[href="/atlas/delivery.css"]')).toHaveCount(0);
    expect((await page.request.get(`${portal.origin}/atlas/delivery.css`)).status()).toBe(404);

    await loginOnPortal(page, portal, lang);
    expect((await page.goto(route('account/journal'))).status()).toBe(200);
    await hidden(logins);
    expect((await page.request.get(route(logins))).status()).toBe(503);
    const note = `${reports}/weekly-note`;
    expect((await page.goto(route(note))).status()).toBe(200);
    await expect(page.locator('main a[href="../reports"]')).toHaveCount(0);
    await expect(page.locator('main textarea[name=body]')).toBeVisible();
    expect((await page.request.get(route(reports))).status()).toBe(503);
    await csrfRejected(page, route(note), {body: 'Must not save'});
    const fields = await page.locator('main form:has(textarea[name=body])').evaluate(
      form => Object.fromEntries(new FormData(form)),
    );
    const save = body => page.request.post(route(note), {
      form: { ...fields, body }, headers: { origin: portal.origin }, maxRedirects: 0,
    });
    const invalid = await save('a'.repeat(4001));
    expect(invalid.status()).toBe(422);
    expect(await invalid.text()).not.toContain('href="../reports"');
    expect((await save('A standalone weekly note')).status()).toBe(303);
    const exported = await page.request.get(route(`${note}/export`));
    expect(exported.status()).toBe(200);
    expect(await exported.json()).toEqual([expect.objectContaining({ body: 'A standalone weekly note' })]);
    expect((await page.goto(route('atlas/places'))).status()).toBe(200);
    await hidden('atlas');
    await expect(page.locator('form[action$="/places/participation"]')).toBeVisible();
  });
});
