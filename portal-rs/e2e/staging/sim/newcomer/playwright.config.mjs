import { defineConfig } from '@playwright/test';
import { isIP } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const target = process.env.STAGING_BASE_URL;
let origin;
if (target) {
  let url;
  try {
    url = new URL(target);
  } catch {
    throw new Error('STAGING_BASE_URL must be a valid HTTPS origin');
  }
  if (url.protocol !== 'https:' || url.username || url.password || url.href !== url.origin + '/') {
    throw new Error('STAGING_BASE_URL must be an HTTPS origin without credentials');
  }
  if (!url.hostname.includes('.') || isIP(url.hostname) || url.hostname.endsWith('.localhost')) {
    throw new Error('STAGING_BASE_URL must use the deployed staging hostname');
  }
  origin = url.origin;
}

const proxyUrl = process.env.HTTPS_PROXY || process.env.https_proxy;
const proxy = proxyUrl ? { server: new URL(proxyUrl).origin } : undefined;

export default defineConfig({
  testDir: '.',
  outputDir: join(tmpdir(), 'oteryn-newcomer-playwright'),
  workers: 2,
  retries: 0,
  timeout: 480_000,
  expect: { timeout: 8_000 },
  reporter: 'list',
  use: {
    baseURL: origin,
    browserName: 'chromium',
    launchOptions: { executablePath: process.env.CHROMIUM_PATH },
    proxy,
    serviceWorkers: 'block',
    trace: 'off',
    video: 'off',
    screenshot: 'off',
    navigationTimeout: 20_000,
    actionTimeout: 10_000,
  },
  projects: ['pl', 'en'].flatMap(locale => [1440, 390].map(width => ({
    name: `${locale}-${width}`,
    metadata: { lang: locale },
    use: { locale, viewport: { width, height: width === 390 ? 844 : 900 }, hasTouch: width === 390 },
  }))),
});
