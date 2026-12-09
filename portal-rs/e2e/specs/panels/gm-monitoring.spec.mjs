import {createHash, createPublicKey, sign, verify} from 'node:crypto';
import {readFileSync} from 'node:fs';
import https from 'node:https';
import {mkdtemp, rm, writeFile} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {resolve, join} from 'node:path';
import {expect, test as base} from '../../fixtures.mjs';
import {password, submit} from '../../helpers.mjs';
import {queryWith, unique} from '../../staff-rbac-helpers.mjs';
import {fixtureDatabasePool} from '../../local-database.mjs';
import {registerFixtureOrigin} from '../../ledger/record.mjs';
import {trustHarnessCa} from '../../trust.mjs';
import {
  agentId, nodeId, worldId, readStaffFixture, runStaffSeed, startStaffConsoleHarness,
} from '../../admin-agent.mjs';

const charts = '/console/analytics/query-charts';
const nodes = '/console/monitoring/nodes';
const logs = '/console/monitoring/logs';
const alerts = '/console/monitoring/alerts';
const chartOperation = 'analytics.query';
const nodeOperation = 'ops.metrics.series';
const logOperation = 'ops.logs.tail';
const routes = [charts, nodes, logs, alerts];
const alertOperation = 'ops.alerts.list';
const operations = [chartOperation, nodeOperation, logOperation, alertOperation];
const postForm = 'main form[method="post"]';
const route = (path, params) => `${path}?${new URLSearchParams(params)}`;
const digest = value => createHash('sha256').update(value).digest();

const presets = [
  ['gold_supply', ['gold'], [1]],
  ['gold_sources_sinks', ['minted_gold', 'burned_gold'], [1, 0]],
  ['item_supply_by_type', ['quantity'], [1]],
  ['market_price_series', ['min_unit_price_gold', 'median_unit_price_gold', 'max_unit_price_gold'], [3 / 5, 4 / 5, 1]],
  ['market_volume', ['gold_volume', 'quantity', 'trade_count'], [1, 1, 1]],
  ['npc_trade_flow', ['gold_paid_to_npc', 'gold_received_from_npc', 'items_bought_from_npc', 'items_sold_to_npc'], [1, 5 / 12, 1, 1 / 2]],
];
const ranges = [['1h', 'minute', 1], ['24h', 'hour', 24], ['7d', 'day', 168]];
const copy = {
  en: {charts: 'Economy query charts', nodes: 'Node telemetry', logs: 'Diagnostic logs', absent: 'Unavailable'},
  pl: {charts: 'Wykresy zapytań ekonomicznych', nodes: 'Telemetria węzłów', logs: 'Dzienniki diagnostyczne', absent: 'Niedostępne'},
};

function vector(name) {
  return JSON.parse(readFileSync(new URL(
    `../../../crates/admin/src/control/fixtures/admin-control-v1/vectors/phase-2/${name}-valid.json`,
    import.meta.url,
  ), 'utf8'));
}

