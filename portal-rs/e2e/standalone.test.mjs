import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

function listCases(mode, ...selection) {
  const env = { PATH: process.env.PATH };
  if (mode !== undefined) env.OTERYN_JOURNAL_WEEKLY_EMAIL_DELIVERY = mode;
  return spawnSync('npm', [
    'test', '--', '--list', ...selection,
  ], { cwd: fileURLToPath(new URL('.', import.meta.url)), env, encoding: 'utf8' });
}

function listJournalEmailCase(mode) {
  return listCases(mode, 'specs/routes.spec.mjs', '--grep', 'account/journal/reports/email');
}

test('standalone npm test selects staff console without a journal delivery mode', () => {
  const result = listCases(undefined, 'staff-console.spec.mjs');
  assert.ifError(result.error);
  assert.equal(result.status, 0, result.stdout + result.stderr);
  assert.match(result.stdout, /staff-console\.spec\.mjs/);
});

test('standalone npm test selects unrelated routes without a journal delivery mode', () => {
  const result = listCases(undefined, 'specs/routes.spec.mjs', '--grep-invert', 'account/journal/reports/email');
  assert.ifError(result.error);
  assert.equal(result.status, 0, result.stdout + result.stderr);
  assert.match(result.stdout, /specs\/routes\.spec\.mjs/);
});

for (const mode of [undefined, '', 'stmp']) {
  test(`standalone npm test refuses journal delivery mode ${JSON.stringify(mode)}`, () => {
    const result = listJournalEmailCase(mode);
    assert.ifError(result.error);
    assert.equal(result.status, 1, result.stdout + result.stderr);
    assert.match(result.stderr, /Set OTERYN_JOURNAL_WEEKLY_EMAIL_DELIVERY to "off" or "smtp"/);
  });
}

for (const mode of ['off', 'smtp']) {
  test(`standalone npm test selects journal email in all projects with ${mode}`, () => {
    const result = listJournalEmailCase(mode);
    assert.ifError(result.error);
    assert.equal(result.status, 0, result.stdout + result.stderr);
    for (const project of ['pl-1440', 'pl-390', 'en-1440', 'en-390']) {
      assert.ok(result.stdout.includes(`[${project}]`), result.stdout);
    }
    assert.match(result.stdout, /Total: 4 tests in 1 file/);
  });
}
