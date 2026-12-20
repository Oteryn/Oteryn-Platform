import { defineConfig } from '@playwright/test';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

import { origin } from './target.mjs';

export default defineConfig({
  testDir: '.',
  timeout: 390_000,
  expect: { timeout: 8_000 },
  workers: 2,
  retries: 0,
  reporter: 'list',
  outputDir: join(tmpdir(), 'oteryn-m-identity-results'),
  use: {
    baseURL: origin,
    serviceWorkers: 'block',
    browserName: 'chromium',
    navigationTimeout: 20_000,
    actionTimeout: 12_000,
    trace: 'off',
    screenshot: 'off',
    video: 'off',
  },
  projects: ['pl', 'en'].flatMap(locale => [1440, 390].map(width => ({
    name: `${locale}-${width}`,
    metadata: { locale },
    use: { locale, viewport: { width, height: 900 } },
  }))),
});
