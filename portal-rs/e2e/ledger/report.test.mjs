import assert from 'node:assert/strict';
import {execFileSync, spawnSync} from 'node:child_process';
import {cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {dirname, join} from 'node:path';
import {test} from 'node:test';
import {inventoryDigest} from './capture.mjs';

function copyReport(t) {
  const directory = mkdtempSync(join(tmpdir(), 'portal-ledger-report-'));
  t.after(() => rmSync(directory, {recursive: true}));
  mkdirSync(join(directory, 'ledger'));
  mkdirSync(join(directory, 'mutation'));
  for (const file of ['inventory.json', 'mutation/forms.json', 'ledger/capture.mjs', 'ledger/forms.json', 'ledger/report.mjs']) {
    cpSync(new URL(`../${file}`, import.meta.url), join(directory, file));
  }

  return directory;
}

function runReport(directory, overrides = {}) {
  const env = {...process.env};
  delete env.PLAYWRIGHT_JSON_OUTPUT_FILE;
  delete env.PORTAL_E2E_LEDGER_HITS;
  delete env.PORTAL_E2E_LEDGER_REPORT_DIR;
  return (...args) => execFileSync(process.execPath, [join(directory, 'ledger/report.mjs'), ...args], {
    cwd: directory, env: {...env, ...overrides}, stdio: 'pipe',
  });
}

test('coverage requires a response from the matching passing attempt', t => {
  const directory = copyReport(t);
  mkdirSync(join(directory, 'test-results/ledger'), {recursive: true});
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
  const report = runReport(directory);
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
  const confirmationRoute = '/{lang}/admin/moderation/enforcement/confirm';
  const issuerRoles = ['game_master_senior', 'moderator'];
  const confirmationResponses = [['GET', 200], ['POST', 302], ['POST', 403]];
  const requests = [
    hit,
    {...hit, route_pattern: '/admin/console/enforcement/step-up', method: 'POST', status: 303,
      form_action: {action: '/admin/console/enforcement/step-up', buttons: [null]}},
    ...confirmationResponses.map(([method, status]) => ({
      ...hit, route_pattern: confirmationRoute, method, status,
      actor: issuerRoles, credential: 'session', form_action: null,
    })),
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
    '/admin/pages/{slug}/{lang}',
    '/admin/pages/{slug}/{lang}/revisions/{source}/restore',
  ]);

  const confirmation = rows.filter(row => row.id.startsWith('R-') && row.route === confirmationRoute);
  assert.deepEqual(confirmation.map(row => [row.method, row.http_2xx_or_3xx, row.http_selected_4xx]).sort(),
    [['GET', true, false], ['POST', true, true]]);
  assert.deepEqual(confirmation.flatMap(row => row.evidence.map(({actor, credential, status}) =>
    [row.method, status, actor, credential])).sort(), confirmationResponses.map(([method, status]) =>
    [method, status, issuerRoles, 'session']).sort());

  report('--rows=F-web-26667257346850', '--gate');
  const scoped = JSON.parse(readFileSync(join(directory, 'ledger/ledger.json')));
  assert.deepEqual(scoped.rows.map(row => row.id), [search.id]);
  assert.equal(scoped.totals.rows, 1);
  rejects('Unknown ledger row: F-unknown', '--rows=F-unknown');
  rejects('R-identity-145836777639757 POST', '--rows=R-identity-145836777639757', '--gate');

  // Reset the full baseline for delta generation.
  report();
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

function rustEvidenceFixture(t) {
  const portal = mkdtempSync(join(tmpdir(), 'portal-ledger-rust-'));
  t.after(() => rmSync(portal, {recursive: true}));
  const e2e = join(portal, 'e2e');
  const ledger = join(e2e, 'ledger');
  for (const path of ['ledger', 'mutation', 'test-results/ledger']) {
    mkdirSync(join(e2e, path), {recursive: true});
  }
  for (const file of ['inventory.json', 'mutation/forms.json', 'ledger/capture.mjs', 'ledger/forms.json', 'ledger/report.mjs']) {
    cpSync(new URL(`../${file}`, import.meta.url), join(e2e, file));
  }

  const capture = {
    revision: 'a'.repeat(40), runId: '10000000-0000-4000-8000-000000000000', clean: true, inventory: inventoryDigest(),
  };
  const hits = join(e2e, 'test-results/ledger');
  const results = join(e2e, 'test-results/results.json');
  const spec = 'specs/ledger.spec.mjs';
  const project = 'pl-1440';
  const saveCapture = () => {
    writeFileSync(join(hits, 'requests.jsonl'), JSON.stringify({
      capture, spec, project, test: 'search', worker: 0, retry: 0,
      route_pattern: '/search', method: 'GET', status: 200, actor: 'anonymous', credential: 'none',
    }));
    writeFileSync(results, JSON.stringify({
      config: {configFile: join(e2e, 'playwright.config.mjs'), rootDir: e2e, metadata: {ledger: capture}},
      suites: [{specs: [{file: spec, title: 'search', tests: [{
        projectName: project, expectedStatus: 'passed', results: [{status: 'passed', workerIndex: 0, retry: 0}],
      }]}]}],
    }));
  };
  saveCapture();

  const manifest = JSON.parse(readFileSync(new URL('./nonbrowser.json', import.meta.url), 'utf8'));
  for (const file of new Set(manifest.flatMap(row => row.tests.map(test => test.file)))) {
    const target = join(portal, file);
    mkdirSync(dirname(target), {recursive: true});
    cpSync(new URL(`../../${file}`, import.meta.url), target);
  }

  return {
    manifest,
    newCapture: () => {
      capture.runId = '20000000-0000-4000-8000-000000000000';
      saveCapture();
    },
    saveManifest: () => writeFileSync(join(ledger, 'nonbrowser.json'), JSON.stringify(manifest)),
    run: (...args) => spawnSync(process.execPath, [join(ledger, 'report.mjs'), ...args], {
      encoding: 'utf8',
      env: {...process.env, PORTAL_E2E_LEDGER_HITS: hits, PLAYWRIGHT_JSON_OUTPUT_FILE: results,
        PORTAL_E2E_LEDGER_REPORT_DIR: ledger},
    }),
    json: () => JSON.parse(readFileSync(join(ledger, 'ledger.json'))),
    markdown: () => readFileSync(join(ledger, 'LEDGER.md'), 'utf8'),
  };
}

test('Rust evidence covers a row with no Playwright hits and preserves browser output', t => {
  const {manifest, saveManifest, newCapture, run, json, markdown} = rustEvidenceFixture(t);
  const baseline = run();
  assert.equal(baseline.status, 0, baseline.stderr);
  const browser = json();
  const browserMarkdown = markdown();

  saveManifest();
  const report = run();
  assert.equal(report.status, 0, report.stderr);
  const {rows, totals} = json();
  assert.equal(totals.hit, 1);
  assert.deepEqual(totals, browser.totals);
  assert.deepEqual(rows.filter(row => row.kind !== 'rust'), browser.rows);
  assert.ok(markdown().startsWith(browserMarkdown));
  const rustRows = rows.filter(row => row.kind === 'rust');
  const withoutLine = ({crate, file, test}) => ({crate, file, test});
  assert.deepEqual(rustRows.map(({evidence, ...row}) => ({...row, evidence: evidence.map(withoutLine)})),
    manifest.map(({id, area, tests}) => ({
      id, area, kind: 'rust', covered: true, evidence: tests.map(withoutLine),
    })));
  assert.match(markdown(), /\| rust-workers \| .* \| rust \| .*worker_tests\.rs:\d+/);

  newCapture();
  const delta = run('--delta');
  assert.equal(delta.status, 0, delta.stderr);

  const scoped = run('--rows=rust-workers', '--gate');
  assert.equal(scoped.status, 0, scoped.stderr);
  assert.deepEqual(json().rows.map(row => row.id), ['rust-workers']);
  assert.equal(json().totals.hit, 0);
});

test('a missing Rust test function fails the report', t => {
  const {manifest, saveManifest, run} = rustEvidenceFixture(t);
  const missing = manifest[0].tests[0];
  missing.test += '_does_not_exist';
  saveManifest();
  const report = run();
  assert.equal(report.status, 1, report.stderr);
  assert.ok(report.stderr.includes(
    `Rust test not found for ${manifest[0].id}: ${missing.crate} ${missing.file} ${missing.test}`,
  ), report.stderr);
});

test('coverage wrapper reports from its isolated Playwright capture', t => {
  const directory = copyReport(t);
  const runDirectory = join(directory, 'coverage-run');
  const hits = join(runDirectory, 'ledger-hits');
  mkdirSync(hits, {recursive: true});
  const resultsFile = join(runDirectory, 'playwright.json');
  const report = runReport(directory, {
    PLAYWRIGHT_JSON_OUTPUT_FILE: resultsFile,
    PORTAL_E2E_LEDGER_HITS: hits,
    PORTAL_E2E_LEDGER_REPORT_DIR: runDirectory,
  });
  const capture = {
    revision: 'a'.repeat(40), runId: '10000000-0000-4000-8000-000000000000', clean: true, inventory: inventoryDigest(),
  };
  const file = 'specs/ledger.spec.mjs';
  const title = 'search';
  const attempts = [
    {project: 'pl-1440', worker: 0, actor: 'anonymous', credential: 'none', status: 200},
    {project: 'en-390', worker: 1, actor: ['content_editor', 'support_agent'], credential: 'session', status: 403},
  ];
  writeFileSync(resultsFile, JSON.stringify({
    config: {configFile: join(directory, 'playwright.config.mjs'), rootDir: directory, metadata: {ledger: capture}},
    suites: [{specs: [{file, title, tests: attempts.map(({project, worker}) => ({
      projectName: project, expectedStatus: 'passed', results: [{status: 'passed', workerIndex: worker, retry: 0}],
    }))}]}],
  }));
  for (const attempt of attempts) {
    writeFileSync(join(hits, `worker-${attempt.worker}.jsonl`), JSON.stringify({
      ...attempt, capture, method: 'GET', route_pattern: '/search',
      form_action: {action: '/search', buttons: [null]}, spec: file, test: title, retry: 0,
    }) + '\n');
  }

  report();
  const ledgerFile = join(runDirectory, 'ledger.json');
  const markdownFile = join(runDirectory, 'LEDGER.md');
  const ledger = readFileSync(ledgerFile, 'utf8');
  const markdown = readFileSync(markdownFile, 'utf8');
  const published = JSON.parse(ledger);
  assert.deepEqual(published.capture, capture);
  const search = published.rows.find(row => row.id === 'F-web-26667257346850');
  assert.equal(search.http_2xx_or_3xx, true);
  assert.equal(search.http_selected_4xx, true);
  for (const {project, actor, credential, status} of attempts) {
    assert.deepEqual(search.evidence.find(entry => entry.status === status), {
      actor, credential, status, projects: [project], cases: [{spec: file, test: title, project}],
    });
  }
  assert.ok(markdown.includes(capture.runId));
  assert.ok(markdown.includes('content_editor + support_agent [session] 403'));

  const unhit = published.rows.find(row => !row.hit);
  assert.throws(() => report('--gate'), error => error.status === 1 && error.stderr.toString().includes(unhit.id));
  assert.equal(readFileSync(ledgerFile, 'utf8'), ledger);
  assert.equal(readFileSync(markdownFile, 'utf8'), markdown);
});

test('report replays saved evidence from an explicit results directory', t => {
  const directory = copyReport(t);
  const results = join(directory, 'saved-run');
  const hits = join(results, 'ledger');
  mkdirSync(hits, {recursive: true});
  const capture = {
    revision: 'a'.repeat(40), runId: '10000000-0000-4000-8000-000000000000', clean: true, inventory: inventoryDigest(),
  };
  writeFileSync(join(results, 'results.json'), JSON.stringify({
    config: {configFile: '/original/playwright.config.mjs', rootDir: '/original/specs', metadata: {ledger: capture}},
    suites: [{specs: [{file: 'ledger.spec.mjs', title: 'search', tests: [{
      projectName: 'pl-1440', expectedStatus: 'passed', results: [{status: 'passed', workerIndex: 0, retry: 0}],
    }]}]}],
  }));
  const captureFile = join(hits, 'worker-0.jsonl');
  const hit = {
    capture, route_pattern: '/search', method: 'GET', status: 200, actor: 'anonymous',
    spec: 'specs/ledger.spec.mjs', test: 'search', project: 'pl-1440', worker: 0, retry: 0,
  };
  const report = runReport(directory);
  writeFileSync(captureFile, JSON.stringify(hit));
  assert.throws(() => report('--results-dir', results),
    error => error.status === 1 && error.stderr.toString().includes('Ledger capture uses outdated evidence rules.'));
  writeFileSync(captureFile, JSON.stringify({...hit, credential: 'none'}));
  report('--results-dir', results);
  const {rows} = JSON.parse(readFileSync(join(directory, 'ledger/ledger.json')));
  assert.equal(rows.find(row => row.id.startsWith('R-') && row.route === '/search' && row.method === 'GET').hit, true);
});
