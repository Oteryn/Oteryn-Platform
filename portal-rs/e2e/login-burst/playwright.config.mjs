import { defineConfig } from '@playwright/test';

export default defineConfig({
  testDir: '.',
  testMatch: 'burst.spec.mjs',
  timeout: 40 * 60_000,
  retries: 0,
  workers: 1,
  use: { trace: 'off', screenshot: 'off' },
  projects: [{ name: 'login-burst' }],
});
