import {execFile} from 'node:child_process';
import {randomUUID} from 'node:crypto';
import {copyFile, mkdtemp, mkdir, readFile, rm, writeFile} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {join, resolve} from 'node:path';
import {promisify} from 'node:util';
import {readStaffFixture, runStaffSeed, startStaffConsoleHarness} from '../admin-agent.mjs';
import {test as base, expect} from '../fixtures.mjs';
import {login, password, submit} from '../helpers.mjs';
import {registerFixtureOrigin} from '../ledger/record.mjs';
import {fixtureDatabasePool} from '../local-database.mjs';
import {trustHarnessCa} from '../trust.mjs';

const exec = promisify(execFile);
const versionPage = '/admin/world';
const query = 'fixture.mineral-';
const mineralFile = new URL('../fixtures/wiki-pagination/items.json', import.meta.url);
const pinnedCatalog = new URL('../fixtures/query-catalog/', import.meta.url);
const catalog = JSON.parse(await readFile(mineralFile, 'utf8')).payload
  .map(({code}) => code).filter(code => code.startsWith(query));

async function startCatalogHarness(directory) {
  const binary = process.env.PORTAL_E2E_BINARY;
  if (!binary) throw new Error('The browser launcher must set PORTAL_E2E_BINARY');
  const wrapper = join(directory, 'portal.mjs');
  await writeFile(wrapper, `#!${process.execPath}
import { spawn } from 'node:child_process';
const env = {
  ...process.env,
  OTERYN_ACCOUNT_BADGES_ENABLED: 'true',
  OTERYN_WORLD_ENABLED: 'true',
  OTERYN_WORLD_ADMIN: 'true',
  PORTAL_WIKI_ENTITIES_ENABLED: 'true',
  OTERYN_WORLD_CATALOG_PUBLICATION_ENABLED: 'false',
};
const child = spawn(${JSON.stringify(resolve(binary))}, process.argv.slice(2), {env, stdio: 'inherit'});
for (const signal of ['SIGINT', 'SIGTERM']) process.on(signal, () => child.kill(signal));
child.on('exit', code => process.exit(code ?? 1));
`, {mode: 0o700});
  process.env.PORTAL_E2E_BINARY = wrapper;
  try {
    return await startStaffConsoleHarness(process.env.PORTAL_E2E_DATABASE_URL || process.env.OTERYN_DATABASE_URL);
  } finally {
    process.env.PORTAL_E2E_BINARY = binary;
  }
}

async function importCatalog(directory, binary, env, db) {
  // The existing seed CLI resolves its WorldStore fixture relative to cwd.
  // Overlay only items in this disposable directory and reuse the pinned schema.
  const fixture = join(directory, 'e2e/fixtures/query-catalog');
  await mkdir(join(fixture, 'content'), {recursive: true});
  const schema = 'tools/content-schema';
  await mkdir(join(fixture, schema), {recursive: true});
  await copyFile(new URL(`${schema}/envelope.schema.json`, pinnedCatalog), join(fixture, schema, 'envelope.schema.json'));
  for (const name of ['creatures.json', 'loot.json']) {
    await copyFile(new URL(`content/${name}`, pinnedCatalog), join(fixture, 'content', name));
  }
  await copyFile(mineralFile, join(fixture, 'content/items.json'));

  let imported;
  try {
    const {stdout} = await exec(binary, ['seed', 'query-catalog', '{}'], {cwd: directory, env});
    imported = JSON.parse(stdout);
  } catch (error) {
    throw new Error(`WorldStore catalogue seed failed (${error.code ?? 'invalid result'})`);
  }
  const {versionId} = imported;
  // The seed command grants visibility only to its original six entity keys.
  // Grant visibility to the additional publishable items in this version only.
  const {rowCount} = await db.query(`
    INSERT INTO world_visibility(kind, key, allowed)
    SELECT kind, key, true FROM world_entities
    WHERE version_id=$1 AND kind='Item' AND publishable AND key=ANY($2::text[])
  `, [versionId, catalog]);
  expect(rowCount).toBe(catalog.length);
  return versionId;
}

