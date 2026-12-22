import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { globSync, readFileSync } from 'node:fs';
import path from 'node:path';
import { test } from 'node:test';
import { legs, notInCi, profiles } from './ci-suites.mjs';
import { listReport, reportTests, runProblems } from './support/playwright-report.mjs';

// The suites run with every project, also when this check runs for a pull request.
delete process.env.E2E_REDUCED_MATRIX;

const e2e = import.meta.dirname;
const generated = new Set(['node_modules', 'test-results', 'playwright-report', '.harness']);
const specs = globSync('**/*.spec.mjs', { cwd: e2e, exclude: name => generated.has(path.basename(name)) });

// The main corpus runs the root config. In CI it also selects the Game-data specs.
const mainCorpus = {
  config: 'playwright.config.mjs',
  listEnv: { GITHUB_ACTIONS: 'true', OTERYN_JOURNAL_WEEKLY_EMAIL_DELIVERY: 'smtp' },
};

async function list(selections) {
  const reports = [];
  const pending = selections.entries();
  await Promise.all(Array.from({ length: 4 }, async () => {
    for (const [index, selection] of pending) {
      const report = await listReport(selection);
      reports[index] = reportTests(report).map(row => ({
        ...row, spec: path.relative(e2e, path.join(report.config.rootDir, row.file)),
      }));
    }
  }));
  return reports;
}

test('CI starts every spec file or names the reason it does not', async () => {
  // A profile that selects tests by name or file must not leave the rest of its config behind.
  const narrowed = profiles.filter(profile => profile.args);
  const whole = [...new Map(narrowed.map(profile => [profile.config, { ...profile, args: [] }])).values()];
  const selections = [mainCorpus, ...profiles];
  const reports = await list([...selections, ...whole]);
  const started = new Set();
  for (const [index, selection] of selections.entries()) {
    assert.notEqual(reports[index].length, 0, `${selection.name ?? 'main corpus'} selects no tests`);
    for (const { spec } of reports[index]) started.add(spec);
  }
  const listed = config => selections.flatMap((selection, index) =>
    selection.config === config ? reports[index].map(({ id }) => id) : []);
  for (const [index, { config }] of whole.entries()) {
    const selected = new Set(listed(config));
    assert.deepEqual(reports[selections.length + index].map(({ id }) => id).filter(id => !selected.has(id)), [],
      `${config} has tests that no profile selects`);
  }

  const reasons = Object.keys(notInCi);
  const excluded = spec => reasons.filter(entry => spec === entry || entry.endsWith('/') && spec.startsWith(entry));
  assert.deepEqual(specs.filter(spec => !started.has(spec) && excluded(spec).length === 0), [],
    'add these spec files to a profile or, with a reason, to notInCi in ci-suites.mjs');
  assert.deepEqual(specs.filter(spec => started.has(spec) && excluded(spec).length > 0), [], 'started and listed in notInCi');
  assert.deepEqual(reasons.filter(entry => !specs.some(spec => excluded(spec).includes(entry))), [], 'notInCi entries without a spec file');
  for (const reason of Object.values(notInCi)) assert.match(reason, /\S/);
});

// The authz suites sign in with each role of authz/routes.json and run nightly only. The Rust test
// db_built_in_seeds_match_rust_catalog_and_state_still_denies_grants ties the same catalog to the migrations.
test('authz/routes.json grants every built-in role the permissions of the RBAC catalog', () => {
  const read = 'import json; from generate import role_catalog; print(json.dumps(role_catalog()[0]))';
  const catalog = JSON.parse(execFileSync('python3', ['-B', '-c', read], { cwd: path.join(e2e, 'authz'), encoding: 'utf8' }));
  const { roles } = JSON.parse(readFileSync(path.join(e2e, 'authz/routes.json'), 'utf8'));
  assert.notEqual(Object.keys(catalog).length, 0);
  assert.deepEqual(roles, catalog, 'run python3 authz/generate.py in portal-rs/e2e and commit its output');
});

test('every profile runs in exactly one leg', () => {
  const names = profiles.map(({ name }) => name);
  assert.equal(new Set(names).size, names.length);
  assert.deepEqual(Object.values(legs).flat().sort(), names.sort());
});

test('a run counts only when every listed test ran and passed', () => {
  const row = (title, status) => ({ title, file: 'a.spec.mjs', line: 1, tests: [{ projectName: 'en-390', status, results: [] }] });
  const report = (...specRows) => ({ errors: [], suites: [{ title: 'a.spec.mjs', specs: specRows }] });
  const listed = reportTests(report(row('one', 'skipped'), row('two', 'skipped'))).map(({ id }) => id);
  assert.deepEqual(runProblems(listed, report(row('one', 'expected'), row('two', 'expected'))), []);
  for (const [name, tests, run] of [
    ['nothing listed', [], report()],
    ['skipped', listed, report(row('one', 'expected'), row('two', 'skipped'))],
    ['failed', listed, report(row('one', 'expected'), row('two', 'unexpected'))],
    ['flaky', listed, report(row('one', 'expected'), row('two', 'flaky'))],
    ['missing', listed, report(row('one', 'expected'))],
    ['not listed', listed.slice(1), report(row('one', 'expected'), row('two', 'expected'))],
    ['another test', listed, report(row('one', 'expected'), row('three', 'expected'))],
    ['global error', listed, { ...report(row('one', 'expected'), row('two', 'expected')), errors: [{ message: 'setup' }] }],
  ]) {
    assert.notDeepEqual(runProblems(tests, run), [], name);
  }
});
