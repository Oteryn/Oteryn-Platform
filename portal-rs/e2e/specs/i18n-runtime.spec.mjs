import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { test, expect } from '../fixtures.mjs';
import * as OTPAuth from 'otpauth';
import { login, pool, seedPasswordRange, submit, waitForWikiBudget } from '../helpers.mjs';
import { loginWithRecoveryCode, query } from '../staff-rbac-helpers.mjs';
import { seedPlayer, signInPlayer, withFreshCommercePortal } from '../commerce-helpers.mjs';
import { publishEmptyFixturePortfolio, publishFixturePortfolio, uuid7 } from '../game-sim-helpers.mjs';
import { staffLogin } from '../staff-login.mjs';

const platformDownloadRoute = '/{lang}/download/{platform}';
const promotionRoute = '/{lang}/account/bazaar/{listing}/promote';
const collectionRoutes = [
  { route: '/{lang}/collection/{character}', warmStatus: 200 },
  // A portfolio does not supply the Game sprite projection.
  { route: '/{lang}/collection/{character}/cards/{id}/image', warmStatus: 503 },
];

const read = name => JSON.parse(fs.readFileSync(new URL(`../${name}.json`, import.meta.url), 'utf8'));
const routeKey = route => route.replaceAll('{locale}', '{lang}').replace(/^\/\{code\}/u, '/{lang}')
  .replaceAll('{DISABLE_PATH}', '/mfa/disable');
const adm2GetRoutes = [
  // The harness signs in with platform_admin and no Game or integrity grants.
  ['/console/commands', 403],
  ['/console/commands/history', 403],
  ['/console/commands/typed', 403],
  ['/console/commands/step-up', 200, '/console/commands/step-up?request_id={id}'],
  ['/console/commands/{id}', 404],
  ['/console/integrity/commands', 403],
  ['/console/integrity', 403],
  ['/console/integrity/accounts/{id}', 403],
  ['/console/integrity/alerts', 403],
  ['/console/integrity/cases/{id}', 403],
  ['/console/integrity/rules', 403],
  ['/console/integrity/rules/{id}', 403],
  ['/console/integrity/watchlist', 403],
  // OTERYN_ADMIN_INTEGRITY_FLAGS is off in the harness, so the flags page is not routed.
  ['/console/integrity/flags', 404],
  // PORTAL_ADMIN_ANALYTICS_OVERVIEW_ENABLED is off in the harness, so the overview is not routed.
  ['/console/analytics/overview', 404],
  ['/console/analytics/overview.css', 404],
  ['/console/reports/{report}', 403, '/console/reports/metrics'],
  ['/admin/console/capabilities', 403],
  ['/admin/console/world-ops.js', 200],
  ['/{lang}/admin/console/approvals', 200],
  ['/{lang}/admin/console/characters/{world_id}/{character_id}', 403, '/{lang}/admin/console/characters/world-a/42'],
  ['/{lang}/admin/console/worlds', 403],
  ['/{lang}/admin/console/worlds/{id}/ops', 403, '/{lang}/admin/console/worlds/world-a/ops'],
];
const routes = [...new Set([
  ...read('inventory').routes.filter(route => route.methods.includes('GET')).map(({ route }) => routeKey(route)),
  ...adm2GetRoutes.map(([route]) => route),
])];
const expectations = new Map(read('route-expectations').filter(row => row.method === 'GET')
  .map(row => [routeKey(row.route), { ...row, status: row.localeStatus ?? row.status }]));
