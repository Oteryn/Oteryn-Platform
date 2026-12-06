import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';

test('publisher discovery includes party and matrix cases but excludes ordinary browser cases', t => {
  const directory = mkdtempSync(join(tmpdir(), 'portal-publisher-discovery-'));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const report = join(directory, 'report.json');
  mkdirSync(join(directory, 'secrets'));
  writeFileSync(report, JSON.stringify({
    outputDirectory: directory,
    baseUrls: { internal: 'https://127.0.0.1:18444' },
  }));
  writeFileSync(join(directory, 'secrets', 'env.json'), JSON.stringify({
    OTERYN_PUBLIC_ORIGIN: 'https://localhost:18443',
    OTERYN_DATABASE_URL: 'postgres://fixture@localhost:5432/portal_e2e_abcdef',
    OTERYN_ENV: 'testing',
  }));
  const require = createRequire(import.meta.url);
  const output = execFileSync(process.execPath, [
    require.resolve('@playwright/test/cli'),
    'test', '--config', 'mutation/publisher.config.mjs', '--list', '--reporter=list',
  ], {
    cwd: new URL('../', import.meta.url),
    env: { ...process.env, PORTAL_E2E_GAME_DATA_REPORT: report },
    encoding: 'utf8',
  });
  assert.match(output, /account-party\.spec\.mjs.*party filters, reports, and owner removal/);
  assert.match(output, /Game confirms creation and only the character owner can mutate the profile/);
  assert.doesNotMatch(output, /ticket creation and exact request-key replay|identity\.spec\.mjs/);
});
