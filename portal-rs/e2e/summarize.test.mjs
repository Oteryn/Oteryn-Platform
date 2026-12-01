import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';

test('staff enforcement confirmation requires its browser journey in all four projects', t => {
  const workspace = fs.mkdtempSync(path.join(os.tmpdir(), 'portal-summary-test-'));
  t.after(() => fs.rmSync(workspace, { recursive: true, force: true }));
  const e2e = path.join(workspace, 'portal-rs', 'e2e');
  fs.mkdirSync(e2e, { recursive: true });
  for (const file of ['route-cases.mjs', 'route-expectations.json', 'summarize.mjs']) {
    fs.copyFileSync(new URL(file, import.meta.url), path.join(e2e, file));
  }
  execFileSync('git', ['init', '-q'], { cwd: workspace });
  execFileSync('git', ['-c', 'user.name=Test', '-c', 'user.email=test@example.invalid',
    'commit', '--allow-empty', '--no-gpg-sign', '-qm', 'Qualification fixture'], { cwd: workspace });

  const inventory = JSON.parse(fs.readFileSync(new URL('./inventory.json', import.meta.url), 'utf8'));
  const route = inventory.routes.find(row =>
    row.crate === 'identity' && row.route === '/{lang}/admin/moderation/enforcement/confirm');
  assert.deepEqual(route?.methods, ['GET', 'POST']);
  fs.writeFileSync(path.join(e2e, 'inventory.json'), JSON.stringify({ routes: [route], sections: [] }));

  const projects = ['pl-1440', 'pl-390', 'en-1440', 'en-390'].map(name => ({ name }));
  const browserSpec = 'specs/panels/gm-enforce.spec.mjs';
  const title = 'Staff moderation publishes a password-confirmed Game sanction once';
  const tests = projects.map(({ name }) => ({
    projectName: name, expectedStatus: 'passed', results: [{ status: 'passed', duration: 1 }],
  }));
  const summarize = (file, selectedTests) => {
    const report = path.join(e2e, 'results.json');
    fs.writeFileSync(report, JSON.stringify({
      config: { projects }, stats: { duration: 4 },
      suites: [{ specs: [{ title, file, tests: selectedTests }] }],
    }));
    const result = spawnSync(process.execPath, [path.join(e2e, 'summarize.mjs'), report], { encoding: 'utf8' });
    assert.equal(result.stderr, '');
    const qualification = JSON.parse(fs.readFileSync(path.join(e2e, 'qualification.json'), 'utf8'));
    return [result.status, qualification.routes[0].result];
  };

  assert.deepEqual(summarize(browserSpec, tests), [0, 'PASS']);
  assert.deepEqual(summarize(browserSpec, tests.slice(0, -1)), [1, 'UNCOVERED']);
  assert.deepEqual(summarize('specs/routes.spec.mjs', tests), [1, 'UNCOVERED']);
});
