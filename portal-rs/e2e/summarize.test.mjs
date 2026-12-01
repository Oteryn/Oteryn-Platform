import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';

const inventory = JSON.parse(fs.readFileSync(new URL('./inventory.json', import.meta.url), 'utf8'));
const expectations = JSON.parse(fs.readFileSync(new URL('./route-expectations.json', import.meta.url), 'utf8'));
const projects = ['pl-1440', 'pl-390', 'en-1440', 'en-390'].map(name => ({ name }));

function summarizer(t, routes, selectedExpectations = expectations) {
  const workspace = fs.mkdtempSync(path.join(os.tmpdir(), 'portal-summary-test-'));
  t.after(() => fs.rmSync(workspace, { recursive: true, force: true }));
  const e2e = path.join(workspace, 'portal-rs', 'e2e');
  fs.mkdirSync(e2e, { recursive: true });
  for (const file of ['route-cases.mjs', 'summarize.mjs']) {
    fs.copyFileSync(new URL(file, import.meta.url), path.join(e2e, file));
  }
  fs.writeFileSync(path.join(e2e, 'route-expectations.json'), JSON.stringify(selectedExpectations));
  execFileSync('git', ['init', '-q'], { cwd: workspace });
  execFileSync('git', ['-c', 'user.name=Test', '-c', 'user.email=test@example.invalid',
    'commit', '--allow-empty', '--no-gpg-sign', '-qm', 'Qualification fixture'], { cwd: workspace });
  fs.writeFileSync(path.join(e2e, 'inventory.json'), JSON.stringify({ routes, sections: [] }));

  return specs => {
    const report = path.join(e2e, 'results.json');
    fs.writeFileSync(report, JSON.stringify({
      config: { projects }, stats: { duration: 4 },
      suites: [{ specs }],
    }));
    const result = spawnSync(process.execPath, [path.join(e2e, 'summarize.mjs'), report], { encoding: 'utf8' });
    assert.equal(result.stderr, '');
    const qualification = JSON.parse(fs.readFileSync(path.join(e2e, 'qualification.json'), 'utf8'));
    return [result.status, qualification.routes];
  };
}

function testResults(responses = []) {
  const attachment = {
    name: 'journey-route-responses',
    body: Buffer.from(JSON.stringify(responses)).toString('base64'),
  };
  return projects.map(({ name }) => ({
    projectName: name, expectedStatus: 'passed',
    results: [{ status: 'passed', duration: 1, attachments: [attachment] }],
  }));
}

function responsesFor(witness) {
  return [witness, ...(witness.additionalChecks ?? [])].map(check =>
    [witness.route, check.method, check.status, check.redirect ?? null]);
}

function routeResult(summarize, specs) {
  const [status, routes] = summarize(specs);
  return [status, routes[0].result];
}

test('staff enforcement confirmation requires its browser journey in all four projects', t => {
  const route = inventory.routes.find(row =>
    row.crate === 'identity' && row.route === '/{lang}/admin/moderation/enforcement/confirm');
  assert.deepEqual(route?.methods, ['GET', 'POST']);
  const witness = expectations.find(row => row.route === route.route);
  const summarize = summarizer(t, [route]);
  const browserSpec = 'specs/panels/gm-enforce.spec.mjs';
  const title = 'Staff moderation publishes a password-confirmed Game sanction once';
  const tests = testResults(responsesFor(witness));

  assert.deepEqual(routeResult(summarize, [{ title, file: browserSpec, tests }]), [0, 'PASS']);
  assert.deepEqual(routeResult(summarize, [{ title, file: browserSpec, tests: tests.slice(0, -1) }]), [1, 'UNCOVERED']);
  assert.deepEqual(routeResult(summarize, [{ title, file: 'specs/routes.spec.mjs', tests }]), [1, 'UNCOVERED']);
  assert.deepEqual(routeResult(summarize, [{ title, file: browserSpec, tests: testResults() }]), [1, 'UNCOVERED']);
});

