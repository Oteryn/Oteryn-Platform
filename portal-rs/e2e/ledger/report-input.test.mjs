import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { inventoryDigest } from './capture.mjs';

function fixture(t) {
  const directory = mkdtempSync(join(tmpdir(), 'portal-ledger-input-'));
  t.after(() => rmSync(directory, { recursive: true }));
  for (const subdirectory of ['ledger', 'mutation', 'test-results/ledger']) {
    mkdirSync(join(directory, subdirectory), { recursive: true });
  }
  for (const file of ['inventory.json', 'mutation/forms.json', 'mutation/bazaar-fallback.json', 'ledger/capture.mjs', 'ledger/forms.json', 'ledger/report.mjs']) {
    cpSync(new URL(`../${file}`, import.meta.url), join(directory, file));
  }

  const capture = {
    revision: 'a'.repeat(40), runId: '10000000-0000-4000-8000-000000000000', clean: true, inventory: inventoryDigest(),
  };
  const spec = 'specs/ledger.spec.mjs';
  const project = 'pl-1440';
  const title = 'search';
  const results = {
    config: { configFile: join(directory, 'playwright.config.mjs'), rootDir: directory, metadata: { ledger: capture } },
    suites: [{ specs: [{ file: spec, title, tests: [{
      projectName: project, expectedStatus: 'passed', results: [{ status: 'passed', workerIndex: 0, retry: 0 }],
    }] }] }],
  };
  const hit = {
    capture, spec, test: title, project, worker: 0, retry: 0,
    route_pattern: '/search', method: 'GET', actor: 'anonymous', credential: 'none',
  };
  const env = { ...process.env, PORTAL_E2E_LEDGER_REPORT_DIR: directory };
  delete env.PORTAL_E2E_LEDGER_HITS;
  delete env.PLAYWRIGHT_JSON_OUTPUT_FILE;
  return {
    directory, env, capture,
    run: (...args) => spawnSync(process.execPath, [join(directory, 'ledger/report.mjs'), ...args], { env, encoding: 'utf8' }),
    saveResults: file => writeFileSync(file, JSON.stringify(results)),
    saveHits: (paths = [hit.route_pattern]) => writeFileSync(join(directory, 'test-results/ledger/requests.jsonl'),
      paths.flatMap(route_pattern => [200, 403].map(status => JSON.stringify({ ...hit, route_pattern, status }))).join('\n') + '\n'),
  };
}

test('ledger reporter writes both reports from completed Playwright evidence', async t => {
  for (const [name, file] of [['coverage launcher', 'playwright.json'], ['local fallback', 'test-results/results.json']]) {
    await t.test(name, t => {
      const { directory, env, capture, run, saveResults, saveHits } = fixture(t);
      const resultsPath = join(directory, file);
      if (name === 'coverage launcher') env.PLAYWRIGHT_JSON_OUTPUT_FILE = resultsPath;
      saveResults(resultsPath);
      saveHits();

      const report = run();
      assert.equal(report.status, 0, report.stderr);
      const { rows } = JSON.parse(readFileSync(join(directory, 'ledger.json'), 'utf8'));
      const search = rows.find(row => row.id.startsWith('R-') && row.route === '/search' && row.method === 'GET');
      assert.deepEqual(search.evidence.map(hit => hit.status), [200, 403]);
      assert.equal(search.http_2xx_or_3xx, true);
      assert.equal(search.http_selected_4xx, true);
      assert.ok(readFileSync(join(directory, 'LEDGER.md'), 'utf8').includes(capture.runId));
    });
  }
});

test('qualified Bazaar ledger gate keeps active routes and drops fallback rows', t => {
  const { directory, run, saveResults, saveHits } = fixture(t);
  const catalog = '/{lang}/bazaar/items';
  const legacyActions = ['accept', 'reject', 'publish', 'renew', 'cancel', 'bid', 'offer', 'buy-now'];
  const legacyPosts = new Set([
    catalog, `${catalog}/{id}/{action}`, ...legacyActions.map(action => `${catalog}/{id}/${action}`),
  ]);
  saveResults(join(directory, 'test-results/results.json'));
  saveHits([catalog, `${catalog}/{listing}`]);

  const report = run('--gate');
  assert.equal(report.status, 1, report.stderr);
  const { rows } = JSON.parse(readFileSync(join(directory, 'ledger.json'), 'utf8'));
  const legacyRows = rows.filter(row => row.method === 'POST'
    ? legacyPosts.has(row.action ?? row.route)
    : row.method === 'GET' && row.route === `${catalog}/{id}`);
  assert.deepEqual(legacyRows.map(row => row.id), []);
  for (const path of [catalog, `${catalog}/{listing}`]) {
    assert.equal(rows.find(row => row.method === 'GET' && row.route === path)?.hit, true, path);
  }
  assert.match(report.stderr, /POST \/\{lang\}\/account\/bazaar\/sell/);
  const mutations = JSON.parse(readFileSync(join(directory, 'mutation/forms.json'), 'utf8'));
  assert.ok(!mutations.routes.some(route => route.route.startsWith(catalog)));
  assert.ok(!mutations.forms.some(form => /^templates\/bazaar\/(item|new)\.html:/.test(form.source)));
});

test('ledger reporter refuses missing Playwright results or request evidence', t => {
  const { directory, env, run, saveResults } = fixture(t);
  const resultsPath = join(directory, 'playwright.json');
  env.PLAYWRIGHT_JSON_OUTPUT_FILE = resultsPath;
  saveResults(join(directory, 'test-results/results.json'));

  let report = run();
  assert.equal(report.status, 1, report.stderr);
  assert.ok(report.stderr.includes(`No Playwright JSON results at ${resultsPath}`), report.stderr);
  saveResults(resultsPath);

  report = run();
  assert.equal(report.status, 1, report.stderr);
  assert.ok(report.stderr.includes(`No Playwright ledger evidence in ${join(directory, 'test-results/ledger')}`), report.stderr);
  assert.equal(existsSync(join(directory, 'ledger.json')), false);
  assert.equal(existsSync(join(directory, 'LEDGER.md')), false);
});

test('ledger reporter credits every ADM3 GET route in the committed inventory', t => {
  const { directory, run, saveResults, saveHits } = fixture(t);
  const paths = [
    '/console/monitoring/nodes', '/console/monitoring/logs', '/console/monitoring/logs.js',
    '/console/monitoring/alerts', '/console/analytics/query-charts', '/console/worlds/daily',
  ];
  saveResults(join(directory, 'test-results/results.json'));
  saveHits(paths);
  const report = run();
  assert.equal(report.status, 0, report.stderr);
  const { rows } = JSON.parse(readFileSync(join(directory, 'ledger.json'), 'utf8'));
  for (const path of paths) {
    const row = rows.find(row => row.id.startsWith('R-') && row.route === path && row.method === 'GET');
    assert.equal(row?.hit, true, path);
    assert.deepEqual(row.evidence.map(hit => hit.status), [200, 403]);
  }
});
