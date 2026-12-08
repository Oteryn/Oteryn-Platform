import { escapeRegex } from '../regex.mjs';
import { readFileSync } from 'node:fs';
import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { setTimeout as delay } from 'node:timers/promises';
import { test as base, expect } from '../fixtures.mjs';
import { password, submit } from '../helpers.mjs';
import { recordedPrincipals, registerFixtureOrigin } from '../ledger/record.mjs';
import { confirmStaffPassword, freshTotpCode, membership, queryWith } from '../staff-rbac-helpers.mjs';
import { fixtureDatabasePool } from '../local-database.mjs';
import { trustHarnessCa } from '../trust.mjs';
import {
  adminAgent, agentId, characterId, characterName, dailyAuthority, dailyWorldId, ledgerId, nodeId, readStaffFixture, restartSaveReceipt, resultRevision, runStaffSeed,
  startStaffConsoleHarness, worldId,
} from '../admin-agent.mjs';

const copies = {
  en: { fresh: 'Fresh', unavailable: 'Unavailable', pending: 'Awaiting a stored result',
    rejected: 'Query rejected', expired: 'Query expired', source: 'Game agent · observed at',
    poll: 'Check stored results', player: 'Players',
    playerSections: ['Characters and dossier', 'Inventory', 'Sanctions'] },
  pl: { fresh: 'Aktualne', unavailable: 'Niedostępne', pending: 'Oczekiwanie na zapisany wynik',
    rejected: 'Zapytanie odrzucone', expired: 'Zapytanie wygasło', source: 'Agent gry · czas obserwacji',
    poll: 'Sprawdź zapisane wyniki', player: 'Gracze',
    playerSections: ['Postacie i dossier', 'Ekwipunek', 'Kary'] },
};
const operations = [
  ['dashboard', 'ops.overview.get', '', '41'],
  ['worlds', 'world.list', '', 'E2E Console World'],
  ['worlds', 'world.get', worldId, 'E2E Console World'],
  ['nodes', 'node.list', '', nodeId],
  ['nodes', 'node.get', nodeId, nodeId],
  ['database', 'db.status', '', 'e2e-admin: 3'],
  ['database', 'db.migrations.list', '', 'e2e-migration-42'],
];
const players = '/admin/console/players';
const audit = '/admin/console/audit';
const queryForm = operation => `form[method=post]:has(input[name=operation][value="${operation}"])`;
const fields = form => form.evaluate(element => Object.fromEntries(new FormData(element)));
const url = (route, params) => `${route}?${new URLSearchParams(params)}`;

async function unavailableSection(page, heading, unavailable) {
  const section = page.locator('main section').filter({
    has: page.getByRole('heading', { level: 2, name: heading, exact: true }),
  });
  const rows = section.locator('ul > li');
  await expect(rows).toHaveText([unavailable]);
  await expect(rows).toBeVisible();
}

function harness(directory) {
  const { settings, env, seedBinary } = readStaffFixture(directory);
  return {
    ...settings,
    connect: () => fixtureDatabasePool(env.OTERYN_DATABASE_URL),
    seed: (entity, input) => runStaffSeed(seedBinary, env, entity, input),
  };
}

async function seedAccount(setup, lang, accounts) {
  const account = { email: `console-${randomUUID()}@example.invalid`, password: password() };
  const { accountId } = await setup.seed('account', { ...account, locale: lang });
  accounts?.push(accountId);
  const { recoveryCodes, totpSecret } = await setup.seed('account-mfa', { accountId, password: account.password });
  return { ...account, accountId, code: recoveryCodes[0], totpSecret };
}

async function staffLogin(page, lang, account, connect) {
  expect((await page.goto(`/${lang}/login`)).status()).toBe(200);
  await expect.poll(async () => {
    const [budget] = await queryWith(connect,
      "SELECT COALESCE(max(count),0) AS count FROM web_rate_limits WHERE limiter_name='identity-login-source' AND window_start=date_trunc('minute',clock_timestamp())");
    return Number(budget.count);
  }, { timeout: 65_000, intervals: [1000] }).toBeLessThanOrEqual(19);
  await submit(page, 'main form', { email: account.email, password: account.password });
  await expect(page).toHaveURL(/mfa\/challenge/);
  await submit(page, 'form[action$="/mfa/challenge"]', { code: account.code });
  await expect(page).not.toHaveURL(/\/(?:login|mfa\/challenge)(?:\?|$)/);
}

async function navigation(page, trigger, method = 'GET') {
  const [response] = await Promise.all([
    page.waitForResponse(response => response.request().isNavigationRequest()
      && response.request().method() === method && response.frame() === page.mainFrame()),
    trigger(),
  ]);
  return response;
}

async function post(page, route, form, status) {
  const response = await page.request.post(route, {
    form, headers: { origin: new URL(page.url()).origin }, maxRedirects: 0,
  });
  expect(response.status(), `${route} ${form.operation ?? 'player.search'}`).toBe(status);
  return response;
}

async function received(agent, operation, target, params = {}) {
  const requests = await agent.poll(3);
  expect(requests.map(request => request.operation)).toEqual([operation]);
  const [request] = requests;
  expect(request.target).toEqual({ world_id: null, node_id: null, character_id: null, account_ref: null, ...target });
  expect(request.params).toEqual(params);
  return request;
}

async function select(page, route, lang, target) {
  if (new URL(page.url()).pathname !== route) {
    expect((await page.goto(url(route, { lang }))).status()).toBe(200);
  }
  const selection = page.locator('main form[method=get]');
  await selection.locator('[name=agent]').fill(agentId);
  await selection.locator('[name=target]').fill(target);
  expect((await navigation(page, () => selection.getByRole('button').click())).status()).toBe(200);
  await expect(page).toHaveURL(url(route, { lang, agent: agentId, target }));
  await expect(page.locator('html')).toHaveAttribute('lang', lang);
}

