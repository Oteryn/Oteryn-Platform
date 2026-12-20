import { randomBytes, randomUUID } from 'node:crypto';
import { isIP } from 'node:net';
import { setTimeout as delay } from 'node:timers/promises';
import { expect, test as base } from '@playwright/test';
import { TOTP } from 'otpauth';

function required(name) {
  const value = process.env[name];
  if (!value) throw new Error(`Set ${name} for the staging simulation`);
  return value;
}

export function stagingOrigin(staff = false) {
  const name = staff ? 'STAGING_STAFF_URL' : 'STAGING_URL';
  const value = required(name);
  const url = URL.canParse(value) ? new URL(value) : null;
  if (!url || url.protocol !== 'https:' || url.username || url.password
    || url.pathname !== '/' || url.search || url.hash
    || !url.hostname.includes('.') || url.hostname.endsWith('.localhost') || isIP(url.hostname)) {
    throw new Error(`${name} must be a deployed staging HTTPS origin`);
  }
  return url.origin;
}

function accessHeaders() {
  const id = process.env.STAGING_CF_ACCESS_CLIENT_ID;
  const secret = process.env.STAGING_CF_ACCESS_CLIENT_SECRET;
  if (!id && !secret) return {};
  return {
    'CF-Access-Client-Id': required('STAGING_CF_ACCESS_CLIENT_ID'),
    'CF-Access-Client-Secret': required('STAGING_CF_ACCESS_CLIENT_SECRET'),
  };
}

function sameOrigin(path, origin) {
  const url = new URL(path, origin);
  if (url.origin !== origin) throw new Error('Staging requests must stay on the configured origin');
  return url;
}

export async function openContext(browser, info, origin) {
  const { locale, viewport, serviceWorkers, actionTimeout, navigationTimeout } = info.project.use;
  const context = await browser.newContext({ baseURL: origin, locale, viewport, serviceWorkers });
  context.setDefaultTimeout(actionTimeout);
  context.setDefaultNavigationTimeout(navigationTimeout);
  const access = accessHeaders();
  await context.route('**/*', async route => {
    const request = route.request();
    if (new URL(request.url()).origin !== origin) {
      return request.isNavigationRequest() ? route.abort() : route.continue();
    }
    let response;
    try {
      // Access headers apply to this hop only.
      response = await route.fetch({
        headers: { ...request.headers(), ...access }, maxRedirects: 0, timeout: 20_000,
      });
      const location = response.headers().location;
      if (response.status() >= 300 && response.status() < 400 && location
        && new URL(location, request.url()).origin !== origin) {
        return await route.abort();
      }
      await route.fulfill({ response });
    } catch {
      await route.abort().catch(() => {});
    } finally {
      await response?.dispose().catch(() => {});
    }
  });
  return context;
}

export { expect };
export const localized = (lang, pl, en) => lang === 'pl' ? pl : en;

export const test = base.extend({
  origin: async ({}, use) => { await use(stagingOrigin()); },
  context: async ({ browser, origin }, use, info) => {
    const context = await openContext(browser, info, origin);
    try {
      await use(context);
    } finally {
      await context.close();
    }
  },
});

export function freshPlayer() {
  return {
    email: `sim-${randomUUID()}@${required('STAGING_TEST_EMAIL_DOMAIN')}`,
    password: `Sim!${randomBytes(18).toString('hex')}`,
  };
}

export function fixtureAccount(prefix) {
  return { email: required(`${prefix}_EMAIL`), password: required(`${prefix}_PASSWORD`) };
}

export async function get(request, origin, path, method = 'GET') {
  const url = sameOrigin(path, origin);
  const headers = accessHeaders();
  try {
    return await request.fetch(url.href, { method, headers, maxRedirects: 0, timeout: 10_000 });
  } catch {
    throw new Error(`${method} ${url.pathname} did not receive an HTTP response`);
  }
}

export async function navigate(page, path) {
  try {
    return (await page.goto(path, { waitUntil: 'domcontentloaded', timeout: 20_000 })).status();
  } catch {
    throw new Error('Staging page navigation did not complete');
  }
}

export function status(actual, expected, route) {
  expect(actual, `${route} HTTP status`).toBe(expected);
}

export async function submit(page, selector, values, timeout = 25_000) {
  const form = page.locator(selector);
  const target = sameOrigin(await form.evaluate(node => node.action), new URL(page.url()).origin);
  try {
    for (const [field, value] of Object.entries(values)) {
      const input = form.locator(`[name="${field}"]`);
      if (typeof value === 'boolean') await input.setChecked(value);
      else await input.fill(value);
    }
    const method = await form.getAttribute('method') ?? 'get';
    const [response] = await Promise.all([
      page.waitForResponse(response => response.request().isNavigationRequest()
        && response.request().method() === method.toUpperCase()
        && new URL(response.url()).pathname === target.pathname, { timeout }),
      form.locator('button[type="submit"], button:not([type])').click(),
    ]);
    await response.finished();
    await page.waitForLoadState('domcontentloaded');
    return response;
  } catch {
    throw new Error(`Form submission did not complete for ${target.pathname}`);
  }
}

export async function submitFrom(page, selector, values) {
  const path = new URL(page.url()).pathname;
  const response = await submit(page, selector, values);
  if (response.status() !== 429) return response;

  const wait = Number(response.headers()['retry-after']);
  await delay(Number.isFinite(wait) && wait > 0 ? Math.min(65_000, wait * 1000 + 1000) : 61_000);
  status(await navigate(page, path), 200, 'reload form after shared rate limit');
  return submit(page, selector, values);
}

export async function login(page, lang, account, next = '') {
  const path = next ? `/${lang}/login?${new URLSearchParams({ next })}` : `/${lang}/login`;
  status(await navigate(page, path), 200, 'sign-in form');
  const response = await submit(page, 'main form[action*="/login"]', account);
  status(response.status(), 302, 'sign-in submission');
  return new URL(response.headers().location, response.url()).pathname;
}

export async function staffLogin(page, lang, role) {
  const prefix = `STAGING_${role.toUpperCase()}`;
  const account = fixtureAccount(prefix);
  const totp = new TOTP({ secret: required(`${prefix}_TOTP_SECRET`) });
  expect(await login(page, lang, account, '/admin')).toBe(`/${lang}/mfa/challenge`);
  // Each project uses a fresh code for the same provisioned staff account.
  await delay(30_000 - Date.now() % 30_000 + 500);
  const response = await submit(page, 'main form[action*="/mfa/challenge"]', { code: totp.generate() });
  status(response.status(), 303, 'staff MFA challenge');
  expect(new URL(response.headers().location, response.url()).pathname).toBe('/admin');
  await expect(page).toHaveURL('/admin');
}
