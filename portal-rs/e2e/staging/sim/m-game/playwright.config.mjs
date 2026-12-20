import { defineConfig } from '@playwright/test';

export default defineConfig({
  testDir: '.',
  outputDir: './test-results',
  reporter: 'line',
  retries: 0,
  workers: 2,
  timeout: 360_000,
  expect: { timeout: 8_000 },
  projects: ['pl', 'en'].flatMap(lang => [1440, 390].map(width => ({
    name: `${lang}-${width}`,
    metadata: { lang },
    use: {
      locale: lang === 'pl' ? 'pl-PL' : 'en-US',
      viewport: { width, height: width === 390 ? 844 : 900 },
      isMobile: width === 390,
      hasTouch: width === 390,
    },
  }))),
  use: {
    browserName: 'chromium',
    actionTimeout: 12_000,
    navigationTimeout: 20_000,
    serviceWorkers: 'block',
    trace: 'off',
    screenshot: 'off',
    video: 'off',
  },
});