async function invalidSelection(page, route, lang) {
  const selection = page.locator('main form[method=get]');
  for (const name of ['agent', 'target']) {
    const input = selection.locator(`[name=${name}]`);
    const original = await input.inputValue();
    await input.fill('invalid/id');
    expect(await input.evaluate(control => control.validity.patternMismatch)).toBe(true);
    await input.fill(original);
  }
  expect((await page.request.get(url(route, { lang, agent: 'invalid/id' }))).status()).toBe(400);
}

const test = base.extend({
  staffHarness: [async ({}, use) => {
    const existing = process.env.PORTAL_E2E_ADMIN_AGENT_DIRECTORY;
    const database = process.env.PORTAL_E2E_DATABASE_URL || process.env.OTERYN_DATABASE_URL;
    const managed = existing ? undefined : await startStaffConsoleHarness(database);
    let releaseCa;
    try {
      const setup = harness(existing || managed.out);
      releaseCa = trustHarnessCa(setup.caFile);
      const ledgerPool = setup.connect();
      const unregister = registerFixtureOrigin(setup.origin, ledgerPool);
      try {
        await use(setup);
      } finally {
        unregister();
        await ledgerPool.end();
      }
    } finally {
      releaseCa?.();
      await managed?.close();
    }
  }, { scope: 'worker', timeout: 600_000 }],
  browser: [async ({ playwright, browserName, launchOptions, staffHarness: _staffHarness }, use) => {
    const browser = await playwright[browserName].launch(launchOptions);
    try { await use(browser); } finally { await browser.close(); }
  }, { scope: 'worker' }],
  baseURL: async ({ staffHarness }, use) => { await use(staffHarness.origin); },
});

