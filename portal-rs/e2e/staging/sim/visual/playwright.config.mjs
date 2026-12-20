import { defineConfig } from '@playwright/test';
import { origin, proxy } from './helpers.mjs';

process.env.PLAYWRIGHT_NO_COPY_PROMPT = '1';

const widths = { 390: 844, 768: 1024, 1440: 900 };
const use = (language, width) => ({
  locale: language === 'pl' ? 'pl-PL' : 'en-GB',
  viewport: { width, height: widths[width] },
  hasTouch: width === 390,
  colorScheme: 'light',
});

export default defineConfig({
  testDir: '.',
  outputDir: 'test-results',
  workers: 1,
  retries: 0,
  timeout: 15 * 60_000,
  reporter: 'dot',
  use: {
    baseURL: origin,
    browserName: 'chromium',
    launchOptions: process.env.CHROMIUM_PATH ? { executablePath: process.env.CHROMIUM_PATH } : {},
    proxy,
    trace: 'off',
    screenshot: 'off',
    video: 'off',
    serviceWorkers: 'block',
    navigationTimeout: 20_000,
    actionTimeout: 10_000,
  },
  projects: [
    ...['en', 'pl'].flatMap(language => [1440, 768, 390].map(width => ({
      name: `${language}-${width}`,
      metadata: { language },
      grepInvert: /@staff\b/,
      use: use(language, width),
    }))),
    { name: 'staff', grep: /@staff\b/, use: use('en', 1440) },
  ],
});