const test = base.extend({
  platform: [async ({}, use) => {
    const directory = await mkdtemp(join(tmpdir(), 'portal-e2e-platform-ledger-'));
    try {
      const harness = await startCatalogHarness(directory);
      try {
        const {settings, env, seedBinary} = readStaffFixture(harness.out);
        const db = fixtureDatabasePool(env.OTERYN_DATABASE_URL);
        const unregister = registerFixtureOrigin(settings.origin, db);
        const releaseCa = trustHarnessCa(settings.caFile);
        try {
          const versionId = await importCatalog(directory, seedBinary, env, db);
          const database = new URL(env.OTERYN_DATABASE_URL);
          database.searchParams.delete('hostaddr');
          await use({
            origin: settings.origin, versionId, db, database: database.href,
            seed: (entity, input) => runStaffSeed(seedBinary, env, entity, input),
          });
        } finally {
          releaseCa();
          unregister();
          await db.end();
        }
      } finally {
        await harness.close();
      }
    } finally {
      await rm(directory, {recursive: true, force: true});
    }
  }, {scope: 'worker'}],
  browser: [async ({playwright, browserName, launchOptions, platform: _platform}, use) => {
    const browser = await playwright[browserName].launch(launchOptions);
    try {
      await use(browser);
    } finally {
      await browser.close();
    }
  }, {scope: 'worker'}],
  baseURL: async ({platform}, use) => use(platform.origin),
});

async function signIn(page, platform, lang, role, grant) {
  const account = {email: `ledger-${randomUUID()}@staging.invalid`, password: password(), locale: lang};
  const {accountId} = await platform.seed('account', {...account, role});
  if (grant) await grant(accountId);
  const mfa = role ? await platform.seed('account-mfa', {accountId, password: account.password}) : null;
  await login(page, lang, account, platform.database);
  if (mfa) {
    await expect(page).toHaveURL(/\/mfa\/challenge/);
    await submit(page, 'main form', {code: mfa.recoveryCodes[0]});
  }
  await expect(page).toHaveURL(new URL(`/${lang}/`, platform.origin).href);
  return accountId;
}

async function submitForm(form, method, matches) {
  const [response] = await Promise.all([
    form.page().waitForResponse(reply => reply.request().isNavigationRequest()
      && reply.request().method() === method && matches(new URL(reply.url()))),
    form.getByRole('button').click(),
  ]);
  return response;
}

for (const localized of [false, true]) {
  test(`a player saves an account-age badge on the ${localized ? 'localized' : 'unprefixed'} form @i18n @layout`, async ({page, platform}, info) => {
    const lang = info.project.metadata.locale;
    const accountId = await signIn(page, platform, lang);
    const alias = '/account/badges';
    const canonical = `/${lang}${alias}`;
    const path = localized ? canonical : alias;
    expect((await page.goto(path)).status()).toBe(200);
    await expect(page.locator('html')).toHaveAttribute('lang', lang);
    const form = page.locator('main form[method=post]');
    const badge = form.locator('input[name=badge][value=account-age]');
    await expect(badge).not.toBeChecked();
    await badge.check();
    const saved = await submitForm(form, 'POST', url => url.pathname === path);
    expect(saved.status()).toBe(303);
    expect(saved.headers().location).toBe(canonical);
    await expect(page).toHaveURL(new URL(canonical, platform.origin).href);
    await expect(badge).toBeChecked();
    expect((await platform.db.query(
      'SELECT badge_keys, profile_id FROM account_badge_selections WHERE account_id=$1', [accountId],
    )).rows).toEqual([{badge_keys: ['account-age'], profile_id: null}]);
  });
}

for (const route of ['/wiki', '/wiki/search', '/wiki/items']) {
  for (const localized of [false, true]) {
    test(`Wiki next page preserves a search on ${localized ? 'localized ' : ''}${route} @i18n @layout`, async ({page}, info) => {
      const lang = info.project.metadata.locale;
      const path = localized ? `/${lang}${route}` : route;
      const response = await page.goto(`${path}?${new URLSearchParams({q: query})}`);
      expect(response.status()).toBe(200);
      await expect(page.locator('html')).toHaveAttribute('lang', lang);
      const entries = page.locator('main article h2');
      await expect(entries).toHaveText(catalog.slice(0, 24));
      const next = page.locator('main form').filter({has: page.locator('input[name=page][value="2"]')});
      await expect(next.getByRole('button')).toHaveText(lang === 'pl' ? 'Następna strona' : 'Next page');
      const nextPage = await submitForm(next, 'GET', url => url.pathname === path && url.searchParams.get('page') === '2');
      expect(nextPage.status()).toBe(200);
      expect(new URL(nextPage.url()).searchParams.get('q')).toBe(query);
      await expect(entries).toHaveText(catalog.slice(24));
      await expect(page.locator('main form input[name=page]')).toHaveCount(0);
    });
  }
}

