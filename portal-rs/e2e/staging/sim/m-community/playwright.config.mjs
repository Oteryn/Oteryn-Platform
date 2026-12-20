import { defineConfig } from '@playwright/test';

import { origin } from './targets.mjs';

export default defineConfig({
  testDir: '.',
  testMatch: 'community.spec.mjs',
  outputDir: './test-results',
  workers: 1,
  retries: 0,
  timeout: 900_000,
  reporter: 'list',
  use: {
    browserName: 'chromium',
    baseURL: origin,
    ...(process.env.CHROMIUM_PATH ? { launchOptions: { executablePath: process.env.CHROMIUM_PATH } } : {}),
    serviceWorkers: 'block',
    trace: 'off',
    screenshot: 'off',
    video: 'off',
    actionTimeout: 12_000,
    navigationTimeout: 20_000,
  },
  projects: ['pl', 'en'].flatMap(lang => [1440, 390].map(width => ({
    name: `${lang}-${width}`,
    metadata: { lang },
    use: {
      locale: lang === 'pl' ? 'pl-PL' : 'en-GB',
      viewport: { width, height: width === 390 ? 844 : 900 },
    },
  }))),
});