const missingId = '019a541b-a000-7000-8000-000000000001';
for (const [route, status, target] of adm2GetRoutes) {
  expectations.set(route, { actor: 'staff', status, target });
}
// These routes are in the refreshed source inventory. The character families
// use cold or missing projections and the referral/checkout IDs do not exist.
for (const prefix of ['', '/{lang}']) {
  expectations.set(`${prefix}/characters/{name}/skills`, { actor: 'player', status: 503 });
  for (const family of ['achievements', 'equipment', 'outfit']) {
    expectations.set(`${prefix}/account/characters/{name}/${family}`, { actor: 'player', status: 404 });
  }
}
for (const [route, actor, status] of [
  ['/{lang}/account/referrals', 'player', 200],
  ['/{lang}/account/bazaar/activity', 'player', 200],
  ['/{lang}/referrals/{code}', 'player', 403],
  ['/admin/announcements', 'staff', 200],
  ['/admin/announcements/create', 'staff', 200],
  ['/admin/announcements/{id}/edit', 'staff', 404],
  ['/admin/charts/{file}', 'staff', 404],
  ['/admin/console/{title}', 'staff', 404],
  // The stock stack has no Game enforcement peers or pinned world import directory.
  ['/admin/console/enforcement', 'staff', 404],
  ['/{lang}/admin/moderation/enforcement/confirm', 'staff', 404],
  ['/admin/world/import', 'staff', 404],
  // These probes omit the OAuth return URL and the wiki sitemap page number.
  ['/mfa/oauth', 'anonymous', 400],
  ['/{lang}/mfa/oauth', 'anonymous', 400],
  ['/sitemap-wiki.xml', 'anonymous', 404],
  ['/wiki/{slug}', 'anonymous', 404],
  ['/denied', 'anonymous', 404],
  ['/invalid', 'anonymous', 404],
  ['/admin/support/tickets', 'staff', 200],
  ['/admin/support/tickets/{id}', 'staff', 404],
  ['/{lang}/faq', 'anonymous', 200],
  ['/{lang}/faq/{slug}', 'anonymous', 404],
  ['/{lang}/start', 'anonymous', 200],
  [platformDownloadRoute, 'anonymous', 404],
  ['/{lang}/account/security/native-devices', 'player', 200],
  ['/{lang}/email-change/recover', 'anonymous', 200],
  ['/mfa/disable', 'anonymous', 200],
  ['/{lang}/mfa/disable', 'anonymous', 200],
  ['/{lang}/download/{channel}', 'anonymous', 404],
  ['/{lang}/verify-email/correct', 'anonymous', 200],
  ['/oauth/challenge', 'anonymous', 404],
  ['/{lang}/account/journal/reminders', 'player', 404],
  ['/journal-reminders/worker.js', 'player', 404],
  ['/metrics', 'player', 404],
  ['/forgot-password', 'player', 200],
  ['/{lang}/shop/test-checkout/{intent}', 'player', 404],
  ['/{lang}/account/consents', 'player', 200],
  ['/{lang}/account/badges', 'player', 200],
  // This sweep publishes the player's roster. The sampled character is outside it.
  ['/{lang}/collection/{character}', 'player', 403],
  // The report form refuses a listing that does not exist.
  ['/{lang}/account/bazaar/{listing}/report', 'player', 404],
]) {
  expectations.set(route, { actor, status });
}
expectations.set('/admin/control/step-up', { actor: 'staff', status: 200,
  target: `/admin/control/step-up?request_id=${missingId}` });

// Use the audited browser access matrix for newly inventoried routes as well
// as the exact terminal responses already pinned by the route suite.
const browserBoundaries = new Map(read('authz/browser-boundaries')
  .filter(row => row.method === 'GET' && !row.profile)
  .map(row => [routeKey(row.path), row]));
for (const row of read('authz/protected-reads')) {
  const key = routeKey(row.path);
  if (!expectations.has(key)) expectations.set(key, { actor: 'player', status: row.status, target: row.target });
}
for (const row of read('authz/public-reads').filter(row => row.method === 'GET')) {
  const key = routeKey(row.path);
  if (!expectations.has(key)) expectations.set(key, { actor: 'anonymous', entryStatus: row.status, target: row.target });
}
const root = fileURLToPath(new URL('../../', import.meta.url));
const normalize = text => text.replace(/\s+/gu, ' ').trim();

function readMessages(source, locale, keys, labels) {
  for (const [, key, value] of source.matchAll(/^([\w-]+)[ \t]*=([^\n]*)$/gmu)) {
    keys.add(key);
    if (!/[{}]/u.test(value) && value.trim()) labels[locale].add(normalize(value));
  }
}