test('staff changes imported World visibility and read-only staff is refused @i18n @layout', async ({page, browser, platform}, info) => {
  const lang = info.project.metadata.locale;
  const {origin, versionId, db} = platform;
  const actor = await signIn(page, platform, lang, 'platform_admin');
  const target = 'fixture.alpha';
  const worldRow = page.locator('main article').filter({
    has: page.getByRole('heading', {name: `Item / ${target}`, exact: true}),
  });
  const visibility = worldRow.locator('form[method=post]').filter({
    has: page.locator('input[name=action][value=visibility]'),
  });
  const allowed = visibility.locator('select[name=allowed]');
  const inspect = async () => {
    expect((await page.goto(versionPage)).status()).toBe(200);
    await expect(page.locator('html')).toHaveAttribute('lang', lang);
    const picker = page.locator('main form[method=get][action="/admin/world"]');
    await picker.locator('select[name=version]').selectOption(versionId);
    const selected = await submitForm(picker, 'GET', url => url.pathname === versionPage
      && url.searchParams.get('version') === versionId);
    expect(selected.status()).toBe(200);
    await expect(visibility.locator('input[name=version]')).toHaveValue(versionId);
  };

  await inspect();
  await expect(allowed).toHaveValue('true');
  await allowed.selectOption('false');
  const saved = await submitForm(visibility, 'POST', url => url.pathname === versionPage);
  expect(saved.status()).toBe(303);
  expect(saved.headers().location).toBe(versionPage);
  await expect(page).toHaveURL(new URL(versionPage, origin).href);
  await inspect();
  await expect(allowed).toHaveValue('false');

  const other = await browser.newContext({baseURL: origin, locale: lang, viewport: info.project.use.viewport});
  try {
    const reader = await other.newPage();
    const reviewer = await signIn(reader, platform, lang, 'game_viewer', async accountId => {
      const {rows: [role]} = await db.query("INSERT INTO roles(key) VALUES('ledger_world_reader') RETURNING id");
      await db.query(`
        INSERT INTO role_permissions(role_id, permission)
        VALUES ($1, 'game_catalog.access'), ($1, 'game_catalog.snapshots.view')
      `, [role.id]);
      await db.query('INSERT INTO account_roles(account_id, role_id) VALUES ($1, $2)', [accountId, role.id]);
    });
    expect((await reader.goto(`${versionPage}?version=${versionId}`)).status()).toBe(200);
    await expect(reader.locator('main input[name=action][value=visibility]')).toHaveCount(0);
    expect((await reader.goto(`/${lang}/account/badges`)).status()).toBe(200);
    const csrf = await reader.locator('main form input[name=_csrf]').inputValue();
    const fields = await visibility.evaluate(element => Object.fromEntries(new FormData(element)));
    const refusal = await reader.request.post(versionPage, {
      form: {...fields, _csrf: csrf, allowed: 'true'}, headers: {origin}, maxRedirects: 0,
    });
    try {
      expect(refusal.status()).toBe(403);
    } finally {
      await refusal.dispose();
    }
    expect((await db.query(
      `SELECT after->>'permission' AS permission FROM audit_log
       WHERE actor=$1 AND action='world.access.denied' AND target=$2`, [reviewer, versionPage],
    )).rows).toEqual([{permission: 'game_catalog.profiles.manage'}]);
  } finally {
    await other.close();
  }
  expect((await db.query('SELECT allowed FROM world_visibility WHERE kind=$1 AND key=$2',
    ['Item', target])).rows).toEqual([{allowed: false}]);
  expect((await db.query(
    "SELECT actor FROM audit_log WHERE action='world.visibility' AND target=$1", [versionId],
  )).rows).toEqual([{actor}]);
});