test('staff console forms use the authenticated Admin Agent channel', async ({ page, browser, staffHarness: setup }, info) => {
  // Keep the scenario budget separate from the request and heartbeat deadlines.
  test.setTimeout(600_000);
  const lang = info.project.metadata.locale;
  const copy = copies[lang];
  const agent = adminAgent(setup);
  const contextOptions = {
    baseURL: setup.origin, locale: lang, viewport: info.project.use.viewport,
  };
  const manager = await browser.newContext(contextOptions);
  const managerPage = await manager.newPage();
  const restricted = await browser.newContext(contextOptions);
  const deniedPage = await restricted.newPage();
  const auditPage = await page.context().newPage();
  const node = { node_id: nodeId };
  try {
    const admin = await seedAccount(setup, lang);
    const operator = await seedAccount(setup, lang);
    const support = await seedAccount(setup, lang);
    const actor = operator.accountId;
    // The seed CLI has no role action. Bootstrap the initial role as in
    // isolatedAdmin, then grant the restricted role through the RBAC form.
    const granted = await queryWith(setup.connect,
      "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key IN ('platform_admin','game_support') RETURNING account_id",
      [admin.accountId],
    );
    expect(granted).toEqual([{account_id: admin.accountId}, {account_id: admin.accountId}]);
    await staffLogin(managerPage, lang, admin, setup.connect);
    await confirmStaffPassword(managerPage, lang, admin, setup.connect);
    const roles = await queryWith(setup.connect, "SELECT id,key FROM roles WHERE key IN ('game_support','support')");
    await membership(managerPage, actor, roles.find(role => role.key === 'game_support').id, 'grant', setup.connect);
    await membership(managerPage, support.accountId, roles.find(role => role.key === 'support').id, 'grant', setup.connect);
    await staffLogin(page, lang, operator, setup.connect);
    await staffLogin(deniedPage, lang, support, setup.connect);
    const deniedCsrf = await deniedPage.locator('form[action$="/logout"] input[name=_csrf]').first().getAttribute('value');
    assert(deniedCsrf, 'Restricted staff session has a CSRF token');
    expect((await deniedPage.goto(url(players, { lang }))).status()).toBe(200);
    await expect(deniedPage.locator('main form')).toHaveCount(0);
    expect((await auditPage.goto(url(audit, { lang }))).status()).toBe(200);
    await unavailableSection(auditPage, copy.source, copy.unavailable);
    for (const [locale, labels] of Object.entries({
      en: ['Edit player email address', 'Edit player display name', 'Edit player language',
        'Edit public account association', 'Edit public status visibility', 'Edit character profile visibility'],
      pl: ['Zmień adres e-mail gracza', 'Zmień nazwę wyświetlaną gracza', 'Zmień język gracza',
        'Zmień publiczne powiązanie konta', 'Zmień widoczność publicznego statusu', 'Zmień widoczność profili postaci'],
    })) {
      expect((await managerPage.goto(url('/admin/console/access', { lang: locale }))).status()).toBe(200);
      for (const label of labels) {
        await expect(managerPage.getByText(`platform_admin: ${label}`, { exact: true })).toBeVisible();
      }
      await expect(managerPage.locator('main')).not.toContainText('players.account.edit.');
    }
    expect(await agent.hello()).toEqual({ status: 'registered' });
    expect((await managerPage.goto(url('/admin/console/access', { lang }))).status()).toBe(200);
    for (const [, operation] of operations) {
      await expect(managerPage.locator('main')).toContainText(`${operation}@1 (query)`);
    }

    const submissions = [];
    const requestIds = new Map();
    const checkedSelections = new Set();
    for (const [area, operation, target, evidence] of operations) {
      await test.step(operation, async () => {
        const route = `/console/${area}`;
        await agent.heartbeat();
        await select(page, route, lang, target);
        if (!checkedSelections.has(route)) {
          expect((await deniedPage.goto(url(route, { lang, agent: agentId, target }))).status()).toBe(403);
          await invalidSelection(page, route, lang);
          checkedSelections.add(route);
        }
        const selector = queryForm(operation);
        const form = page.locator(selector);
        await expect(form).toBeVisible();
        const data = await fields(form);
        await post(deniedPage, route, { ...data, _csrf: deniedCsrf }, 403);
        await post(page, route, { ...data, agent: 'invalid/agent' }, 400);
        expect((await agent.poll()).map(request => request.operation)).toEqual([]);
        const admitted = await navigation(page, () => submit(page, selector), 'POST');
        expect(admitted.status()).toBe(303);
        const scope = area === 'worlds' ? { world_id: worldId } : area === 'database' ? {} : node;
        const params = ['world.list', 'node.list', 'db.migrations.list'].includes(operation) ? {limit: 100} : {};
        const request = await received(agent, operation, scope, params);
        await expect(page).toHaveURL(url(route, { lang, agent: agentId, target, request: request.request_id }));
        await expect(form.locator('..').locator('.op-badge')).toHaveText(`R0 · ${copy.pending}`);
        await agent.answer(request, 'success');
        const reload = await navigation(page, () => page.getByRole('link', { name: copy.poll }).click());
        expect(reload.status()).toBe(200);
        const section = form.locator('..');
        await expect(section.locator('.op-badge')).toHaveText(`R0 · ${copy.fresh}`);
        await expect(section.locator('article')).toContainText(evidence);
        await expect(section.locator('dl').first()).toContainText(resultRevision);
        submissions.push({ route, target, selector, data, heading: await section.getByRole('heading', { level: 2 }).innerText() });
        requestIds.set(operation, request.request_id);
      });
    }

    const search = await test.step('player search', async () => {
      await agent.heartbeat();
      expect((await page.goto(url(players, { lang }))).status()).toBe(200);
      await expect(page.getByRole('heading', { name: copy.player, exact: true })).toBeVisible();
      const selector = 'main form[method=post]';
      const form = page.locator(selector);
      await form.locator('[name=q]').fill('E2E Console');
      const data = await fields(form);
      await post(deniedPage, players, { ...data, _csrf: deniedCsrf }, 403);
      await post(page, players, { ...data, q: '<bad>' }, 400);
      expect((await agent.poll()).map(request => request.operation)).toEqual([]);
      expect((await navigation(page, () => submit(page, selector), 'POST')).status()).toBe(303);
      const world = { world_id: worldId };
      const request = await received(agent, 'player.search', world, { limit: 100, name_prefix: data.q });
      await agent.answer(request, 'success');
      expect((await page.reload()).status()).toBe(200);
      await expect(page.locator('main > h1 + p')).toContainText(copy.source);
      await expect(page.locator('main')).toContainText(characterName);
      expect(await recordedPrincipals(info, players, 'POST')).toEqual(expect.arrayContaining([
        { actor: ['game_support'], credential: 'session', status: 303 },
        { actor: ['support'], credential: 'session', status: 403 },
      ]));
      return data;
    });

    await test.step('character dossier', async () => {
      expect((await page.goto(url(players, { lang }))).status()).toBe(200);
      const form = page.locator('main form[method=get]');
      await form.locator('[name=character]').fill('invalid/id');
      expect((await navigation(page, () => form.getByRole('button').click())).status()).toBe(400);
      expect((await page.goto(url(players, { lang }))).status()).toBe(200);
      await form.locator('[name=character]').fill(characterId);
      expect((await navigation(page, () => form.getByRole('button').click())).status()).toBe(200);
      const target = { world_id: worldId, character_id: characterId };
      await agent.answer(await received(agent, 'player.character.get', target), 'success');
      expect((await page.reload()).status()).toBe(200);
      const requests = await agent.poll(3);
      expect(requests.map(request => request.operation)).toEqual(['player.inventory.get', 'sanction.list']);
      for (const request of requests) {
        expect(request.target.character_id).toBe(characterId);
        await agent.answer(request, 'success');
      }
      expect((await page.reload()).status()).toBe(200);
      await expect(page.locator('main > h1 + p')).toContainText(copy.source);
      await expect(page.locator('main')).toContainText(`${characterId} · ${characterName}`);
      await expect(page.locator('main')).toContainText('42, 27, 7');
      expect((await deniedPage.goto(url(players, { lang, character: characterId }))).status()).toBe(403);
    });

    const auditFields = { request_id: requestIds.get('world.get'), admin: actor, operation: 'world.get', target: worldId };
    const auditFilter = url(audit, { lang, ...auditFields });
    await test.step('audit filter', async () => {
      await agent.heartbeat();
      const form = auditPage.locator('main form[method=get]');
      for (const [name, value] of Object.entries(auditFields)) {
        await form.locator(`[name=${name}]`).fill(value);
      }
      expect((await navigation(auditPage, () => form.getByRole('button').click())).status()).toBe(200);
      await expect(auditPage).toHaveURL(auditFilter);
      // The agent returns a bounded ledger window. The browser console filters
      // the signed rows by exact request ID and target before rendering.
      const utcDay = new Date().toISOString().slice(0, 10);
      const midnight = Date.parse(utcDay);
      const day = 86_400_000;
      const timestamp = days => new Date(midnight + days * day).toISOString().replace('.000Z', 'Z');
      const request = await received(agent, 'admin.ledger.query', { world_id: worldId }, {
        limit: 100, admin_id: actor, operation: 'world.get', from: timestamp(-30), to: timestamp(1),
      });
      await agent.answer(request, 'success');
      expect((await auditPage.reload()).status()).toBe(200);
      await expect(auditPage.getByText(new RegExp(escapeRegex(ledgerId)))).toContainText(requestIds.get('world.get'));
      expect((await deniedPage.goto(auditFilter)).status()).toBe(403);
      await form.locator('[name=request_id]').fill('bad-uuid');
      expect((await navigation(auditPage, () => form.getByRole('button').click())).status()).toBe(400);
      expect((await agent.poll()).map(request => request.operation)).toEqual([]);
    });

    await test.step('agent refusal and timeout retain distinct states', async () => {
      const route = '/console/dashboard';
      const operation = 'ops.overview.get';
      const selector = queryForm(operation);
      const section = page.locator(selector).locator('..');
      await select(page, route, lang, '');
      for (const outcome of ['refusal', 'timeout']) {
        expect((await navigation(page, () => submit(page, selector), 'POST')).status()).toBe(303);
        const request = await received(agent, operation, node);
        await agent.answer(request, outcome);
        expect((await page.reload()).status()).toBe(200);
        const badge = section.locator('.op-badge');
        await expect(badge).toHaveText(`R0 · ${outcome === 'refusal' ? copy.rejected : copy.pending}`);
        await expect(section.locator('article')).toHaveCount(0);
        if (outcome === 'timeout') {
          await expect.poll(async () => {
            await agent.heartbeat();
            expect((await page.reload()).status()).toBe(200);
            return badge.textContent();
          }, { timeout: 70_000, intervals: [1000] }).toBe(`R0 · ${copy.expired}`);
          await expect(section.locator('article')).toHaveCount(0);
        }
      }
    });

    await test.step('stopped agent makes every Game form unavailable', async () => {
      agent.close();
      await expect.poll(async () => {
        expect((await page.reload()).status()).toBe(200);
        return page.locator('main section').first().locator('.op-badge').textContent();
      }, { timeout: 35_000, intervals: [1000] }).toBe(`R0 · ${copy.unavailable}`);
      for (const { route, target, selector, data, heading } of submissions) {
        await select(page, route, lang, target);
        await expect(page.locator(selector)).toHaveCount(0);
        const section = page.locator('main section').filter({ has: page.getByRole('heading', { name: heading, exact: true }) });
        await expect(section.locator('.op-badge')).toHaveText(`R0 · ${copy.unavailable}`);
        await expect(section.locator('article')).toHaveCount(0);
        await post(page, route, data, 503);
      }
      expect((await page.goto(url(players, { lang }))).status()).toBe(200);
      await expect(page.locator('main form[method=post]')).toHaveCount(0);
      const dossierForm = page.locator('main form[method=get]');
      await dossierForm.locator('[name=character]').fill(characterId);
      expect((await navigation(page, () => dossierForm.getByRole('button').click())).status()).toBe(200);
      for (const heading of copy.playerSections) {
        await unavailableSection(page, heading, copy.unavailable);
      }
      await expect(page.locator('main')).not.toContainText(characterName);
      const response = await post(page, players, search, 303);
      const location = response.headers().location;
      expect(location).toBeTruthy();
      const destination = new URL(location, page.url());
      expect(destination.origin).toBe(new URL(page.url()).origin);
      expect(destination.pathname).toBe(players);
      expect([...destination.searchParams].sort()).toEqual([['lang', lang], ['q', search.q]]);
      expect((await page.goto(destination.href)).status()).toBe(200);
      for (const heading of copy.playerSections) {
        await unavailableSection(page, heading, copy.unavailable);
      }
      await expect(page.locator('main')).not.toContainText(characterName);

      expect((await auditPage.goto(url(audit, { lang }))).status()).toBe(200);
      const auditForm = auditPage.locator('main form[method=get]');
      for (const [name, value] of Object.entries(auditFields)) {
        await auditForm.locator(`[name=${name}]`).fill(value);
      }
      expect((await navigation(auditPage, () => auditForm.getByRole('button').click())).status()).toBe(200);
      await unavailableSection(auditPage, copy.source, copy.unavailable);
      await expect(auditPage.locator('main')).not.toContainText(ledgerId);
    });
  } finally {
    agent.close();
    await auditPage.close();
    await restricted.close();
    await manager.close();
  }
});

