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
    directory, env, capture, hit, results,
    run: () => spawnSync(process.execPath, [join(directory, 'ledger/report.mjs')], { env, encoding: 'utf8' }),
    saveResults: file => writeFileSync(file, JSON.stringify(results)),
    saveHits: (hits = [200, 403].map(status => ({ ...hit, status })), file = 'requests.jsonl') =>
      writeFileSync(join(directory, 'test-results/ledger', file), hits.map(row => JSON.stringify(row)).join('\n') + '\n'),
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

test('ledger reporter credits only matching passed retries and preserves intentional HTTP refusals', t => {
  const { directory, hit, results, run, saveResults, saveHits } = fixture(t);
  const spec = results.suites[0].specs[0];
  const attempt = (status, workerIndex, retry) => ({ status, workerIndex, retry });
  spec.tests[0].results = [attempt('failed', 0, 0), attempt('passed', 1, 1)];
  spec.tests.push({ projectName: 'en-390', expectedStatus: 'passed', results: [attempt('passed', 2, 0)] });
  results.suites[0].specs.push({ ...spec, title: 'expected to fail', tests: [{
    projectName: hit.project, expectedStatus: 'failed', results: [attempt('passed', 3, 0)],
  }] });
  saveResults(join(directory, 'test-results/results.json'));

  const form_action = { action: '/search', buttons: [null] };
  const response = { ...hit, form_action, status: 200 };
  saveHits([response], 'pl-1440-0.jsonl');
  saveHits([
    { ...response, worker: 1, retry: 1, status: 201 },
    { ...response, worker: 1, retry: 0, status: 202 },
    { ...response, worker: 1, retry: 1, status: null },
  ], 'pl-1440-1.jsonl');
  saveHits([
    { ...response, project: 'en-390', worker: 2, status: 403 },
    { ...response, worker: 2, status: 401 },
  ], 'en-390-2.jsonl');
  saveHits([{ ...response, test: 'expected to fail', worker: 3, status: 422 }], 'pl-1440-3.jsonl');

  const report = run();
  assert.equal(report.status, 0, report.stderr);
  const json = readFileSync(join(directory, 'ledger.json'), 'utf8');
  const markdown = readFileSync(join(directory, 'LEDGER.md'), 'utf8');
  const search = JSON.parse(json).rows.filter(row => row.route === '/search' && row.method === 'GET');
  assert.deepEqual(search.map(row => row.id[0]).sort(), ['F', 'R']);
  for (const row of search) {
    assert.deepEqual(row.evidence.map(({ status, projects }) => [status, projects]), [[201, ['pl-1440']], [403, ['en-390']]]);
    assert.ok(markdown.includes(`| ${row.id} | GET \`/search\` | ${row.action ? 'Unnamed' : '—'} | anonymous [none] 201, anonymous [none] 403 | Yes | Yes |`));
  }

  const replay = run();
  assert.equal(replay.status, 0, replay.stderr);
  assert.equal(readFileSync(join(directory, 'ledger.json'), 'utf8'), json);
  assert.equal(readFileSync(join(directory, 'LEDGER.md'), 'utf8'), markdown);
});

test('ledger reporter refuses invalid saved captures before writing reports', async t => {
  for (const [name, invalid, diagnostic] of [
    ['other run without a response', ({ capture }) => ({ status: null, capture: { ...capture, runId: '20000000-0000-4000-8000-000000000000' } }), 'Ledger captures do not match'],
    ['other revision', ({ capture }) => ({ capture: { ...capture, revision: 'b'.repeat(40) } }), 'Ledger captures do not match'],
    ['other inventory', ({ capture }) => ({ capture: { ...capture, inventory: '0'.repeat(64) } }), 'Ledger captures do not match'],
    ['dirty capture', ({ capture }) => ({ capture: { ...capture, clean: false } }), 'Ledger captures do not match'],
    ['missing capture', () => ({ capture: undefined }), 'Ledger captures do not match'],
    ['outdated evidence', () => ({ credential: undefined }), 'outdated evidence rules'],
    ['missing HTTP status', () => ({ status: undefined }), 'invalid HTTP status'],
    ['recorder error', () => ({ recorder_errors: ['session actor lookup'], status: undefined, worker: 1 }), 'Ledger capture failed'],
  ]) {
    await t.test(name, t => {
      const input = fixture(t);
      const { directory, env, hit, run, saveResults, saveHits } = input;
      env.PLAYWRIGHT_JSON_OUTPUT_FILE = join(directory, 'playwright.json');
      env.PORTAL_E2E_LEDGER_HITS = join(directory, 'test-results/ledger');
      saveResults(env.PLAYWRIGHT_JSON_OUTPUT_FILE);
      saveHits([{ ...hit, status: 200 }, { ...hit, status: 403, ...invalid(input) }]);

      const report = run();
      assert.equal(report.status, 1, report.stderr);
      assert.ok(report.stderr.includes(diagnostic), report.stderr);
      assert.equal(existsSync(join(directory, 'ledger.json')), false);
      assert.equal(existsSync(join(directory, 'LEDGER.md')), false);
    });
  }
});
