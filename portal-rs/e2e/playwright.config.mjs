import { defineConfig } from '@playwright/test';
import fs from 'node:fs';
import {projects} from './qualification-coverage.mjs';
import dns from 'node:dns';
dns.setDefaultResultOrder('ipv4first');
import os from 'node:os';
import path from 'node:path';
process.env.PORTAL_E2E_AUTH_DIRECTORY ||= fs.mkdtempSync(path.join(os.tmpdir(),'portal-e2e-auth-'));
const chromiumArgs = ['--no-sandbox'];
if (process.env.PORTAL_E2E_HTTPS_SPKI) {
  chromiumArgs.push(`--ignore-certificate-errors-spki-list=${process.env.PORTAL_E2E_HTTPS_SPKI}`);
}
export default defineConfig({
  testDir: '.', testMatch: ['specs/**/*.@(spec|test).?(c|m)[jt]s?(x)', 'bazaar/legacy.spec.mjs', 'security/auth*.spec.mjs'], timeout: 120_000, expect: { timeout: 10_000 },
  fullyParallel: false, workers: 1, retries: 0,
  reporter: [['list'], ['json', { outputFile: 'test-results/results.json' }]],
  use: { baseURL: process.env.PORTAL_E2E_ORIGIN || 'https://localhost:18443', ignoreHTTPSErrors: true,
    actionTimeout: 30_000, navigationTimeout: 30_000, browserName: 'chromium', launchOptions: { executablePath: process.env.CHROMIUM_PATH || '/usr/bin/chromium', args: chromiumArgs },
    trace: 'retain-on-failure', screenshot: 'only-on-failure' },
  projects,
});