async function fixtureTransaction(setup, run) {
  const db = setup.connect();
  try {
    const connection = await db.connect();
    try {
      await connection.query('BEGIN');
      const result = await run(connection);
      await connection.query('COMMIT');
      return result;
    } catch (error) {
      await connection.query('ROLLBACK');
      throw error;
    } finally {
      connection.release();
    }
  } finally {
    await db.end();
  }
}

async function waitForFixtureJobs(setup, accounts, evaluationJobs = []) {
  // Wait outside the cleanup transaction so the worker can finish its lease.
  await expect.poll(async () => queryWith(setup.connect, `SELECT state FROM outbox
    WHERE state NOT IN ('done','dead') AND (id=ANY($2::uuid[]) OR (
      kind='notify.email' AND idempotency_key IN (
        SELECT id::text FROM email_outbox WHERE account_id=ANY($1::uuid[])
      )
    ))`, [accounts, evaluationJobs])).toEqual([]);
}

async function cleanStaffFixtures(db, accounts, requests = []) {
  // Only this disposable fixture transaction may remove its own retained evidence.
  // PostgreSQL holds these table locks through commit or rollback.
  await db.query('ALTER TABLE audit_log DISABLE TRIGGER audit_log_analytics_expiry_only');
  await db.query('ALTER TABLE audit_evidence_records DISABLE TRIGGER audit_evidence_records_append_only');
  await db.query(`WITH removed AS (
    DELETE FROM audit_log WHERE actor=ANY($1::uuid[]) OR request_id=ANY($2::uuid[]) RETURNING id
  )
    DELETE FROM audit_evidence_records WHERE id IN (SELECT id FROM removed)`, [accounts, requests]);
  await db.query('ALTER TABLE audit_evidence_records ENABLE TRIGGER audit_evidence_records_append_only');
  await db.query('ALTER TABLE audit_log ENABLE TRIGGER audit_log_analytics_expiry_only');

  await db.query(`DELETE FROM outbox WHERE kind='notify.email' AND idempotency_key IN (
    SELECT id::text FROM email_outbox WHERE account_id=ANY($1::uuid[])
  )`, [accounts]);
  for (const table of ['account_roles', 'admin_control_step_up_attempts', 'web_sessions',
    'web_known_devices', 'security_events', 'credential_security_events', 'account_mfa_tokens',
    'account_recovery_codes', 'account_mfa_totp', 'email_outbox']) {
    await db.query(`DELETE FROM ${table} WHERE account_id=ANY($1::uuid[])`, [accounts]);
  }
  await db.query('DELETE FROM accounts WHERE id=ANY($1::uuid[])', [accounts]);
}