test('qualification requires evidence for each inventoried method and separates writes from refusals', t => {
  const route = inventory.routes.find(row => row.route === '/admin/control/step-up');
  const read = expectations.find(row => row.route === route.route && !row.spec);
  const getCase = {file: 'specs/routes.spec.mjs', title: 'route admin /admin/control/step-up', tests: testResults()};
  const getOnly = summarizer(t, [route], [read]);
  const [status, [uncovered]] = getOnly([getCase]);
  assert.equal(status, 1);
  assert.equal(uncovered.result, 'UNCOVERED');
  assert.deepEqual(uncovered.missingMethods, ['POST']);

  const write = expectations.find(row => row.route === route.route && row.spec);
  const summarize = summarizer(t, [route]);
  const journey = {file: write.spec, title: write.case};
  const responses = responsesFor(write);
  const refusedOnly = testResults(responses.filter(([, method, status]) => method !== 'POST' || status >= 400));
  assert.deepEqual(routeResult(summarize, [getCase, {...journey, tests: refusedOnly}]), [1, 'UNCOVERED']);
  const [ok, [qualified]] = summarize([getCase, {...journey, tests: testResults(responses)}]);
  assert.equal(ok, 0);
  assert.equal(qualified.result, 'PASS');
  assert.deepEqual(qualified.checks.filter(check => check.method === 'POST').map(check => check.outcome),
    ['successful write', 'refusal', 'refusal']);
});

test('a wrong password redirect cannot qualify a sudo write', t => {
  const route = inventory.routes.find(row => row.route === '/account/sudo');
  const [read, write] = expectations.filter(row => row.route === route.route);
  const summarize = summarizer(t, [route]);
  const getCase = {file: 'specs/routes.spec.mjs', title: `route identity ${read.route}`, tests: testResults()};
  const journey = {file: write.spec, title: write.case};
  const refused = responsesFor(write).filter(([, , , redirect]) => redirect !== write.redirect);
  assert.deepEqual(routeResult(summarize, [getCase, {...journey, tests: testResults(refused)}]), [1, 'UNCOVERED']);
  assert.deepEqual(routeResult(summarize, [getCase, {...journey, tests: testResults(responsesFor(write))}]), [0, 'PASS']);
});

for (const [route, methods] of [
  ['/admin/moderation/enforcement/appeals', ['GET']],
  ['/{lang}/account/sanctions', ['GET']],
  ['/{lang}/account/sanctions/{id}', ['GET', 'POST']],
  ['/{lang}/account/sanctions/{id}/acknowledge', ['POST']],
  ['/{lang}/account/sanctions/{id}/appeal', ['POST']],
  ['/admin/console/enforcement', ['GET', 'POST']],
  ['/admin/console/enforcement/step-up', ['POST']],
  ['/{lang}/admin/roles/confirm', ['GET', 'POST']],
  ['/{lang}/account/sudo', ['GET', 'POST']],
  ['/account/sudo', ['GET', 'POST']],
  ['/admin/moderation/enforcement/{id}', ['GET', 'POST']],
]) {
  test(`qualification requires the exact method witnesses for ${route}`, t => {
    const row = inventory.routes.find(entry => entry.route === route);
    assert.deepEqual(row?.methods, methods);
    const witnesses = expectations.filter(entry => entry.route === route && entry.crate === row.crate);
    const summarize = summarizer(t, [row]);
    const specs = witnesses.map(witness => ({
      file: witness.spec ?? 'specs/routes.spec.mjs',
      title: witness.case ?? `route ${row.crate} ${route}`,
      tests: testResults(responsesFor(witness)),
    }));
    assert.deepEqual(routeResult(summarize, specs), [0, 'PASS']);

    // Another route hit by the same successful journey cannot substitute for this one.
    const wrongRoute = witnesses.map((witness, index) => witness.spec
      ? {...specs[index], tests: testResults(responsesFor(witness).map(([, method, status]) =>
        ['/unrelated', method, status]))}
      : specs[index]);
    assert.deepEqual(routeResult(summarize, wrongRoute), [1, 'UNCOVERED']);
  });
}
