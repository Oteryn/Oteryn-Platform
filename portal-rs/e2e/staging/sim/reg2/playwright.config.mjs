import { defineConfig } from '@playwright/test';

export default defineConfig({
  testDir: '.',
  outputDir: './test-results',
  timeout: 720_000,
  expect: { timeout: 8_000 },
  workers: 1,
  retries: 0,
  reporter: 'list',
  use: {
    browserName: 'chromium',
    launchOptions: { executablePath: process.env.CHROMIUM_PATH },
    serviceWorkers: 'block',
    trace: 'off',
    screenshot: 'off',
    video: 'off',
    navigationTimeout: 25_000,
    actionTimeout: 15_000,
  },
  projects: ['pl', 'en'].flatMap(lang => [1440, 390].map(width => ({
    name: `${lang}-${width}`,
    metadata: { lang },
    use: { locale: lang, viewport: { width, height: width === 390 ? 844 : 960 } },
  }))),
});
