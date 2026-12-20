import { defineConfig } from '@playwright/test';

import { origin } from './staging-origin.mjs';

export default defineConfig({
  testDir: '.',
  testMatch: '*.spec.mjs',
  reporter: 'dot',
  workers: 2,
  retries: 0,
  timeout: 390_000,
  expect: { timeout: 10_000 },
  use: {
    baseURL: origin,
    browserName: 'chromium',
    serviceWorkers: 'block',
    trace: 'off',
    screenshot: 'off',
    video: 'off',
  },
  projects: ['pl', 'en'].flatMap(lang => [1440, 390].map(width => ({
    name: `${lang}-${width}`,
    metadata: { lang },
    use: {
      locale: lang,
      viewport: { width, height: width === 390 ? 844 : 900 },
      isMobile: width === 390,
      hasTouch: width === 390,
    },
  }))),
});