async function cleanControlRequests(db, accounts) {
  const { rows } = await db.query('SELECT request_id FROM admin_control_requests WHERE actor=ANY($1::uuid[])', [accounts]);
  const requests = rows.map(row => row.request_id);
  if (requests.length) {
    await db.query('DELETE FROM admin_approvals WHERE request_id=ANY($1::uuid[])', [requests]);
    await db.query('ALTER TABLE admin_control_results DISABLE TRIGGER admin_control_results_append_only');
    await db.query('DELETE FROM admin_control_results WHERE request_id=ANY($1::uuid[])', [requests]);
    await db.query('ALTER TABLE admin_control_results ENABLE TRIGGER admin_control_results_append_only');
    await db.query('DELETE FROM admin_control_requests WHERE request_id=ANY($1::uuid[])', [requests]);
  }
  await cleanStaffFixtures(db, accounts, requests);
}

async function currentAgent(setup) {
  const [stored] = await queryWith(setup.connect,
    'SELECT to_jsonb(a) AS snapshot FROM admin_control_agents a WHERE agent_id=$1', [agentId]);
  return stored?.snapshot;
}

async function restoreAgent(db, snapshot) {
  if (!snapshot) {
    await db.query('DELETE FROM admin_control_agents WHERE agent_id=$1', [agentId]);
    return;
  }
  await db.query(`UPDATE admin_control_agents a SET
    (build, catalog_digest, advertised_operations, served_worlds, served_nodes, owner_epoch, last_seen_at, updated_at) =
    (saved.build, saved.catalog_digest, saved.advertised_operations, saved.served_worlds, saved.served_nodes,
      saved.owner_epoch, saved.last_seen_at, saved.updated_at)
    FROM jsonb_populate_record(NULL::admin_control_agents,$1::jsonb) saved WHERE a.agent_id=saved.agent_id`,
  [JSON.stringify(snapshot)]);
}

test('World operator sees qualified daily boosts, history and raids', async ({ page, staffHarness: setup }, info) => {
  const lang = info.project.metadata.locale;
  const accounts = [];
  let fixtureState;
  try {
    const operator = await seedAccount(setup, lang, accounts);
    await queryWith(setup.connect,
      "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_viewer'",
      [operator.accountId]);
    await staffLogin(page, lang, operator, setup.connect);

    const route = url('/console/worlds/daily', { lang, world: dailyWorldId });
    expect((await page.goto(route)).status()).toBe(503);

    const contract = readFileSync(new URL('../../../docs/contracts/OTERYN_V2_WORLD_DAILY_FAMILY_CONTRACT_PROPOSAL.md',
      import.meta.url), 'utf8');
    const fixture = JSON.parse(contract.split('\n').find(line =>
      line.startsWith('{"contract_version":2,"operation":"PublishWorldDailyV2"')));
    expect(fixture.world_id).toBe(dailyWorldId);
    expect(fixture.source_authority).toBe(dailyAuthority);
    fixtureState = await fixtureTransaction(setup, async db => {
      const [{ version_id: active }] = (await db.query('SELECT version_id FROM world_active_version')).rows;
      const [{ highest_epoch: epoch }] = (await db.query('SELECT highest_epoch FROM public_projection_state')).rows;
      const [{ revision, modified_in }] = (await db.query('SELECT revision, modified_in FROM client_directory_epoch')).rows;
      const [{ id: version }] = (await db.query(
        "INSERT INTO world_versions(id,source_commit,status) VALUES(uuidv7(),repeat('a',40),'ready') RETURNING id")).rows;
      const entries = [
        ['Creature', 'rat', 'Rat', 'Szczur'],
        ['Creature', 'ferumbras', 'Ferumbras', 'Ferumbras'],
        ['Creature', 'dragon', 'Dragon', 'Smok'],
        ['Creature', 'orshabaal', 'Orshabaal', 'Orshabaal'],
        ['Raid', 'raid:orc_camp', 'Orc Camp', 'Obóz orków'],
        ['Raid', 'raid:badger', 'Badger', 'Borsuk'],
      ];
      for (const [kind, key, en, pl] of entries) {
        await db.query("INSERT INTO world_entities(version_id,kind,key,data,publishable) VALUES($1,$2,$3,'{}',true)",
          [version, kind, key]);
        await db.query('INSERT INTO world_visibility(kind,key,allowed) VALUES($1,$2,true)', [kind, key]);
        await db.query('INSERT INTO world_admin_names(kind,key,en,pl) VALUES($1,$2,$3,$4)', [kind, key, en, pl]);
      }
      await db.query('UPDATE world_active_version SET version_id=$1', [version]);
      await db.query("INSERT INTO world_status(id,name) VALUES($1,'Daily Fixture World')", [dailyWorldId]);
      const [{ observed }] = (await db.query(
        'SELECT floor(extract(epoch FROM clock_timestamp()))::bigint AS observed')).rows;
      const shift = Number(observed) - Number(fixture.source_observed_at);
      const timestamps = ['effective_from', 'effective_until', 'history_complete_from', 'started_at', 'scheduled_at'];
      const content = JSON.stringify({ world_id: dailyWorldId, daily: fixture.daily }, (key, value) =>
        timestamps.includes(key) && value !== 'unavailable' ? String(Number(value) + shift) : value);
      await db.query('UPDATE public_projection_state SET highest_epoch=$1', [fixture.projection_epoch]);
      await db.query(`INSERT INTO today_snapshots(authority,world_id,epoch,revision,observed,content,fingerprint)
        VALUES($1,$2,$3,$4,$5,$6,sha256(convert_to($6,'UTF8')))`,
      [dailyAuthority, dailyWorldId, fixture.projection_epoch, fixture.projection_revision, observed, content]);
      await db.query('INSERT INTO today_watermarks(authority,epoch,complete_through,observed) VALUES($1,$2,$3,$3)',
        [dailyAuthority, fixture.projection_epoch, observed]);
      return { active, epoch, revision, modified_in, version, entries };
    });

    const rendered = await page.goto(route);
    expect(rendered.status()).toBe(200);
    expect(rendered.headers()['cache-control']).toBe('no-store, max-age=0');
    await expect(page.locator('html')).toHaveAttribute('lang', lang);
    const main = page.locator('main');
    await expect(main.getByRole('heading', { name: 'Daily Fixture World', exact: true })).toBeVisible();
    await expect(main.locator('dd').first()).toHaveText(lang === 'pl' ? 'Szczur' : 'Rat');
    await expect(main.locator('dd').nth(1)).toHaveText('Ferumbras');
    await expect(main.locator('section').nth(1)).toContainText(lang === 'pl' ? 'Smok' : 'Dragon');
    await expect(main.locator('section').nth(1)).toContainText('Orshabaal');
    await expect(main.getByText(lang === 'pl' ? 'Obóz orków' : 'Orc Camp', { exact: true })).toBeVisible();
    await expect(main.getByText(lang === 'pl' ? 'Borsuk' : 'Badger', { exact: true })).toBeVisible();
  } finally {
    await waitForFixtureJobs(setup, accounts);
    await fixtureTransaction(setup, async db => {
      if (fixtureState) {
        const { active, epoch, revision, modified_in, version, entries } = fixtureState;
        await db.query('DELETE FROM today_watermarks WHERE authority=$1', [dailyAuthority]);
        await db.query('DELETE FROM today_snapshots WHERE authority=$1 AND world_id=$2', [dailyAuthority, dailyWorldId]);
        await db.query('DELETE FROM world_status WHERE id=$1', [dailyWorldId]);
        await db.query('UPDATE client_directory_epoch SET revision=$1, modified_in=$2 WHERE id=1', [revision, modified_in]);
        await db.query('UPDATE public_projection_state SET highest_epoch=$1 WHERE id=1', [epoch]);
        await db.query('UPDATE world_active_version SET version_id=$1 WHERE singleton', [active]);
        for (const [kind, key] of entries) {
          await db.query('DELETE FROM world_admin_names WHERE kind=$1 AND key=$2', [kind, key]);
          await db.query('DELETE FROM world_visibility WHERE kind=$1 AND key=$2', [kind, key]);
        }
        await db.query('DELETE FROM world_entities WHERE version_id=$1', [version]);
        await db.query('DELETE FROM world_versions WHERE id=$1', [version]);
      }
      await cleanStaffFixtures(db, accounts);
    });
  }
});

