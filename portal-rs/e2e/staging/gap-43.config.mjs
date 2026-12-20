import { defineConfig } from '@playwright/test';

export default defineConfig({
  testDir: '.',
  testMatch: 'gap-43.spec.mjs',
  reporter: 'list',
  use: { browserName: 'chromium' },
  projects: ['pl', 'en'].flatMap(locale => [390, 1440].map(width => ({
    name: `${locale}-${width}`,
    use: { locale, viewport: { width, height: 900 } },
  }))),
});
