import { randomBytes, randomUUID } from 'node:crypto';
import { isIP } from 'node:net';
import { setTimeout as delay } from 'node:timers/promises';
import { test, expect } from '@playwright/test';

function setting(name) {
  const value = process.env[name];
  if (!value) throw new Error(`Set ${name} before running the staging suite`);
  return value;
}

export function origin() {
  const url = URL.parse(setting('STAGING_BASE_URL'));
  if (!url || url.protocol !== 'https:' || url.username || url.password
      || url.href !== `${url.origin}/` || !url.hostname.includes('.')
      || isIP(url.hostname) || /\.localhost\.?$/.test(url.hostname)) {
    throw new Error('STAGING_BASE_URL must be the HTTPS origin of a deployed staging portal');
  }
  return url.origin;
}

function accessHeaders() {
  const id = process.env.STAGING_CF_ACCESS_CLIENT_ID;
  const secret = process.env.STAGING_CF_ACCESS_CLIENT_SECRET;
  if (!id && !secret) return {};
  if (!id || !secret) throw new Error('Set both Cloudflare Access environment variables together');
  return { 'CF-Access-Client-Id': id, 'CF-Access-Client-Secret': secret };
}

function stagingURL(target) {
  const url = URL.parse(target, origin());
  if (!url || url.origin !== origin() || url.username || url.password) {
    throw new Error('Expected a URL on the staging origin');
  }
  return url;
}

export async function enableAccess(context) {
  const headers = accessHeaders();
  await context.route('**/*', async route => {
    const request = route.request();
    if (new URL(request.url()).origin !== origin()) {
      return request.isNavigationRequest() && !request.frame().parentFrame()
        ? route.abort() : route.continue();
    }
    try {
      // Forward Access headers only on this request. Check redirects before
      // Chromium follows them and manages the response cookies.
      const response = await route.fetch({
        headers: { ...request.headers(), ...headers },
        maxRedirects: 0,
        timeout: 20_000,
      });
      try {
        const location = response.headers().location;
        if (location && response.status() >= 300 && response.status() < 400) {
          stagingURL(new URL(location, request.url()));
        }
        await route.fulfill({ response });
      } finally {
        await response.dispose();
      }
    } catch {
      await route.abort().catch(() => {});
    }
  });
}

async function get(request, target) {
  try {
    return await request.get(stagingURL(target).href, {
      headers: accessHeaders(),
      maxRedirects: 0,
      timeout: 12_000,
    });
  } catch {
    throw new Error('Staging HTTP request did not complete');
  }
}

test.beforeAll(async ({ request }) => {
  origin();
  accessHeaders();
  const deadline = Date.now() + 300_000;
  let status;
  do {
    const response = await get(request, '/readyz').catch(() => null);
    status = response?.status();
    await response?.dispose();
    if (status === 200) return;
    await delay(5_000);
  } while (Date.now() < deadline);
  throw new Error(`Staging /readyz expected HTTP 200, last result was ${status ?? 'no response'}`);
});

test.beforeEach(async ({ context }) => {
  await enableAccess(context);
});

test.afterEach(async ({}, info) => {
  if (info.errors.length) {
    // The built-in error-context attachment can include one-time mail links.
    await info.attach('error-context', { body: 'DOM snapshot disabled for identity flows.', contentType: 'text/plain' });
  }
});

export function password() {
  return `Sim!${randomBytes(18).toString('hex')}`;
}

export function breachedPasswords() {
  const samples = [setting('STAGING_REG2_BREACHED_PASSWORD_1'), setting('STAGING_REG2_BREACHED_PASSWORD_2')];
  if (samples[0] === samples[1]) throw new Error('Configure two distinct breached-password samples');
  return samples;
}