async function commandStepUp(page, account, detail, connect) {
  await page.locator('a[href^="/console/commands/step-up?"]').click();
  const code = await freshTotpCode(account, connect);
  const checked = await navigation(page, () => submit(page, 'main form', { code }), 'POST');
  expect(checked.status()).toBe(200);
  // TOTP step-up clears sudo on rotation. Confirm the command receipt with another code.
  expect((await page.goto(detail)).status()).toBe(200);
  const sudo = 'main form[action*="/sudo?"]';
  const totp = await freshTotpCode(account, connect);
  const confirmed = await navigation(page, () => submit(page, sudo, { password: account.password, totp }), 'POST');
  expect(confirmed.status()).toBe(303);
  await expect(page).toHaveURL(detail);
}

test('a two-person scheduled restart is rechecked, delivered and rendered', async ({ page, staffHarness: setup }, info) => {
  const lang = info.project.metadata.locale;
  const snapshot = await currentAgent(setup);
  const agent = adminAgent(setup);
  const accounts = [];
  const reviewerContext = await page.context().browser().newContext({ baseURL: setup.origin, locale: lang });
  const reviewerPage = await reviewerContext.newPage();
  try {
    const requester = await seedAccount(setup, lang, accounts);
    const reviewer = await seedAccount(setup, lang, accounts);
    await queryWith(setup.connect, `INSERT INTO account_roles(account_id,role_id)
      SELECT a.id,r.id FROM accounts a CROSS JOIN roles r
      WHERE a.id=ANY($1::uuid[]) AND r.key='game_operator'`, [[requester.accountId, reviewer.accountId]]);
    for (const [actorPage, account] of [[page, requester], [reviewerPage, reviewer]]) {
      await staffLogin(actorPage, lang, account, setup.connect);
      await confirmStaffPassword(actorPage, lang, account, setup.connect);
    }
    // Make two unused codes available per actor before the scheduler's deadline starts.
    const [{ wait_ms: wait }] = await queryWith(setup.connect, `
      SELECT greatest(0, ((max(last_step)+1)*30-extract(epoch FROM clock_timestamp()))*1000)::float8 AS wait_ms
      FROM account_mfa_totp WHERE account_id=ANY($1::uuid[])
    `, [accounts]);
    if (wait > 0) await delay(wait);
    expect(await agent.hello()).toEqual({ status: 'registered' });

    const operation = 'world.restart';
    const due = new Date(Date.now() + 25_000);
    const params = { countdown_seconds: 30 };
    expect((await page.goto(url('/console/commands', { lang, operation }))).status()).toBe(200);
    await submit(page, queryForm(operation), {
      world_id: worldId, params: JSON.stringify(params), due_at: due.toISOString(),
    });
    const detail = page.url();
    const id = new URL(detail).pathname.split('/').at(-1);
    await expect(page.locator('main h1')).toHaveText(operation);
    await commandStepUp(page, requester, detail, setup.connect);
    await submit(page, 'main form:has(input[name=action][value=confirm])', {
      acknowledge: 'true', confirmation: worldId, code: 'E2E_SCHEDULE', reason: 'Scheduled restart qualification',
    });

    const initial = await received(agent, operation, { world_id: worldId }, params);
    expect(initial).toMatchObject({ dry_run: true, risk_class: 'R3', actor: { admin_id: requester.accountId } });
    await agent.answer(initial, 'success');
    await expect(page.locator('button[value=approve]')).toHaveCount(0);

    expect((await reviewerPage.goto(detail)).status()).toBe(200);
    await commandStepUp(reviewerPage, reviewer, detail, setup.connect);
    const approval = reviewerPage.locator('main form:has(button[name=action][value=approve])');
    await approval.locator('[name=acknowledge]').check();
    await approval.locator('[name=confirmation]').fill(worldId);
    const approved = await navigation(reviewerPage, () => approval.locator('button[value=approve]').click(), 'POST');
    expect(approved.status()).toBe(303);

    const [scheduled] = await queryWith(setup.connect,
      `SELECT state, due_at, approval->>'approver' AS approver FROM admin_control_scheduled_commands WHERE intent_id=$1`,
      [id]);
    expect(scheduled).toEqual({ state: 'scheduled', due_at: due, approver: reviewer.accountId });
    expect(await agent.poll()).toEqual([]);

    // Poll the real scheduler's delivery channel and keep its owning agent connected.
    let recheck = [];
    while (!recheck.length && Date.now() < due.getTime() + 8_000) {
      await agent.heartbeat();
      recheck = await agent.poll(3);
    }
    expect(recheck).toHaveLength(1);
    expect(recheck[0]).toMatchObject({
      operation, dry_run: true, params, target: { world_id: worldId }, actor: { admin_id: requester.accountId },
    });
    expect(recheck[0].request_id).not.toBe(initial.request_id);
    expect(Date.parse(recheck[0].issued_at)).toBeGreaterThanOrEqual(Math.floor(due.getTime() / 1000) * 1000);
    await agent.answer(recheck[0], 'success');

    await expect.poll(async () => (await queryWith(setup.connect,
      'SELECT state FROM admin_control_scheduled_commands WHERE intent_id=$1', [id]))[0].state).toBe('executed');
    const delivery = await received(agent, operation, { world_id: worldId },
      { ...params, preview_digest: 'e2e-restart-preview' });
    expect(delivery).toMatchObject({
      request_id: id, dry_run: false, risk_class: 'R3', actor: { admin_id: requester.accountId },
    });
    expect(delivery.approvals).toMatchObject([{ admin_id: reviewer.accountId }]);
    await agent.answer(delivery, 'success');
    const [stored] = await queryWith(setup.connect, `SELECT s.state, r.status, r.agent_id, s.recheck_id
      FROM admin_control_scheduled_commands s JOIN admin_control_requests r ON r.request_id=s.intent_id
      WHERE s.intent_id=$1`, [id]);
    expect(stored).toEqual({ state: 'executed', status: 'succeeded', agent_id: agentId, recheck_id: recheck[0].request_id });
    expect((await page.reload()).status()).toBe(200);
    await expect(page.locator('main')).toContainText(restartSaveReceipt);
  } finally {
    agent.close();
    try {
      await reviewerContext.close();
    } finally {
      await waitForFixtureJobs(setup, accounts);
      await fixtureTransaction(setup, async db => {
        // Follow scheduler lock order so teardown can also remove a failed test's pending work.
        await db.query('SELECT id FROM accounts WHERE id=ANY($1::uuid[]) ORDER BY id FOR UPDATE', [accounts]);
        await db.query('SELECT id FROM admin_control_command_intents WHERE requester=ANY($1::uuid[]) FOR UPDATE', [accounts]);
        await db.query(`DELETE FROM admin_control_scheduled_commands WHERE intent_id IN (
          SELECT id FROM admin_control_command_intents WHERE requester=ANY($1::uuid[])
        )`, [accounts]);
        await db.query('DELETE FROM admin_control_command_intents WHERE requester=ANY($1::uuid[])', [accounts]);
        await cleanControlRequests(db, accounts);
        await restoreAgent(db, snapshot);
      });
    }
  }
});

