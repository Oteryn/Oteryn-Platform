import { defineConfig } from '@playwright/test';
import { projects } from './helpers.mjs';

const proxyURL = process.env.HTTPS_PROXY || process.env.https_proxy;

export default defineConfig({
  testDir: '.',
  testMatch: 'sweep.spec.mjs',
  outputDir: 'test-results',
  timeout: 20 * 60_000,
  expect: { timeout: 10_000 },
  workers: 2,
  retries: 0,
  reporter: 'line',
  use: {
    browserName: 'chromium',
    ...(process.env.OTERYN_STAGING_CHROMIUM && {
      launchOptions: { executablePath: process.env.OTERYN_STAGING_CHROMIUM },
    }),
    ...(proxyURL && { proxy: { server: proxyURL } }),
    trace: 'off',
    screenshot: 'off',
    video: 'off',
    navigationTimeout: 25_000,
  },
  projects: [
    ...projects.map(project => ({ name: project.name, metadata: project, grepInvert: /@staff/ })),
    { name: 'staff', grep: /@staff/ },
  ],
});
