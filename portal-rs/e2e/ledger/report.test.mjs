import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {test} from 'node:test';
import {fileURLToPath} from 'node:url';
import {inventoryDigest} from './capture.mjs';

test('launcher capture credits only matching Playwright attempts in durable reports', t => {
  const run = mkdtempSync(join(tmpdir(), 'portal-ledger-launcher-'));
  t.after(() => rmSync(run, {recursive: true}));
  const hits = join(run, 'ledger-hits');
  mkdirSync(hits);
  const env = {
    ...process.env,
    PLAYWRIGHT_JSON_OUTPUT_FILE: join(run, 'playwright.json'),
    PORTAL_E2E_LEDGER_HITS: hits,
    PORTAL_E2E_LEDGER_REPORT_DIR: run,
  };
  const report = (...args) => execFileSync(process.execPath, [fileURLToPath(new URL('./report.mjs', import.meta.url)), ...args],
    {env, cwd: run, stdio: 'pipe'});
  const capture = {
    revision: 'a'.repeat(40), clean: true, inventory: inventoryDigest(), runId: '10000000-0000-4000-8000-000000000000',
  };
  const spec = 'specs/ledger.spec.mjs';
  writeFileSync(env.PLAYWRIGHT_JSON_OUTPUT_FILE, JSON.stringify({
    config: {configFile: '/capture/e2e/playwright.config.mjs', rootDir: '/capture/e2e/specs', metadata: {ledger: capture}},
    suites: [{title: 'ledger.spec.mjs', suites: [{title: 'search', specs: [{
      file: 'ledger.spec.mjs', title: 'submits', tests: [
        {projectName: 'pl-1440', expectedStatus: 'passed', results: [
          {status: 'timedOut', workerIndex: 0, retry: 0}, {status: 'passed', workerIndex: 1, retry: 1},
        ]},
        {projectName: 'en-390', expectedStatus: 'passed', results: [{status: 'passed', workerIndex: 2, retry: 0}]},
        {projectName: 'en-1440', expectedStatus: 'failed', results: [{status: 'passed', workerIndex: 3, retry: 0}]},
      ],
    }]}]}],
  }));
  const hit = {
    capture, route_pattern: '/search', method: 'GET', status: 200, actor: 'anonymous', credential: 'none',
    form_action: {action: '/search', buttons: [null]},
    spec, test: 'search › submits', project: 'pl-1440', worker: 1, retry: 1,
  };
  const save = (file, ...rows) => writeFileSync(join(hits, file), rows.map(row => JSON.stringify(row)).join('\n'));
  save('pl-1440-1.jsonl', hit, {...hit, status: 401, worker: 0}, {...hit, status: 404, retry: 0},
    {...hit, status: 422, spec: 'specs/other.spec.mjs'}, {...hit, status: 400, test: 'search › unrelated'},
    {...hit, status: null});
  save('pl-1440-0.jsonl', {...hit, status: 201, worker: 0, retry: 0});
  save('en-390-2.jsonl', {...hit, status: 403, project: 'en-390', worker: 2, retry: 0},
    {...hit, status: 202, project: 'pl-390', worker: 2, retry: 0});
  save('en-1440-3.jsonl', {...hit, status: 204, project: 'en-1440', worker: 3, retry: 0});

  const json = join(run, 'ledger.json');
  const markdown = join(run, 'LEDGER.md');
  const reject = (row, message) => {
    save('z-bad.jsonl', row);
    assert.throws(report, error => error.status === 1 && error.stderr.toString().includes(message));
    assert.equal(existsSync(json), false);
    assert.equal(existsSync(markdown), false);
  };
  reject({...hit, status: null, capture: {...capture, runId: '20000000-0000-4000-8000-000000000000'}},
    'Ledger captures do not match the Playwright run.');
  reject({...hit, capture: undefined}, 'Ledger captures do not match the Playwright run.');
  reject({...hit, credential: undefined}, 'Ledger capture uses outdated evidence rules.');
  reject({capture, recorder_errors: ['session actor lookup']}, 'Ledger capture failed');
  rmSync(join(hits, 'z-bad.jsonl'));

  report();
  const reportJson = readFileSync(json, 'utf8');
  const reportMarkdown = readFileSync(markdown, 'utf8');
  const ledger = JSON.parse(reportJson);
  assert.deepEqual(ledger.capture, capture);
  const search = ledger.rows.filter(row => (row.action ?? row.route) === '/search' && row.method === 'GET');
  assert.deepEqual(search.map(row => row.id[0]).sort(), ['F', 'R']);
  for (const row of search) {
    assert.equal(row.hit, true);
    assert.equal(row.http_2xx_or_3xx, true);
    assert.equal(row.http_selected_4xx, true);
    assert.deepEqual(row.evidence.map(({status, projects}) => [status, projects]), [[200, ['pl-1440']], [403, ['en-390']]]);
    assert.ok(reportMarkdown.split('\n').some(line => line.startsWith(`| ${row.id} |`) &&
      line.includes('anonymous [none] 200, anonymous [none] 403 | Yes | Yes |')));
  }
  assert.ok(reportMarkdown.includes(`Tested revision \`${capture.revision}\`, run \`${capture.runId}\`.`));
  report();
  assert.equal(readFileSync(json, 'utf8'), reportJson);
  assert.equal(readFileSync(markdown, 'utf8'), reportMarkdown);
  assert.throws(() => report('--gate'), error => error.status === 1 && /R-\S+ GET /.test(error.stderr.toString()));
  assert.equal(readFileSync(json, 'utf8'), reportJson);
  assert.equal(readFileSync(markdown, 'utf8'), reportMarkdown);
});

