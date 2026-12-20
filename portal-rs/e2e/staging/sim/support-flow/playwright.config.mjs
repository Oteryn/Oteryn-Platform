import { defineConfig } from '@playwright/test';

export default defineConfig({
  testDir: '.',
  workers: 1,
  retries: 0,
  timeout: 480_000,
  reporter: 'list',
  use: {
    browserName: 'chromium',
    serviceWorkers: 'block',
    trace: 'off',
    screenshot: 'off',
    video: 'off',
  },
  projects: ['pl', 'en'].flatMap(language =>
    [1440, 390].map(width => ({
      name: `${language}-${width}`,
      metadata: { language },
      use: {
        locale: language === 'pl' ? 'pl-PL' : 'en-US',
        viewport: { width, height: width === 390 ? 844 : 900 },
      },
    })),
  ),
});