export function player() {
  const domain = setting('STAGING_REG2_EMAIL_DOMAIN');
  if (!/^[a-z0-9-]+(?:\.[a-z0-9-]+)+$/i.test(domain)) {
    throw new Error('STAGING_REG2_EMAIL_DOMAIN must be a test mail domain');
  }
  return { email: `reg2-${randomUUID()}@${domain.toLowerCase()}`, password: password() };
}

async function mailJSON(request, target) {
  const response = await get(request, target);
  try {
    if (response.status() !== 200) throw new Error(`Mailpit returned HTTP ${response.status()}`);
    return await response.json().catch(() => { throw new Error('Mailpit returned invalid JSON'); });
  } finally {
    await response.dispose();
  }
}

export async function mailLink(request, address, subject, route) {
  const deadline = Date.now() + 60_000;
  do {
    const { messages } = await mailJSON(request, '/__mailpit/api/v1/messages?limit=100');
    const match = messages?.find(message =>
      message.Subject === subject && message.To.some(to => to.Address === address));
    if (match) {
      const mail = await mailJSON(request, `/__mailpit/api/v1/message/${encodeURIComponent(match.ID)}`);
      for (const [candidate] of `${mail.Text ?? ''}\n${mail.HTML ?? ''}`.matchAll(/https?:\/\/[^\s<>"']+/g)) {
        const url = URL.parse(candidate.replaceAll('&amp;', '&'));
        if (url && route.test(url.pathname)) return stagingURL(url);
      }
      throw new Error('The expected staging link was absent from the mail');
    }
    await delay(2_000);
  } while (Date.now() < deadline);
  throw new Error('No matching Mailpit message for the new player within 60 seconds');
}

export async function open(page, target) {
  const url = stagingURL(target);
  try {
    return await page.goto(url.href, { waitUntil: 'domcontentloaded' });
  } catch {
    throw new Error('Staging page navigation did not complete');
  }
}

export function mainForm(page, path) {
  return page.locator(`main form[method=post][action*="${path}"]`);
}

export async function submit(page, form, fields = {}, { nativeValidation = true, impatient = false } = {}) {
  try {
    for (const [name, value] of Object.entries(fields)) {
      const input = form.locator(`[name="${name}"]`);
      if (typeof value === 'boolean') await input.setChecked(value);
      else await input.fill(value);
    }
    if (!nativeValidation) await form.evaluate(element => { element.noValidate = true; });
    const action = new URL(await form.getAttribute('action'), origin());
    const [response] = await Promise.all([
      page.waitForResponse(response => {
        const url = new URL(response.url());
        return url.origin === origin() && response.request().method() === 'POST'
          && ((url.pathname === action.pathname && response.request().isNavigationRequest())
            || (url.pathname === `${action.pathname}/abuse/challenge` && response.status() === 429));
      }, { timeout: 90_000 }),
      form.locator('button[type=submit], button:not([type])').first().click({ clickCount: impatient ? 2 : 1 }),
    ]);
    return response;
  } catch {
    // The underlying diagnostic can contain submitted values or a mail link.
    throw new Error('The staging form did not complete its submission');
  }
}

export async function sharedLimit(response, info) {
  if (response.status() !== 429) return false;
  const value = Number(response.headers()['retry-after']);
  info.annotations.push({ type: 'shared staging rate limit', description: 'Waiting before repeating the user action' });
  await delay((value > 0 && value <= 120 ? value + 1 : 60) * 1_000);
  return true;
}

export async function withBudget(info, attempt) {
  for (let retry = 0; retry < 4; retry++) {
    const response = await attempt();
    if (!await sharedLimit(response, info)) return response;
  }
  throw new Error('Shared staging rate limit persisted across four attempts');
}

export async function localized(page, lang) {
  await expect(page.locator('html')).toHaveAttribute('lang', lang);
}

export async function at(page, path) {
  // An unexpected redirect can leave the browser on a one-time mail link.
  await expect.poll(() => new URL(page.url()).pathname === path, `Expected navigation to ${path}`).toBe(true);
}

export { expect, test };