// Keep the monitoring allowlist local to this disposable staff harness. The
// disabled case removes the console flag from the launched process entirely.
async function startHarness(directory, enabled) {
  const binary = process.env.PORTAL_E2E_BINARY;
  if (!binary) throw new Error('The browser launcher must set PORTAL_E2E_BINARY');
  const wrapper = join(directory, 'portal.mjs');
  await writeFile(wrapper, `#!${process.execPath}
import {spawn} from 'node:child_process';
const env = {...process.env};
${enabled
    ? `env.PORTAL_ADMIN_CONTROL_PHASE2_OPERATIONS = ${JSON.stringify(JSON.stringify(operations))};`
    : 'delete env.OTERYN_ADMIN_CONSOLE; delete env.PORTAL_ADMIN_CONTROL_PHASE2_OPERATIONS;'}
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

const test = base.extend({
  monitoringEnabled: [true, {option: true, scope: 'worker'}],
  monitoringHarness: [async ({monitoringEnabled}, use) => {
    const directory = await mkdtemp(join(tmpdir(), 'gm-monitoring-'));
    try {
      const harness = await startHarness(directory, monitoringEnabled);
      try {
        const {settings, env, seedBinary} = readStaffFixture(harness.out);
        const releaseCa = trustHarnessCa(settings.caFile);
        try {
          const connect = () => fixtureDatabasePool(env.OTERYN_DATABASE_URL);
          const ledgerPool = connect();
          const unregister = registerFixtureOrigin(settings.origin, ledgerPool);
          try {
            await use({...settings, connect, seed: (entity, input) => runStaffSeed(seedBinary, env, entity, input)});
          } finally {
            unregister();
            await ledgerPool.end();
          }
        } finally {
          releaseCa();
        }
      } finally {
        await harness.close();
      }
    } finally {
      await rm(directory, {recursive: true, force: true});
    }
  }, {scope: 'worker', timeout: 600_000}],
  browser: [async ({playwright, browserName, launchOptions, monitoringHarness: _harness}, use) => {
    const browser = await playwright[browserName].launch(launchOptions);
    try {
      await use(browser);
    } finally {
      await browser.close();
    }
  }, {scope: 'worker'}],
  baseURL: async ({monitoringHarness}, use) => use(monitoringHarness.origin),
});

async function staffActor(page, fixture, lang, role) {
  const account = {email: `${unique()}@example.invalid`, password: password()};
  const {accountId} = await fixture.seed('account', {...account, locale: lang});
  const {recoveryCodes} = await fixture.seed('account-mfa', {accountId, password: account.password});
  const granted = await queryWith(fixture.connect,
    'INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2 AND built_in RETURNING role_id',
    [accountId, role],
  );
  expect(granted).toHaveLength(1);
  await page.context().clearCookies();
  await visit(page, `/${lang}/login`);
  await submit(page, 'main form', account);
  await expect(page).toHaveURL(/mfa\/challenge/);
  await submit(page, 'form[action$="/mfa/challenge"]', {code: recoveryCodes[0]});
  await expect(page).toHaveURL(new RegExp(`/${lang}/$`));
}

function canonical(value) {
  if (Array.isArray(value)) return '[' + value.map(canonical).join(',') + ']';
  if (value !== null && typeof value === 'object') {
    return '{' + Object.keys(value).sort().map(key => JSON.stringify(key) + ':' + canonical(value[key])).join(',') + '}';
  }
  return JSON.stringify(value);
}

async function withAgent(fixture, use) {
  const tls = new https.Agent({
    ca: readFileSync(fixture.caFile),
    cert: readFileSync(fixture.client.cert),
    key: readFileSync(fixture.client.key),
    servername: 'localhost',
    minVersion: 'TLSv1.3',
  });
  const session = {agent_id: agentId, owner_epoch: Date.now()};
  const build = 'gm-monitoring-e2e';
  const advertisement = operations.map(operation => ({operation, version: 1}));
  const platformKey = createPublicKey({key: fixture.signerKey, format: 'jwk'});
  function post(path, data) {
    const body = JSON.stringify(data);
    return new Promise((resolve, reject) => {
      const request = https.request({
        host: '127.0.0.1', port: fixture.internalPort, agent: tls,
        method: 'POST', path: '/internal/v1/admin-control/' + path,
        headers: {'content-type': 'application/json', 'content-length': Buffer.byteLength(body)},
        signal: AbortSignal.timeout(15_000),
      }, async response => {
        try {
          const chunks = [];
          for await (const chunk of response) chunks.push(chunk);
          expect(response.statusCode, path).toBe(200);
          resolve(JSON.parse(Buffer.concat(chunks).toString()));
        } catch (error) {
          reject(error);
        }
      });
      request.on('error', reject);
      request.end(body);
    });
  }
  try {
    expect(await post('hello', {
      ...session, build_revision: build, catalog_digest: digest(JSON.stringify(advertisement)).toString('base64url'),
      operations: advertisement, worlds: [worldId], nodes: [nodeId], clock: new Date().toISOString(),
    })).toEqual({status: 'registered'});
    return await use({
      heartbeat: () => post('heartbeat', {...session, clock: new Date().toISOString()}),
      async request(operation, target, id) {
        const requests = await post('channel', {...session, wait_seconds: 3});
        expect(requests).toHaveLength(1);
        const [{signature, ...request}] = requests;
        expect(verify(null, Buffer.from(canonical(request)), platformKey, Buffer.from(signature, 'base64url'))).toBe(true);
        expect(request).toMatchObject({request_id: id, operation, operation_version: 1, target, dry_run: false});
        return request;
      },
      async answer(request, result) {
        const envelope = {
          request_id: request.request_id, admin_operation_id: request.admin_operation_id,
          status: 'succeeded', error: null, result, dry_run_preview: null,
          game_ledger_id: `gm-monitoring-${request.request_id}`, audit_event_ids: [],
          effective_revision: 'gm-monitoring-e2e', progress: null, completed_at: new Date().toISOString(),
          agent_id: agentId, agent_build: build,
        };
        const signature = sign(null, Buffer.from(canonical(envelope)), {key: fixture.resultKey, format: 'jwk'});
        expect(await post('results', {...envelope, signature: signature.toString('base64url')})).toEqual({status: 'recorded'});
      },
    });
  } finally {
    tls.destroy();
  }
}

async function visit(page, path, status = 200) {
  expect((await page.goto(path, {waitUntil: 'domcontentloaded'})).status(), path).toBe(status);
}

async function assertPanel(page, project, title) {
  await expect(page.locator('html')).toHaveAttribute('lang', project.metadata.locale);
  await expect(page.getByRole('heading', {level: 1})).toHaveText(title);
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(project.use.viewport.width);
}

async function submitQuery(page, agent, operation, scope) {
  const posted = page.waitForResponse(response => response.request().isNavigationRequest()
    && response.request().method() === 'POST');
  await page.locator(postForm).getByRole('button').click();
  expect((await posted).status()).toBe(303);
  await expect(page).toHaveURL(/[?&]request=[\da-f-]{36}(?:&|$)/);
  return agent.request(operation, scope, new URL(page.url()).searchParams.get('request'));
}

async function showReceipt(page, agent, request, result) {
  await agent.answer(request, result);
  expect((await page.reload({waitUntil: 'domcontentloaded'})).status()).toBe(200);
}

function expectRange(params, hours) {
  expect(Date.parse(params.to) - Date.parse(params.from)).toBe(hours * 3_600_000);
}

test('GM chart presets dispatch their own query and render fixture series for every range @layout @i18n', async (
  {page, monitoringHarness: fixture}, {project},
) => {
  const lang = project.metadata.locale;
  await staffActor(page, fixture, lang, 'game_viewer');
  await withAgent(fixture, async agent => {
    await visit(page, route(charts, {lang}));
    await assertPanel(page, project, copy[lang].charts);
    const presetLinks = page.locator('main nav a');
    expect(await presetLinks.evaluateAll(links => links.map(link => link.getAttribute('href')))).toEqual(
      presets.map(([query]) => route(charts, {lang, query})),
    );

    for (const [query, metrics, shares] of presets) {
      const {request: pinned, result} = vector(`${chartOperation}.${query}`);
      const link = presetLinks.and(page.locator(`a[href="${route(charts, {lang, query})}"]`));
      await agent.heartbeat();
      await link.click();
      await expect(link).toHaveAttribute('aria-current', 'page');
      for (const [range, grain, hours] of ranges) {
        await test.step(`${query} / ${range}`, async () => {
          await agent.heartbeat();
          const form = page.locator(postForm);
          await expect(form.locator('select[name=range] option')).toHaveText(
            lang === 'en' ? ['Last hour', 'Last 24 hours', 'Last 7 days'] : ['Ostatnia godzina', 'Ostatnie 24 godziny', 'Ostatnie 7 dni'],
          );
          await form.locator('select[name=target]').selectOption(worldId);
          await form.locator('select[name=range]').selectOption(range);
          for (const [field, value] of Object.entries(pinned.params.params)) {
            await form.locator(`[name="${field}"]`).fill(String(value));
          }
          const request = await submitQuery(page, agent, chartOperation, {world_id: worldId});
          expect(request.params).toEqual({
            from: expect.any(String), to: expect.any(String), query_id: query,
            grain, params: pinned.params.params,
          });
          expectRange(request.params, hours);
          const bucket = request.params.from;
          const rows = result.rows.map(row => ({...row, bucket_start: bucket}));
          await showReceipt(page, agent, request, {
            ...result, filters: request.params, watermark: request.params.to,
            context: {...result.context, world_id: worldId}, rows,
          });
          const bars = page.locator('main li:has(meter)');
          await expect(bars.locator('span:last-child')).toHaveText(metrics.map(metric => rows[0][metric]));
          for (const [index, bar] of (await bars.all()).entries()) {
            await expect(bar.locator('span').first()).toContainText(bucket);
            const meter = bar.locator('meter');
            await expect(meter).toBeVisible();
            expect(await meter.evaluate(element => element.value)).toBeCloseTo(shares[index], 10);
          }
        });
      }
    }
  });
});

test('GM node telemetry renders the pinned sample and gap @layout @i18n', async (
  {page, monitoringHarness: fixture}, {project},
) => {
  const lang = project.metadata.locale;
  await staffActor(page, fixture, lang, 'game_viewer');
  await withAgent(fixture, async agent => {
    await visit(page, route(nodes, {lang}));
    await page.locator('main').getByRole('link', {name: nodeId, exact: true}).click();
    await assertPanel(page, project, copy[lang].nodes);
    const {result} = vector(nodeOperation);
    await page.locator('select[name=metric]').selectOption(result.metric);
    const request = await submitQuery(page, agent, nodeOperation, {node_id: nodeId});
    expect(request.params).toEqual({
      from: expect.any(String), to: expect.any(String), metric: result.metric, step_seconds: 60,
    });
    expectRange(request.params, 1);
    const sampleTime = new Date(Date.parse(request.params.to) - 30_000).toISOString().replace('.000Z', 'Z');
    const points = result.points.map((point, index) => ({...point, at: [sampleTime, request.params.to][index]}));
    await showReceipt(page, agent, request, {...result, points});
    const rows = page.locator('main tbody tr');
    await expect(rows.locator('td:first-child')).toHaveText(points.map(point => point.at));
    await expect(rows.locator('td:last-child')).toHaveText([String(points[0].value), copy[lang].absent]);
    await expect(rows.first()).toBeVisible();
  });
});

test('GM log tail renders and filters the pinned event and refuses invalid scope and missing grants @layout @i18n', async (
  {page, browser, monitoringHarness: fixture}, {project},
) => {
  const lang = project.metadata.locale;
  await staffActor(page, fixture, lang, 'game_viewer');
  const receiptUrl = await withAgent(fixture, async agent => {
    await visit(page, route(logs, {lang}));
    await assertPanel(page, project, copy[lang].logs);
    const form = page.locator(postForm);
    const csrf = await form.locator('[name=_csrf]').inputValue();
    const headers = {origin: fixture.origin};
    const invalid = await page.request.post(route(logs, {lang}), {
      form: {_csrf: csrf, lang, target: `global:${nodeId}`}, headers, maxRedirects: 0,
    });
    expect(invalid.status()).toBe(400);

    await form.locator('select[name=target]').selectOption(`node:${nodeId}`);
    const request = await submitQuery(page, agent, logOperation, {node_id: nodeId});
    expect(request.params).toEqual({from: expect.any(String), to: expect.any(String), limit: 100});
    expectRange(request.params, 1);
    const {result} = vector(logOperation);
    const lines = result.lines.map(line => ({...line, ts: Date.parse(request.params.to)}));
    await showReceipt(page, agent, request, {...result, lines});
    const receipt = page.url();
    const row = page.locator('#log-lines tr');
    const [line] = lines;
    await expect(row.locator('td')).toHaveText([
      String(line.ts), line.level, line.process, line.module, line.event, '—', '—', '—', '—', '—',
    ]);
    await page.locator('#log-search').fill('no-matching-fixture-event');
    await expect(row).toBeHidden();
    await page.locator('#log-search').fill(line.event);
    await expect(row).toBeVisible();

    // The viewer has alert read access but lacks game.ops.write for ack.
    await visit(page, route(alerts, {lang}));
    const alertForm = page.locator(postForm);
    await alertForm.locator('select[name=scope]').selectOption(`node:${nodeId}`);
    const alertRequest = await submitQuery(page, agent, alertOperation, {node_id: nodeId});
    expect(alertRequest.params).toEqual({limit: 25});
    const {result: alertResult} = vector(alertOperation);
    const [alert] = alertResult.alerts;
    await showReceipt(page, agent, alertRequest, {
      ...alertResult, alerts: [{...alert, node_id: nodeId, opened_at: alertRequest.issued_at}],
    });
    await expect(page.getByRole('cell', {name: alert.alert_id, exact: true})).toBeVisible();
    await expect(page.locator('form[action^="/console/monitoring/alerts/ack"]')).toHaveCount(0);
    const ack = await page.request.post(route(`${alerts}/ack`, {lang}), {
      form: {
        _csrf: await alertForm.locator('[name=_csrf]').inputValue(),
        lang, request: alertRequest.request_id, alert_id: alert.alert_id,
      },
      headers, maxRedirects: 0,
    });
    expect(ack.status()).toBe(403);
    return receipt;
  });

  const otherStaff = await browser.newContext({
    baseURL: fixture.origin, locale: lang, viewport: project.use.viewport,
  });
  try {
    const restricted = await otherStaff.newPage();
    await staffActor(restricted, fixture, lang, 'game_viewer');
    await visit(restricted, receiptUrl);
    await expect(restricted.locator('#log-result-state')).toHaveText(copy[lang].absent);
    await expect(restricted.locator('#log-lines')).toHaveCount(0);

    await staffActor(restricted, fixture, lang, 'game_analyst');
    await visit(restricted, route(charts, {lang}));
    await visit(restricted, receiptUrl, 403);
  } finally {
    await otherStaff.close();
  }
});

const defaultTest = test.extend({
  monitoringEnabled: [false, {option: true, scope: 'worker'}],
});

defaultTest('monitoring routes return 404 for authorized staff with the console flag unset @layout @i18n', async (
  {page, monitoringHarness: fixture}, {project},
) => {
  const lang = project.metadata.locale;
  await staffActor(page, fixture, lang, 'game_viewer');
  await visit(page, '/admin');
  for (const path of routes) {
    await visit(page, route(path, {lang}), 404);
  }
});
