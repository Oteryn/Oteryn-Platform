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
  for (const file of ['inventory.json', 'mutation/forms.json', 'ledger/capture.mjs', 'ledger/forms.json', 'ledger/report.mjs']) {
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

test('ledger reporter replays a saved Playwright output directory', t => {
  const { directory, env, run, saveResults, saveHits } = fixture(t);
  saveResults(join(directory, 'test-results/results.json'));
  saveHits();
  const saved = join(directory, 'saved-run');
  mkdirSync(saved);
  cpSync(join(directory, 'test-results/results.json'), join(saved, 'results.json'));
  cpSync(join(directory, 'test-results/ledger'), join(saved, 'ledger'), { recursive: true });
  rmSync(join(directory, 'test-results'), { recursive: true });
  // The explicit directory wins over the coverage launcher's reporter output.
  env.PLAYWRIGHT_JSON_OUTPUT_FILE = join(directory, 'missing.json');

  for (const args of [['--results-dir'], ['--results-dir', '--gate']]) {
    const refused = run(...args);
    assert.equal(refused.status, 1, refused.stderr);
    assert.ok(refused.stderr.includes('Supply the Playwright output directory after --results-dir.'), refused.stderr);
  }
  assert.equal(existsSync(join(directory, 'ledger.json')), false);

  const report = run('--results-dir', saved);
  assert.equal(report.status, 0, report.stderr);
  const { rows } = JSON.parse(readFileSync(join(directory, 'ledger.json'), 'utf8'));
  const search = rows.find(row => row.id.startsWith('R-') && row.route === '/search' && row.method === 'GET');
  assert.deepEqual(search.evidence.map(hit => hit.status), [200, 403]);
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

test('Bazaar item detail uses one GET row and the gate still requires the fallback POSTs', t => {
  const { directory, run, saveResults, saveHits } = fixture(t);
  const items = '/{lang}/bazaar/items';
  const canonical = `${items}/{listing}`;
  const alias = `${items}/{id}`;
  saveResults(join(directory, 'test-results/results.json'));
  saveHits([canonical]);

  const report = run('--gate');
  assert.equal(report.status, 1, report.stderr);
  const { rows } = JSON.parse(readFileSync(join(directory, 'ledger.json'), 'utf8'));
  const detail = rows.filter(row => row.method === 'GET' && [canonical, alias].includes(row.route));
  assert.deepEqual(detail.map(({ id, route, hit }) => ({ id, route, hit })), [
    { id: 'R-bazaar-82908904463903', route: canonical, hit: true },
  ]);

  const fallbackPosts = [
    [items, 'F-bazaar-46767873991968'],
    ...[
      ['accept', '160340630540621'], ['bid', '140015055205774'], ['buy-now', '250676990346223'],
      ['cancel', '86148115874390'], ['offer', '221617554685096'], ['publish', '231195288605257'],
      ['reject', '187660078956952'], ['renew', '23275926065244'],
    ].map(([action, id]) => [`${alias}/${action}`, `F-bazaar-${id}`]),
    [items, 'R-bazaar-13638167717685'],
    [`${alias}/{action}`, 'R-bazaar-37444044833527'],
  ];
  const gaps = report.stderr.split('\n');
  for (const [path, id] of fallbackPosts) {
    assert.ok(gaps.includes(`${id} POST ${path}`), id);
  }
});
