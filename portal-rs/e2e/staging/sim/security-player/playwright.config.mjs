import { defineConfig } from '@playwright/test';

export default defineConfig({
  testDir: '.',
  globalSetup: './helpers.mjs',
  outputDir: 'test-results',
  timeout: 420_000,
  expect: { timeout: 10_000 },
  workers: 2,
  retries: 0,
  reporter: 'list',
  use: {
    browserName: 'chromium',
    launchOptions: {
      executablePath: process.env.CHROMIUM_PATH,
      env: Object.fromEntries(Object.entries(process.env).filter(([key]) =>
        !key.startsWith('STAGING_CF_ACCESS_'))),
    },
    trace: 'off',
    screenshot: 'off',
    video: 'off',
  },
  projects: ['pl', 'en'].flatMap(locale => [1440, 390].map(width => ({
    name: `${locale}-${width}`,
    metadata: { locale },
    use: { locale, viewport: { width, height: width === 390 ? 844 : 900 } },
  }))),
});
