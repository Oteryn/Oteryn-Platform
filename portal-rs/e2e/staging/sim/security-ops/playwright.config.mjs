import { defineConfig } from '@playwright/test';

export default defineConfig({
  testDir: '.',
  reporter: 'line',
  workers: 1,
  retries: 0,
  timeout: 600_000,
  use: {
    actionTimeout: 12_000,
    navigationTimeout: 25_000,
    browserName: 'chromium',
    serviceWorkers: 'block',
    trace: 'off',
    screenshot: 'off',
    video: 'off',
  },
  projects: ['pl', 'en'].flatMap(language => [1440, 390].map(width => ({
    name: `${language}-${width}`,
    metadata: { language },
    use: {
      locale: language === 'pl' ? 'pl-PL' : 'en-GB',
      viewport: { width, height: width === 390 ? 844 : 900 },
    },
  }))),
});