function catalogues(directory, keys, labels) {
  for (const entry of fs.readdirSync(directory, { withFileTypes: true })) {
    const filename = path.join(directory, entry.name);
    if (entry.isDirectory()) {
      catalogues(filename, keys, labels);
      continue;
    }
    const locale = /(?:^|[._])(pl|en)\.ftl$/u.exec(entry.name)?.[1];
    if (locale) {
      readMessages(fs.readFileSync(filename, 'utf8'), locale, keys, labels);
    } else if (/\.(html|rs)$/u.test(entry.name)) {
      const source = fs.readFileSync(filename, 'utf8');
      for (const [, first, a, b] of source.matchAll(/if\s+(?:lang|locale)\s*==\s*"(pl|en)"\s*\{\s*"([^"]*\\n[^"]*)"\s*\}\s*else\s*\{\s*"([^"]*\\n[^"]*)"\s*\}/gu)) {
        readMessages(a.replaceAll('\\n', '\n'), first, keys, labels);
        readMessages(b.replaceAll('\\n', '\n'), first === 'pl' ? 'en' : 'pl', keys, labels);
      }
      for (const [, locale, resource] of source.matchAll(/Locale::(?:Pl|En)\s*=>\s*\(\s*"(pl|en)"\s*,\s*"([^"]*\\n[^"]*)"/gu)) {
        readMessages(resource.replaceAll('\\n', '\n'), locale, keys, labels);
      }
      for (const [, first, a, b] of source.matchAll(/\{%\s*if\s+(?:chrome\.)?lang\s*==\s*"(pl|en)"\s*%\}([^{}<>]+)\{%\s*else\s*%\}([^{}<>]+)\{%\s*endif\s*%\}/gu)) {
        labels[first].add(normalize(a));
        labels[first === 'pl' ? 'en' : 'pl'].add(normalize(b));
      }
      for (const [, key] of source.matchAll(/\.(?:text|t|label)\(\s*"([a-z][a-z0-9_.-]+)"\s*\)/gu)) {
        keys.add(key);
      }
    }
  }
}

const keys = new Set();
const labels = { pl: new Set(), en: new Set() };
for (const directory of ['crates', 'templates', 'bin']) catalogues(path.join(root, directory), keys, labels);

// Most unavailable resources use the route probe's sample. Rows with a
// localeStatus use the dedicated samples below.
// A missing-resource response qualifies only if it actually renders a document.
function targetFor(route, locale) {
  if (route === '/{lang}/rankings/loyalty/{world}' || route === '/{lang}/worlds/{world}/uptime') {
    return route.replace('{lang}', locale).replace('{world}', 'invalid');
  }
  if (route === '/{lang}/download/{channel}/{build}/{platform}/{architecture}') {
    return `/${locale}/download/stable/${missingId}/windows/x86_64`;
  }
  if (route === '/admin/media' || route === '/admin/news/discussions') {
    return `${route}?lang=${locale}`;
  }
  return route.replaceAll('{lang}', locale)
    .replaceAll('{kind}', route.includes('stats/rankings') ? 'yesterday' : route.includes('rankings') ? 'experience' : 'items')
    .replaceAll('{tab}', 'experience')
    .replaceAll('{platform}', 'windows')
    .replaceAll('{asset}', 'status.css')
    .replaceAll('{file}', 'not-a-chart.csv')
    .replaceAll('{slug}', route.startsWith('/admin/pages/') ? 'rules' : 'missing-e2e')
    .replace(/\{(?:floor|zoom|x|y)\}/gu, '0')
    .replace(/\{(?:name|slug|key|family|channel|filename|\*target)\}/gu, 'missing-e2e')
    .replace(/\{[^{}]+\}/gu, missingId);
}

async function assertLocale(page, locale, witness) {
  expect.soft(await page.locator('html').getAttribute('lang'), witness).toBe(locale);
  const strings = await page.evaluate(() => {
    const selectors = 'header, nav, footer, a[href="#main"], main h1, main h2, main h3, main label, main button, main option, main legend, main th, main dt, main [role=status]';
    const strings = [document.title];
    for (const node of document.querySelectorAll(selectors)) {
      const walker = document.createTreeWalker(node, NodeFilter.SHOW_TEXT);
      for (let text = walker.nextNode(); text; text = walker.nextNode()) {
        if (!text.parentElement.closest('code, time, [translate=no]')
            && text.parentElement.checkVisibility({ visibilityProperty: true })) strings.push(text.data);
      }
    }
    for (const element of document.querySelectorAll('[aria-label], [placeholder], [data-close-label], img[alt]')) {
      if (!element.checkVisibility({ visibilityProperty: true })) continue;
      for (const attribute of ['aria-label', 'placeholder', 'data-close-label', 'alt']) {
        if (element.hasAttribute(attribute)) strings.push(element.getAttribute(attribute));
      }
    }
    return [...new Set(strings)];
  });
  const opposite = locale === 'en' ? 'pl' : 'en';
  for (const value of new Set(strings.map(normalize).filter(Boolean))) {
    // Single-word keys routinely coincide with valid product terms (e.g. Premium).
    const raw = /^[a-z][a-z0-9]*[-_.][a-z0-9_.-]+$/u.test(value) && keys.has(value);
    if (raw) expect.soft(raw, `${witness}: raw key in UI chrome: ${value}`).toBe(false);
    const foreign = labels[opposite].has(value) && !labels[locale].has(value)
      && value.split(' ').length >= 2;
    if (foreign) expect.soft(foreign, `${witness}: unexpected ${opposite} label ${JSON.stringify(value)}`).toBe(false);
  }
}

let playerContext;
let playerAccount;
let staffContext;
let warmPlayerContext;
let warmAccount;

function newLocaleContext(browser, info) {
  return browser.newContext({
    locale: info.project.metadata.locale,
    viewport: info.project.use.viewport,
    baseURL: process.env.PORTAL_E2E_ORIGIN || 'https://localhost:18443',

  });
}

test.beforeAll(async ({ browser }, info) => {
  test.setTimeout(300_000);
  const locale = info.project.metadata.locale;
  playerContext = await newLocaleContext(browser, info);
  const player = await playerContext.newPage();
  playerAccount = await signInPlayer(player, locale);
  expect((await player.goto(`/${locale}/account/security`)).status()).toBe(200);
  await player.close();

  warmPlayerContext = await newLocaleContext(browser, info);
  const warm = await warmPlayerContext.newPage();
  warmAccount = await signInPlayer(warm, locale);
  // Sign-in can reach the home URL while Chromium is still loading its
  // images. Keep the page alive until those requests have settled so
  // Playwright can deliver their raw headers to the ledger.
  await warm.waitForLoadState('networkidle');
  await warm.close();
});

async function provisionStaff(browser, info) {
  const locale = info.project.metadata.locale;
  staffContext = await newLocaleContext(browser, info);
  const staff = await staffContext.newPage();
  const account = await seedPlayer(locale);
  await query("INSERT INTO account_roles(account_id,role_id) SELECT a.id,r.id FROM accounts a CROSS JOIN roles r WHERE a.email=$1 AND r.key='platform_admin'", [account.email]);
  await login(staff, locale, account);
  expect((await staff.goto(`/admin?lang=${locale}`)).status()).toBe(403);
  await staff.goto(`/${locale}/mfa`);
  await submit(staff, 'form[action$="/mfa/enroll"]', { password: account.password });
  const totp = new OTPAuth.TOTP({
    secret: await staff.locator('main .op-prose').innerText(), algorithm: 'SHA1', digits: 6, period: 30,
  });
  await submit(staff, 'form[action$="/mfa/confirm"]', { password: account.password, code: totp.generate() });
  const code = staff.locator('textarea[readonly]').first();
  await expect(code).toBeVisible();
  await loginWithRecoveryCode(staff, locale, account, await code.inputValue());
  expect((await staff.goto(`/admin?lang=${locale}`)).status()).toBe(200);

  return staff;
}

async function publishWarmPortfolio(page, locale) {
  // Publish through the existing local Game producer and private LCFA transport.
  const { id: seller } = await seedPlayer(locale);
  const { id: buyer } = warmAccount;
  const sellerCharacter = uuid7();
  const buyerCharacter = uuid7();
  const publication = await page.request.post('/__bazaar_game/seed', {
    data: {
      seller, buyer, kind: 'character', asset_id: sellerCharacter,
      seller_character_id: sellerCharacter, buyer_character_id: buyerCharacter,
    },
  });
  expect(publication.status()).toBe(201);
  const [character] = await query(
    `SELECT c.character_id AS id, c.account_id AS account, c.world_id AS world, c.name,
            s.projection_epoch AS epoch, s.projection_revision AS revision
     FROM account_characters c JOIN account_character_snapshots s USING (account_id)
     WHERE c.account_id=$1 AND c.character_id=$2`,
    [buyer, buyerCharacter],
  );
  return character;
}

test.afterAll(async () => {
  await staffContext?.close();
  await playerContext?.close();
  await warmPlayerContext?.close();
});

test('configured promotion stays unavailable and collection fixtures preserve cold and warm responses', async ({ browser }, info) => {
  test.setTimeout(240_000);
  const locale = info.project.metadata.locale;
  const listing = uuid7();
  const target = promotionRoute.replace('{lang}', locale).replace('{listing}', listing);
  const expected = expectations.get(promotionRoute);
  expect(expected?.actor).toBe('player');
  const witness = `player ${locale} ${promotionRoute}`;
  // This portal keeps promotions off. The enabled quote is exercised by
  // mutation/matrix.spec.mjs and postgres_promotion_router_binds_session_actor_and_path_listing.
  await withFreshCommercePortal(browser, locale, {
    OTERYN_BAZAAR_MODERATION: 'true',
    OTERYN_BAZAAR_PROMOTIONS: 'false',
  }, async (configuredPage, databaseURL, account) => {
    const db = pool(databaseURL);
    const revision = uuid7();
    try {
      await db.query(
        `INSERT INTO bazaar_listings
           (id, owner, kind, form, currency, price, accept_offers, state, ends_at)
         VALUES ($1, $2, 'item', 'auction', 'coins', 100, false, 'active', now()+interval '1 day')`,
        [listing, account.id],
      );
      expect((await configuredPage.goto(target)).status(), `${witness} (before fee revision)`).toBe(404);
      await assertLocale(configuredPage, locale, `${witness} (before fee revision)`);
      await db.query(
        `INSERT INTO bazaar_fee_revisions
           (id, actor, coin_bps, gold_bps, listing_fee, promotion_price, reason)
         VALUES ($1, $2, 1000, 250, 0, 100, 'Locale promotion fixture')`,
        [revision, account.id],
      );
    } finally {
      await db.end();
    }
    expect((await configuredPage.goto(target)).status(), `${witness} (after fee revision)`).toBe(404);
    await expect(configuredPage.locator('main input[name="fee_revision"]')).toHaveCount(0);
    await assertLocale(configuredPage, locale, `${witness} (after fee revision)`);
  });

  const coldContext = await newLocaleContext(browser, info);
  const cold = await coldContext.newPage();
  const warm = await warmPlayerContext.newPage();
  try {
    const coldAccount = await signInPlayer(cold, locale);
    expect(await query(
      'SELECT account_id FROM account_character_snapshots WHERE account_id=$1', [coldAccount.id],
    )).toEqual([]);
    const { id: character, account, world, epoch, revision } = await publishWarmPortfolio(warm, locale);
    // The existing-character fixture supplies the accepted custody cut as part of publication.
    expect(await query(
      `SELECT account_id, world_id, character_revision::text, from_projection_revision::text,
        to_projection_revision::text, projection_epoch::text, recovery_generation::text
       FROM pd_ownership_baselines WHERE character_id=$1`, [character],
    )).toEqual([{
      account_id: account, world_id: world, character_revision: '1',
      from_projection_revision: String(revision), to_projection_revision: String(revision),
      projection_epoch: String(epoch), recovery_generation: '3',
    }]);
    for (const { route, warmStatus } of collectionRoutes) {
      const path = targetFor(route.replace('{character}', character), locale);
      const coldResponse = await cold.goto(path);
      expect(coldResponse.status(), `${route} (cold ownership)`).toBe(503);
      expect(coldResponse.headers()['cache-control']).toContain('no-store');
      await assertLocale(cold, locale, `${route} (cold ownership)`);
      expect((await warm.goto(path)).status(), `${route} (warm ownership)`).toBe(warmStatus);
      await assertLocale(warm, locale, `${route} (warm ownership)`);
      if (warmStatus === 200) {
        const unknown = targetFor(route, locale);
        expect((await warm.goto(unknown)).status(), `${route} (unknown character)`).toBe(403);
        await assertLocale(warm, locale, `${route} (unknown character)`);
      }
    }
    await publishEmptyFixturePortfolio(coldAccount.id);
    for (const { route } of collectionRoutes) {
      const foreign = targetFor(route.replace('{character}', character), locale);
      expect((await cold.goto(foreign)).status(), `${route} (available roster, foreign character)`).toBe(403);
      await assertLocale(cold, locale, `${route} (available roster, foreign character)`);
    }
  } finally {
    await coldContext.close();
    await warm.close();
  }
});

test('locale parity across the GET route inventory', async ({ browser, page: anonymous }, info) => {
  test.setTimeout(1_200_000);
  // Exercise the real registration form with its required local abuse policy and corpus.
  await seedPasswordRange();
  const locale = info.project.metadata.locale;
  const player = await playerContext.newPage();
  const staff = await provisionStaff(browser, info);
  const warmPlayer = await warmPlayerContext.newPage();
  for (const page of [anonymous, player, staff, warmPlayer]) {
    await page.setExtraHTTPHeaders({ 'accept-language': locale });
  }
  // Stable publication is shared by the browser fixtures. Read its Windows
  // package independently of the HTTP response under test.
  const [{ available: windowsPublished }] = await query(`
    SELECT EXISTS (
      SELECT 1 FROM client_channels c JOIN client_releases r
        ON r.channel_id=c.id AND r.id=c.active_publication_id
      CROSS JOIN LATERAL jsonb_array_elements(convert_from(r.policy, 'UTF8')::jsonb->'artifacts') artifact
      WHERE c.name='stable' AND r.expires_at > now() AND artifact->>'platform'='windows'
    ) AS available`);
  const checked = new Map();
  try {
    for (const [actor, page] of [['anonymous', anonymous], ['player', player], ['staff', staff]]) {
      let documents = 0;
      for (const route of routes) {
        // The isolated fixture checks the configured route before and after fee insertion.
        if (actor === 'player' && route === promotionRoute) continue;
        const expected = expectations.get(route);
        const boundary = browserBoundaries.get(route);
        expect(expected ?? boundary, `GET inventory route requires a harness expectation: ${route}`).toBeDefined();
        const target = new URL(targetFor(expected?.target ?? route, locale), process.env.PORTAL_E2E_ORIGIN || 'https://localhost:18443');
        const witness = `${actor} ${locale} ${route}`;
        await test.step(witness, async () => {
          if (actor === 'player' && collectionRoutes.some(collection => collection.route === route)) {
            await publishFixturePortfolio(playerAccount.id);
          }
          if (actor === 'player' && route.endsWith('/account/characters/{name}/profile')) {
            const { name: ownedCharacter } = await publishWarmPortfolio(warmPlayer, locale);
            const profile = route.replace('{lang}', locale).replace('{name}', encodeURIComponent(ownedCharacter));
            const result = await warmPlayer.goto(profile, { waitUntil: 'domcontentloaded' });
            expect.soft(result.status(), witness).toBe(200);
            await assertLocale(warmPlayer, locale, `${witness} (owned character)`);
          }
          await waitForWikiBudget(target.href, 2);
          const options = { headers: { accept: 'text/html', 'accept-language': locale } };
          const entry = await page.request.get(target.href, { ...options, maxRedirects: 0 });
          let probe = entry;
          try {
            const status = entry.status();
            const redirect = status >= 300 && status < 400 && entry.headers().location;
            if (!expected && boundary && actor !== 'staff') {
              const access = actor === 'anonymous' ? 'guest' : 'player';
              expect.soft(status, witness).toBe(boundary[access]);
              const location = boundary[access + 'Location'];
              if (location) {
                expect.soft(entry.headers().location, witness).toBe(location === 'staff-login'
                  ? staffLogin('GET', target.pathname + target.search)
                  : location.replaceAll('{locale}', locale));
              }
            }
            if (actor === expected?.actor && expected.entryStatus !== undefined) {
              expect.soft(status, witness).toBe(expected.entryStatus);
            }
            if (actor !== expected?.actor) {
              const path = redirect && new URL(redirect, target.href).pathname;
              const loginGate = path && /^\/(?:pl\/|en\/)?(?:login|mfa\/(?:login|challenge))$/u.test(path);
              // The route itself is inaccessible to this actor. Its login
              // destination is independently inventoried for anonymous access.
              if (status === 401 || status === 403 || loginGate) return;
            }
            if (redirect) probe = await page.request.get(target.href, options);
            if (actor === expected?.actor && expected.status !== undefined) {
              expect.soft(probe.status(), witness).toBe(route === platformDownloadRoute && windowsPublished ? 200 : expected.status);
            }
            expect.soft(probe.status(), witness).not.toBe(429);
            expect.soft(probe.status() < 500 || probe.status() === 503, witness).toBe(true);
            if (!probe.headers()['content-type']?.startsWith('text/html')) return;
            // Widget fragments can be HTML without a document. Every full
            // document has a locale contract, including cold refusals.
            if (!/<html[\s>]/iu.test(await probe.text())) return;
            const response = await page.goto(target.href, { waitUntil: 'domcontentloaded' });
            expect.soft(response.status(), witness).toBe(probe.status());
            expect.soft(response.headers()['content-type'], witness).toMatch(/^text\/html/u);
            // The unprefixed events archive negotiates the requested language too.
            await assertLocale(page, locale, witness);
            documents++;
          } finally {
            if (probe !== entry) await probe.dispose();
            await entry.dispose();
          }
        });
      }
      checked.set(actor, documents);
      expect.soft(documents, `${actor} must reach HTML documents`).toBeGreaterThan(0);
    }
  } finally {
    await player.close();
    await staff.close();
    await warmPlayer.close();
    await info.attach('locale-documents', {
      body: JSON.stringify(Object.fromEntries(checked)), contentType: 'application/json',
    });
  }
});
