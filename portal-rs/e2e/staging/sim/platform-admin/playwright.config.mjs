import { defineConfig } from '@playwright/test';

export default defineConfig({
  testDir: '.',
  outputDir: './test-results',
  reporter: 'list',
  workers: 1,
  retries: 0,
  timeout: 420_000,
  expect: { timeout: 10_000 },
  use: {
    browserName: 'chromium',
    serviceWorkers: 'block',
    trace: 'off',
    screenshot: 'off',
    video: 'off',
    actionTimeout: 15_000,
    navigationTimeout: 25_000,
  },
  projects: ['pl', 'en'].flatMap(lang => [1440, 390].map(width => ({
    name: lang + '-' + width,
    metadata: { lang },
    testIgnore: lang === 'en' && width === 1440 ? [] : ['**/founder.spec.mjs'],
    use: { locale: lang, viewport: { width, height: width === 390 ? 844 : 900 } },
  }))),
});
