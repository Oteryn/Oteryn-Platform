import { defineConfig } from '@playwright/test';
import shared, { fullProjects } from '../playwright.config.mjs';

export default defineConfig({
  ...shared,
  projects: fullProjects,
  globalSetup: undefined,
  testDir: '.',
  testMatch: 'matrix.spec.mjs',
  timeout: 300_000,
  grepInvert: /@uncredited-payment|@game-publisher/,
  reporter: [['./reporter.mjs']],
  use: { ...shared.use, trace: 'off', screenshot: 'off' },
});