test('stored analytics receipts produce a shadow hit and an acknowledgeable alert after promotion', async ({ page, staffHarness: setup }, info) => {
  const lang = info.project.metadata.locale;
  const snapshot = await currentAgent(setup);
  const accounts = [];
  const evaluationJobs = [];
  const name = `Wealth increase ${randomUUID()}`;
  const rules = url('/console/integrity/rules', { lang });
  const alerts = url('/console/integrity/alerts', { lang });
  const agent = adminAgent(setup);
  try {
    const actor = await seedAccount(setup, lang, accounts);
    await queryWith(setup.connect, `INSERT INTO account_roles(account_id,role_id)
      SELECT $1,id FROM roles WHERE key IN ('platform_admin','game_analyst')`, [actor.accountId]);
    await staffLogin(page, lang, actor, setup.connect);
    expect(await agent.hello()).toEqual({ status: 'registered' });
    expect((await page.goto(rules)).status()).toBe(200);

    const create = page.locator('main form:has([name=create_id])');
    await create.locator('[name=name]').fill(name);
    await create.locator('[name=kind]').selectOption('wealth');
    await create.locator('[name=threshold]').fill('100');
    await create.locator('[name=world]').fill(worldId);
    expect((await navigation(page, () => create.getByRole('button').click(), 'POST')).status()).toBe(303);
    const [{ rule_id: rule }] = await queryWith(setup.connect,
      "SELECT rule_id FROM admin_integrity_rule_versions WHERE config->>'name'=$1", [name]);
    const fixture = JSON.parse(readFileSync(new URL(
      '../../crates/admin/src/control/fixtures/admin-control-v1/vectors/phase-2/analytics.query.top_wealth-valid.json',
      import.meta.url), 'utf8'));
    // Start at the persisted analytics boundary. Only the worker creates evaluations.
    async function storeWealth(to, gold) {
      const params = { ...fixture.request.params, to: new Date(to).toISOString(),
        from: new Date(to - 3_600_000).toISOString() };
      const result = { ...fixture.result, filters: params, watermark: params.to,
        context: { ...fixture.result.context, world_id: worldId },
        rows: [{ ...fixture.result.rows[0], gold }] };
      await queryWith(setup.connect, `WITH identity AS (SELECT uuidv7() AS id), stored AS (
        INSERT INTO admin_control_requests (request_id,admin_operation_id,operation,operation_version,
          kind,target,params,params_digest,dry_run,risk_class,actor,reason,approvals,issued_at,expires_at,
          nonce,signer_key_id,canonical_envelope,signature,status,agent_id,delivered_at)
        SELECT id,id,'analytics.query',1,'query',jsonb_build_object('world_id',$1::text),$2::jsonb,
          sha256(convert_to($2::text,'UTF8')),false,'R1',$3,'{}','[]',now(),now()+interval '1 minute',
          decode(repeat('00',16),'hex'),'e2e-retained-receipt','{}',decode(repeat('00',64),'hex'),
          'succeeded',$4,now() FROM identity RETURNING request_id
      ), receipt AS (
        INSERT INTO admin_control_results(request_id,agent_id,status,payload)
        SELECT request_id,$4,'succeeded',jsonb_build_object('result',$5::jsonb) FROM stored
      )
      INSERT INTO audit_log(actor,action,target,request_id,before,after)
      SELECT $3,'console.query.admitted',request_id::text,request_id,'null','null' FROM stored`,
      [worldId, JSON.stringify(params), actor.accountId, agentId, JSON.stringify(result)]);
    }
    async function evaluate(mode) {
      const [{ id }] = await queryWith(setup.connect, `INSERT INTO outbox(kind,payload,idempotency_key)
        VALUES('integrity.evaluate','{}',$1) RETURNING id`, [randomUUID()]);
      evaluationJobs.push(id);
      await expect.poll(async () => (await queryWith(setup.connect,
        'SELECT state FROM outbox WHERE id=$1', [id]))[0].state).toBe('done');
      const [hit] = await queryWith(setup.connect, `SELECT id,status,hit_count,acknowledged_at
        FROM admin_integrity_evaluations WHERE rule_id=$1 AND mode=$2`, [rule, mode]);
      expect(hit).toMatchObject({ status: 'hit', hit_count: 1, acknowledged_at: null });
      return hit.id;
    }

    const [{ observed }] = await queryWith(setup.connect, 'SELECT clock_timestamp() AS observed');
    await storeWealth(observed.getTime() - 86_400_000, '1000');
    await storeWealth(observed.getTime(), '2000');
    const shadow = await evaluate('shadow');
    expect((await page.goto(alerts)).status()).toBe(200);
    await expect(page.locator('main li').filter({ hasText: name }))
      .toContainText(lang === 'pl' ? 'Trafienia 1' : 'Hits 1');
    await expect(page.locator('main article')).toHaveCount(0);
    await expect(page.locator('main input[name=_csrf]')).toHaveCount(0);

    // Age the version in the disposable database, then promote through the browser.
    await queryWith(setup.connect, `UPDATE admin_integrity_rule_versions
      SET created_at=clock_timestamp()-interval '8 days' WHERE rule_id=$1`, [rule]);
    expect((await page.goto(rules)).status()).toBe(200);
    const { _csrf } = await fields(create);
    await post(page, url(`/console/integrity/alerts/${shadow}`, { lang }), { _csrf }, 409);
    const promote = page.locator(`button[formaction^="/console/integrity/rules/${rule}/promote"]`);
    expect((await navigation(page, () => promote.click(), 'POST')).status()).toBe(303);

    const [{ observed: afterPromotion }] = await queryWith(setup.connect, 'SELECT clock_timestamp() AS observed');
    await storeWealth(afterPromotion.getTime(), '2100');
    const active = await evaluate('active');
    expect(active).not.toBe(shadow);
    expect((await page.goto(alerts)).status()).toBe(200);
    const alert = page.locator('main article').filter({ has: page.getByRole('heading', { name, exact: true }) });
    await expect(alert).toContainText(lang === 'pl' ? 'Trafienia 1' : 'Hits 1');
    const ack = `form[action^="/console/integrity/alerts/${active}?"]`;
    expect((await navigation(page, () => submit(page, ack), 'POST')).status()).toBe(303);
    await expect(alert).toContainText(lang === 'pl' ? 'Odczyt potwierdzono' : 'Acknowledged');
    expect(await queryWith(setup.connect,
      'SELECT mode, acknowledged_at IS NOT NULL AS acknowledged FROM admin_integrity_evaluations WHERE id=ANY($1::uuid[]) ORDER BY mode',
      [[shadow, active]])).toEqual([{ mode: 'active', acknowledged: true }, { mode: 'shadow', acknowledged: false }]);
    expect(await queryWith(setup.connect, `SELECT actor FROM audit_log
      WHERE action='console.integrity.alert_acknowledged' AND target=$1`, [active])).toEqual([{ actor: actor.accountId }]);
  } finally {
    agent.close();
    await waitForFixtureJobs(setup, accounts, evaluationJobs);
    await fixtureTransaction(setup, async db => {
      const { rows } = await db.query(`SELECT id FROM admin_integrity_rules WHERE id IN (
        SELECT rule_id FROM admin_integrity_rule_versions WHERE config->>'name'=$1
      ) FOR UPDATE`, [name]);
      const ruleIds = rows.map(row => row.id);
      await db.query('DELETE FROM admin_integrity_evaluations WHERE rule_id=ANY($1::uuid[])', [ruleIds]);
      await db.query('DELETE FROM admin_integrity_rule_versions WHERE rule_id=ANY($1::uuid[])', [ruleIds]);
      await db.query('DELETE FROM admin_integrity_rules WHERE id=ANY($1::uuid[])', [ruleIds]);
      await db.query('DELETE FROM outbox WHERE id=ANY($1::uuid[])', [evaluationJobs]);
      await cleanControlRequests(db, accounts);
      await restoreAgent(db, snapshot);
    });
  }
});
