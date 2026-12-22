import { defineConfig } from '@playwright/test';
import fs from 'node:fs';
import dns from 'node:dns';
dns.setDefaultResultOrder('ipv4first');
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { beginCapture } from './ledger/capture.mjs';
import { installRecorder } from './ledger/record.mjs';
if (process.env.TEST_WORKER_INDEX !== undefined) installRecorder();
process.env.PORTAL_E2E_AUTH_DIRECTORY ||= fs.mkdtempSync(path.join(os.tmpdir(),'portal-e2e-auth-'));
// The existing workflow lists and runs this config with the same shard filter.
const gameDataInCi = process.env.GITHUB_ACTIONS === 'true';
const browserHome = process.env.PORTAL_E2E_CHROMIUM_HOME;
// The staging image ships sources without a checkout. An explicit ledger run still requires Git.
const captureLedger = process.env.TEST_WORKER_INDEX === undefined &&
  (process.env.PORTAL_E2E_LEDGER_HITS !== undefined || fs.existsSync(new URL('../../.git', import.meta.url)));
const reducedMatrix = process.env.E2E_REDUCED_MATRIX === '1';
const fullProjects = ['pl', 'en'].flatMap(locale => [1440, 390].map(width => ({
  name: `${locale}-${width}`,
  use: { locale, viewport: { width, height: 900 } },
  metadata: { locale },
})));
const smokeFilters = { 'en-390': /@layout\b/, 'pl-1440': /@i18n\b/ };

export default defineConfig({
  // Playwright serializes global metadata to both its workers and JSON reporter.
  metadata: captureLedger ? { ledger: beginCapture() } : {},
  testIgnore: gameDataInCi ? [] : ['**/game-data.spec.mjs'],
  globalSetup: gameDataInCi ? fileURLToPath(new URL('./game-data.setup.mjs', import.meta.url)) : undefined,
  testDir: '.',
  testMatch: [
    'specs/**/*.@(spec|test).?(c|m)[jt]s?(x)',
    'bazaar/legacy.spec.mjs',
    'security/auth*.spec.mjs',
    'mutation/matrix.spec.mjs',
  ],
  // Tagged cases need their own binaries/environment (mutation/refund.config.mjs, publisher.config.mjs).
  grepInvert: /@uncredited-payment|@game-publisher/,
  timeout: 120_000, expect: { timeout: 10_000 },
  fullyParallel: false, workers: 1, retries: 0,
  reporter: [[fileURLToPath(new URL('./standalone.mjs', import.meta.url))], ['list'], ['json', { outputFile: process.env.PLAYWRIGHT_JSON_OUTPUT_FILE || 'test-results/results.json' }]],
  use: { baseURL: process.env.PORTAL_E2E_ORIGIN || 'https://localhost:18443',
    actionTimeout: 30_000, navigationTimeout: 30_000, browserName: 'chromium', launchOptions: {
      executablePath: process.env.CHROMIUM_PATH || '/usr/bin/chromium', args: ['--no-sandbox'],
      ...(browserHome && { env: { HOME: browserHome, PATH: process.env.PATH } }),
    },
    trace: 'retain-on-failure', screenshot: 'only-on-failure' },
  projects: reducedMatrix ? fullProjects
    .filter(project => project.name !== 'pl-390')
    .map(project => ({ ...project, grep: smokeFilters[project.name] })) : fullProjects,
});
