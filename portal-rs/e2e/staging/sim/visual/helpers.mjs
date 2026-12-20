import { randomBytes } from 'node:crypto';
import { setTimeout as delay } from 'node:timers/promises';
import { request } from '@playwright/test';

import { isIP } from 'node:net';

function stagingOrigin() {
  const configured = process.env.STAGING_ORIGIN;
  if (!configured) return undefined;
  const url = URL.parse(configured);
  if (!url || url.protocol !== 'https:' || url.username || url.password
    || url.pathname !== '/' || url.search || url.hash
    || isIP(url.hostname.replace(/^\[|\]$/g, '')) || !url.hostname.includes('.')
    || /(?:^|\.)(?:localhost|local)\.?$/.test(url.hostname)) {
    throw new Error('STAGING_ORIGIN must be a deployed HTTPS origin');
  }
  return url.origin;
}

export const origin = stagingOrigin();
const proxyServer = process.env.STAGING_PROXY;
export const proxy = proxyServer ? { server: proxyServer } : undefined;

function accessHeaders() {
  const { STAGING_CF_ACCESS_CLIENT_ID: id, STAGING_CF_ACCESS_CLIENT_SECRET: secret } = process.env;
  if (Boolean(id) !== Boolean(secret)) throw new Error('Provide both staging access variables together');
  return id ? { 'CF-Access-Client-Id': id, 'CF-Access-Client-Secret': secret } : {};
}

export async function protectContext(context) {
  const headers = accessHeaders();
  await context.route('**/*', async route => {
    const url = new URL(route.request().url());
    const topLevel = route.request().isNavigationRequest()
      && route.request().headers()['sec-fetch-dest'] !== 'iframe';
    if (url.origin !== origin) return topLevel ? route.abort('blockedbyclient') : route.continue();
    if (!route.request().isNavigationRequest() && !Object.keys(headers).length) return route.continue();

    // A header override on continue() also applies to redirects. Fetch a single
    // hop and let the browser make a new request without the override.
    let response;
    try {
      response = await route.fetch({
        headers: { ...await route.request().allHeaders(), ...headers },
        maxRedirects: 0,
        timeout: 15_000,
      });
      const location = response.headers().location;
      if (response.status() >= 300 && response.status() < 400 && location
        && new URL(location, url).origin !== origin && topLevel) {
        return await route.abort('blockedbyclient');
      }
      await route.fulfill({ response });
    } catch {
      await route.abort().catch(() => {});
    } finally {
      await response?.dispose();
    }
  });
}

export async function withApi(use) {
  const api = await request.newContext({
    proxy,
    ignoreHTTPSErrors: process.env.STAGING_IGNORE_HTTPS_ERRORS === '1',
  });
  const get = async path => {
    const target = new URL(path, origin);
    if (target.origin !== origin) throw new Error('API request left the portal origin');
    try {
      return await api.get(target.href, {
        headers: accessHeaders(),
        timeout: 10_000,
        maxRedirects: 0,
      });
    } catch {
      // Playwright request errors can print request headers.
      throw new Error('Portal API request failed at the transport layer');
    }
  };
  try {
    return await use(get);
  } finally {
    await api.dispose();
  }
}

export async function ready() {
  if (!origin) throw new Error('Set STAGING_ORIGIN to the deployed staging portal');
  accessHeaders();
  await withApi(async get => {
    const deadline = Date.now() + 300_000;
    let status;
    do {
      const response = await get('/readyz').catch(() => null);
      status = response?.status();
      await response?.dispose();
      if (status === 200) return;
      await delay(5_000);
    } while (Date.now() < deadline);
    throw new Error(`/readyz did not return HTTP 200 within 5 minutes (last: ${status ?? 'transport failure'})`);
  });
}

export const unique = () => randomBytes(5).toString('hex');
export const password = () => `Visual!${randomBytes(18).toString('hex')}`;

export async function fill(form, values) {
  await form.waitFor();
  for (const [name, value] of Object.entries(values)) {
    const field = form.locator(`[name="${name}"]`);
    if (typeof value === 'boolean') await field.setChecked(value);
    else if (await field.evaluate(el => el.tagName === 'SELECT')) await field.selectOption(value);
    else await field.fill(value);
  }
}
export async function submit(form, values = {}) {
  await fill(form, values);
  await form.locator('button[type=submit], button:not([type]), input[type=submit]').first().click();
}

export async function goto(page, path) {
  const url = new URL(path, origin);
  if (url.origin !== origin) throw new Error('Navigation left the portal origin');
  for (let attempt = 0; attempt < 2; attempt++) {
    let response;
    try {
      response = await page.goto(url.href, { waitUntil: 'domcontentloaded' });
    } catch {
      throw new Error('Portal navigation could not complete');
    }
    if (response?.status() !== 429 || attempt) return response;
    await delay(65_000);
  }
}