test('coverage requires a response from the matching passing attempt', t => {
  const directory = mkdtempSync(join(tmpdir(), 'portal-ledger-report-'));
  t.after(() => rmSync(directory, {recursive: true}));
  mkdirSync(join(directory, 'ledger'));
  mkdirSync(join(directory, 'test-results/ledger'), {recursive: true});
  mkdirSync(join(directory, 'mutation'));
  for (const file of ['inventory.json', 'mutation/forms.json', 'ledger/capture.mjs', 'ledger/forms.json', 'ledger/report.mjs']) {
    cpSync(new URL(`../${file}`, import.meta.url), join(directory, file));
  }

  const result = (status, workerIndex, retry) => ({status, workerIndex, retry});
  const run = (projectName, expectedStatus, results) => ({projectName, expectedStatus, results});
  const spec = (title, tests) => ({file: 'specs/ledger.spec.mjs', title, tests});
  const suites = [{suites: [{title: 'search', specs: [
    spec('submits', [
      run('pl-1440', 'passed', [result('timedOut', 0, 0), result('passed', 1, 1)]),
      run('en-390', 'passed', [result('failed', 2, 0)]),
    ]),
    spec('expected failure', [run('pl-1440', 'failed', [result('failed', 1, 0)])]),
  ]}]}];
  const baselineCapture = {
    revision: 'a'.repeat(40), runId: '10000000-0000-4000-8000-000000000000', clean: true, inventory: inventoryDigest(),
  };
  const candidateCapture = {...baselineCapture, runId: '20000000-0000-4000-8000-000000000000'};
  const config = {configFile: join(directory, 'playwright.config.mjs'), rootDir: directory};
  const results = join(directory, 'test-results/results.json');
  const captureFile = join(directory, 'test-results/ledger/requests.jsonl');
  const env = {...process.env};
  delete env.PLAYWRIGHT_JSON_OUTPUT_FILE;
  delete env.PORTAL_E2E_LEDGER_HITS;
  delete env.PORTAL_E2E_LEDGER_REPORT_DIR;
  const report = (...args) => execFileSync(process.execPath, [join(directory, 'ledger/report.mjs'), ...args], {env, stdio: 'pipe'});
  const saveResults = ledger => writeFileSync(results, JSON.stringify({config: {...config, metadata: {ledger}}, suites}));
  const saveCaptures = (requests, capture) => writeFileSync(captureFile, requests.map(row =>
    JSON.stringify({...row, capture})).join('\n'));
  const rejects = (message, ...args) => assert.throws(() => report(...args),
    error => error.status === 1 && error.stderr.toString().includes(message));

  const hit = {
    route_pattern: '/search', method: 'GET', status: 200, actor: 'anonymous', credential: 'none',
    form_action: {action: '/search', buttons: [null]},
    spec: 'specs/ledger.spec.mjs', test: 'search › submits', project: 'pl-1440', worker: 1, retry: 1,
  };
  const requests = [
    hit,
    {...hit, route_pattern: '/admin/console/enforcement/step-up', method: 'POST', status: 303,
      form_action: {action: '/admin/console/enforcement/step-up', buttons: [null]}},
    {...hit, route_pattern: '/account/recovery-key', method: 'POST', form_action: null, worker: 0, retry: 0},
    {...hit, project: 'en-390', worker: 2, retry: 0},
    {...hit, test: 'search › expected failure', retry: 0},
    {...hit, status: null},
  ];
  saveResults(baselineCapture);
  saveCaptures(requests, baselineCapture);
  report();

  const {rows, capture} = JSON.parse(readFileSync(join(directory, 'ledger/ledger.json')));
  assert.deepEqual(capture, baselineCapture);
  const search = rows.find(row => row.id === 'F-web-26667257346850');
  assert.deepEqual(search.evidence, [{
    actor: 'anonymous', credential: 'none', status: 200, projects: ['pl-1440'],
    cases: [{spec: hit.spec, test: hit.test, project: 'pl-1440'}],
  }]);
  assert.equal(rows.find(row => row.id === 'R-identity-145836777639757').hit, false);
  assert.deepEqual(rows.filter(row => row.method === 'POST' &&
    (row.action ?? row.route) === '/admin/console/enforcement/step-up')
    .map(row => [row.id[0], row.hit]).sort(), [['F', true], ['R', true]]);
  assert.deepEqual(rows.filter(row => row.id.startsWith('R-') && row.method === 'POST' &&
    row.route.startsWith('/admin/pages/{slug}/')).map(row => row.route).sort(), [
    '/admin/pages/{slug}/{lang}', '/admin/pages/{slug}/{lang}/revisions/{source}/restore',
  ]);

  saveResults(candidateCapture);
  rejects('Ledger captures do not match the Playwright run.', '--delta');
  saveCaptures([{recorder_errors: ['session actor lookup']}], candidateCapture);
  rejects('Ledger capture failed');

  const loot = {...hit, route_pattern: '/{lang}/wiki/calculators', form_action: {
    action: '/{lang}/wiki/calculators', buttons: [null], operation: {name: 'calculator', value: 'loot'},
  }};
  saveCaptures([loot], candidateCapture);
  report('--delta'); // The report directory is outside any checkout.
  const delta = readFileSync(join(directory, 'ledger/DELTA.md'), 'utf8');
  assert.ok(delta.includes(`Tested revision \`${candidateCapture.revision}\`, run \`${candidateCapture.runId}\`. Baseline run \`${baselineCapture.runId}\`.`));
  const [gained, unhit] = delta.split('## Baseline gaps still unhit');
  assert.match(gained, /\| F-[^\n]+calculator=loot/);
  for (const operation of ['experience', 'stamina', 'training']) {
    assert.ok(!gained.includes(`calculator=${operation}`));
    assert.ok(unhit.includes(`calculator=${operation}`));
  }

  saveResults(baselineCapture);
  saveCaptures([loot], baselineCapture);
  rejects('The baseline must be a separate Playwright run of the same captured revision.', '--delta');

  const otherRevision = {...candidateCapture, revision: 'b'.repeat(40)};
  saveResults(otherRevision);
  saveCaptures([loot], otherRevision);
  rejects('The baseline must be a separate Playwright run of the same captured revision.', '--delta');

  const dirty = {...candidateCapture, clean: false};
  saveResults(dirty);
  saveCaptures([loot], dirty);
  rejects('Ledger evidence requires a clean checkout at capture time.');

  const otherInventory = {...candidateCapture, inventory: '0'.repeat(64)};
  saveResults(otherInventory);
  saveCaptures([loot], otherInventory);
  rejects('The route and form inventory does not match the Playwright capture.');
});
