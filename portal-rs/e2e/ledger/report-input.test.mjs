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
    saveResults: (file, suites = results.suites) => writeFileSync(file, JSON.stringify({ ...results, suites })),
    saveHits: (rows = [{ status: 200 }, { status: 403 }], file = 'requests.jsonl') =>
      writeFileSync(join(directory, 'test-results/ledger', file),
        rows.map(row => JSON.stringify({ ...hit, ...row })).join('\n') + '\n'),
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

test('ledger reporter credits only the submitted operation in JSON, Markdown and the gate', t => {
  const { directory, run, saveResults, saveHits } = fixture(t);
  saveResults(join(directory, 'test-results/results.json'));

  const forms = JSON.parse(readFileSync(new URL('./forms.json', import.meta.url)));
  const operations = forms.filter(form => form.operation);
  const submission = ({ action, method, route_pattern, buttons, operation }, status) => ({
    method, route_pattern, status, form_action: { action, buttons, operation },
  });
  const loot = operations.find(form => form.operation.value === 'loot');
  const assign = operations.find(form => form.operation.value === 'assign_ticket');
  const missing = submission({ ...loot, operation: undefined }, 400);
  const unknown = submission({ ...assign, operation: { ...assign.operation, value: 'unknown' } }, 422);
  const report = () => JSON.parse(readFileSync(join(directory, 'ledger.json'), 'utf8'));
  const gate = () => {
    const result = run('--gate');
    assert.equal(result.status, 1, result.stderr);
    return result.stderr.split('\n');
  };
  const operationRows = () => report().rows.filter(row => row.operation);

  saveHits([missing, unknown, { status: 200, form_action: { action: '/search', buttons: [null] } }]);
  const gaps = gate();
  const search = report().rows.find(row => row.action === '/search' && row.button === null);
  assert.deepEqual(search.evidence.map(hit => hit.status), [200]);
  const originalRows = operationRows();
  assert.ok(originalRows.length >= 15);
  for (const row of originalRows) {
    assert.deepEqual(row.evidence, [], row.id);
    assert.ok(gaps.some(line => line.startsWith(`${row.id} `)), row.id);
  }

  saveHits([submission(loot, 200), submission(assign, 303), submission(assign, 403)], 'submissions.jsonl');
  const remaining = gate();
  const rows = operationRows();
  assert.deepEqual(rows.map(row => row.id), originalRows.map(row => row.id));
  const markdown = readFileSync(join(directory, 'LEDGER.md'), 'utf8').split('\n');
  const expectedStatuses = new Map([['calculator=loot', [200]], ['action=assign_ticket', [303, 403]]]);
  for (const row of rows) {
    const label = `${row.operation.name}=${row.operation.value}`;
    const statuses = expectedStatuses.get(label) ?? [];
    assert.deepEqual(row.evidence.map(hit => hit.status), statuses, label);
    assert.equal(row.hit, statuses.length > 0, label);
    assert.equal(remaining.some(line => line.startsWith(`${row.id} `)), statuses.length === 0, label);
    const entry = markdown.find(line => line.startsWith(`| ${row.id} |`));
    assert.ok(entry.includes(label), label);
    assert.ok(entry.endsWith(`| ${statuses.length ? 'Yes' : 'No'} | ${statuses.includes(403) ? 'Yes' : 'No'} |`), entry);
  }

  saveHits(operations.map(form => submission(form, 200)), 'submissions.jsonl');
  const finalGaps = gate();
  for (const row of operationRows()) {
    assert.deepEqual(row.evidence.map(hit => hit.status), [200], row.id);
    assert.ok(!finalGaps.some(line => line.startsWith(`${row.id} `)), row.id);
  }
});

