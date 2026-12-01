import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

function listJournalEmailCase(mode) {
  const env = { ...process.env };
  delete env.OTERYN_JOURNAL_WEEKLY_EMAIL_DELIVERY;
  if (mode !== undefined) env.OTERYN_JOURNAL_WEEKLY_EMAIL_DELIVERY = mode;
  return spawnSync('npm', [
    'test', '--', '--list', 'specs/routes.spec.mjs', '--grep', 'account/journal/reports/email',
  ], { cwd: fileURLToPath(new URL('.', import.meta.url)), env, encoding: 'utf8' });
}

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