test('training coverage requires a passing, expected-to-pass attempt in each locale', t => {
  const { directory, env, run, saveResults, saveHits } = fixture(t);
  env.PLAYWRIGHT_JSON_OUTPUT_FILE = join(directory, 'playwright.json');
  const spec = 'specs/ledger-unhit-calculator.spec.mjs';
  const title = 'calculator submits the training form';
  const projects = ['pl-1440', 'en-390'];
  const attempt = (status, workerIndex, retry) => ({ status, workerIndex, retry });
  saveResults(env.PLAYWRIGHT_JSON_OUTPUT_FILE, [{ specs: [
    { file: spec, title, tests: projects.map((projectName, index) => ({
      projectName, expectedStatus: 'passed',
      results: [attempt('failed', index, 0), attempt('passed', index + 2, 1)],
    })) },
    { file: spec, title: 'expected failure', tests: [{
      projectName: projects[0], expectedStatus: 'failed', results: [attempt('passed', 4, 0)],
    }] },
  ] }]);
  const action = '/{lang}/wiki/calculators';
  const submission = {
    spec, test: title, route_pattern: action, status: 200,
    form_action: { action, buttons: [null], operation: { name: 'calculator', value: 'training' } },
  };
  for (const [index, project] of projects.entries()) {
    saveHits([
      { ...submission, project, worker: index, retry: 0 },
      { ...submission, project, worker: index, retry: 1 },
      { ...submission, project, worker: index + 2, retry: 0 },
    ], `${project}-${index}.jsonl`);
  }
  saveHits([{ ...submission, project: projects[0], test: 'expected failure', worker: 4 }], 'expected-failure.jsonl');

  const training = () => {
    const { rows } = JSON.parse(readFileSync(join(directory, 'ledger.json'), 'utf8'));
    return rows.find(row => row.operation?.name === 'calculator' && row.operation.value === 'training');
  };
  const markdownRow = id => readFileSync(join(directory, 'LEDGER.md'), 'utf8')
    .split('\n').find(line => line.startsWith(`| ${id} |`));
  const runGate = () => {
    const result = run('--gate');
    assert.equal(result.status, 1, result.stderr);
    return result.stderr.split('\n');
  };
  const gaps = runGate();
  const { id, evidence, hit } = training();
  assert.deepEqual(evidence, []);
  assert.equal(hit, false);
  assert.ok(gaps.some(line => line.startsWith(`${id} `)));
  assert.match(markdownRow(id), /calculator=training.*\| — \| No \| No \|$/);

  for (const [index, project] of projects.entries()) {
    const passingHit = { ...submission, project, worker: index + 2, retry: 1, status: 503 };
    saveHits([passingHit, passingHit], `${project}-${index + 2}.jsonl`);
  }
  const remaining = runGate();
  assert.equal(training().hit, true);
  assert.deepEqual(training().evidence, [{
    actor: 'anonymous', credential: 'none', status: 503, projects: [...projects].sort(),
    cases: [...projects].sort().map(project => ({ spec, test: title, project })),
  }]);
  assert.ok(!remaining.some(line => line.startsWith(`${id} `)));
  assert.match(markdownRow(id), /calculator=training.*\| anonymous \[none\] 503 \| No \| No \|$/);
});

test('ledger reporter refuses stale or missing capture provenance before writing reports', async t => {
  for (const field of ['runId', 'revision', 'inventory', 'clean', 'missing']) {
    await t.test(field, t => {
      const { directory, capture, run, saveResults, saveHits } = fixture(t);
      saveResults(join(directory, 'test-results/results.json'));
      saveHits();
      const changed = {
        runId: '20000000-0000-4000-8000-000000000000',
        revision: 'b'.repeat(40),
        inventory: '0'.repeat(64),
        clean: false,
      };
      const action = '/{lang}/wiki/calculators';
      saveHits([{
        capture: field === 'missing' ? undefined : { ...capture, [field]: changed[field] },
        route_pattern: action, status: 200,
        form_action: { action, buttons: [null], operation: { name: 'calculator', value: 'training' } },
      }], 'stale.jsonl');

      const result = run();
      assert.equal(result.status, 1, result.stderr);
      assert.match(result.stderr, /Ledger captures do not match the Playwright run\./);
      assert.equal(existsSync(join(directory, 'ledger.json')), false);
      assert.equal(existsSync(join(directory, 'LEDGER.md')), false);
    });
  }
});
