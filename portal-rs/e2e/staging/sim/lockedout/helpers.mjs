import { randomBytes, randomInt } from 'node:crypto';
import { setTimeout as delay } from 'node:timers/promises';
import * as OTPAuth from 'otpauth';
import { test as base, expect } from '@playwright/test';

export { expect, delay };
function stagingOrigin() {
  const url = URL.parse(process.env.STAGING_BASE_URL ?? '');
  if (url?.protocol !== 'https:' || url.username || url.password ||
      url.href !== `${url.origin}/` || !url.hostname.includes('.') ||
      /^(?:127\.|0\.)|\.(?:localhost|local)$/i.test(url.hostname)) {
    throw new Error('Set STAGING_BASE_URL to the HTTPS origin of the deployed staging portal');
  }
  return url.origin;
}

function accessHeaders() {
  const id = process.env.STAGING_CF_ACCESS_CLIENT_ID;
  const secret = process.env.STAGING_CF_ACCESS_CLIENT_SECRET;
  if (Boolean(id) !== Boolean(secret)) {
    throw new Error('Set both staging Cloudflare Access variables together');
  }
  return id ? { 'CF-Access-Client-Id': id, 'CF-Access-Client-Secret': secret } : {};
}

async function routeStaging(context) {
  const origin = stagingOrigin();
  const headers = accessHeaders();
  await context.route('**/*', async route => {
    const request = route.request();
    const url = new URL(request.url());
    if (url.origin !== origin) {
      if (request.isNavigationRequest() && request.frame() === request.frame().page().mainFrame()) {
        await route.abort();
      } else {
        await route.continue();
      }
      return;
    }
    try {
      // Keep the injected headers on this request even if staging redirects.
      const response = await route.fetch({
        headers: { ...await request.allHeaders(), ...headers },
        maxRedirects: 0,
        timeout: 30_000,
      });
      try {
        const location = response.headers().location;
        if (location && response.status() >= 300 && response.status() < 400 &&
            new URL(location, url).origin !== origin && request.isNavigationRequest()) {
          await route.abort();
        } else {
          await route.fulfill({ response });
        }
      } finally {
        await response.dispose();
      }
    } catch {
      await route.abort().catch(() => {});
    }
  });
}
const runId = randomBytes(5).toString('hex');
let sequence = 0;

export const test = base.extend({
  staging: [async ({}, use) => {
    stagingOrigin();
    accessHeaders();
    await use();
  }, { auto: true, scope: 'worker' }],
  context: async ({ context, request }, use) => {
    await expect.poll(async () => {
      const response = await safeGet(request, '/readyz');
      const status = response?.status();
      await response?.dispose();
      return status;
    }, { timeout: 300_000, intervals: [1000, 5000, 10_000], message: 'Staging /readyz returns 200' }).toBe(200);
    await routeStaging(context);
    await use(context);
  },
  isolatedPage: async ({ browser, contextOptions, baseURL, locale, viewport, isMobile, hasTouch }, use) => {
    const contexts = [];
    try {
      await use(async () => {
        const isolated = await browser.newContext({
          ...contextOptions, baseURL, locale, viewport, isMobile, hasTouch, serviceWorkers: 'block',
        });
        contexts.push(isolated);
        await routeStaging(isolated);
        return isolated.newPage();
      });
    } finally {
      for (const isolated of contexts) await isolated.close();
    }
  },
});

export function identity() {
  return {
    email: `sim-lockedout-${runId}-${++sequence}@example.test`,
    password: password(),
  };
}

export function password() {
  return `Sim!${randomBytes(18).toString('hex')}`;
}

async function safeGet(request, path) {
  const origin = stagingOrigin();
  const url = new URL(path, origin);
  if (url.origin !== origin) throw new Error('Staging API request has a different origin');
  try {
    return await request.get(url.href, { headers: accessHeaders(), maxRedirects: 0, timeout: 10_000 });
  } catch {
    // Playwright's raw API error can include request headers.
    return null;
  }
}

export async function open(page, path) {
  const origin = stagingOrigin();
  const url = new URL(path, origin);
  if (url.origin !== origin) throw new Error('Portal navigation has a different origin');
  try {
    return await page.goto(url.href, { waitUntil: 'domcontentloaded' });
  } catch (error) {
    const code = error.message.match(/net::ERR_[A-Z_]+/)?.[0];
    throw new Error(code ? `Portal navigation failed (${code})` : 'Portal navigation failed');
  }
}

export const form = route => `main form[action$="${route}"]`;

export async function submit(page, selector, fields, { timeout = 20_000, double = false } = {}) {
  const target = page.locator(selector);
  for (const [name, value] of Object.entries(fields)) {
    const input = target.locator(`[name="${name}"]`);
    if (typeof value === 'boolean') await input.setChecked(value);
    else {
      try {
        await input.fill(value);
      } catch {
        throw new Error(`Could not fill the ${name} field`);
      }
    }
  }
  const action = new URL(await target.getAttribute('action'), page.url());
  expect(action.origin === stagingOrigin(), 'Form posts to staging').toBe(true);
  const button = target.locator('button[type=submit], button:not([type])').first();
  try {
    const [response] = await Promise.all([
      page.waitForResponse(response => response.url() === action.href &&
        response.request().method() === 'POST', { timeout }),
      page.waitForEvent('framenavigated', { predicate: frame => frame === page.mainFrame(), timeout }),
      double ? button.dblclick() : button.click(),
    ]);
    await page.waitForLoadState('domcontentloaded');
    return response;
  } catch {
    throw new Error('The portal form submission did not complete');
  }
}

export async function messages(request, email, since) {
  const query = new URLSearchParams({ query: `to:${email}` });
  const response = await safeGet(request, `/__mailpit/api/v1/search?${query}`);
  try {
    expect(response?.status(), 'Mailpit search status').toBe(200);
    const body = await response.json();
    expect(Array.isArray(body.messages), 'Mailpit messages array').toBe(true);
    return body.messages.filter(message => Date.parse(message.Created) >= since &&
      message.To?.some(to => to.Address.toLowerCase() === email.toLowerCase()))
      .sort((a, b) => Date.parse(b.Created) - Date.parse(a.Created));
  } finally {
    await response?.dispose();
  }
}

export async function mailLink(request, email, since, pattern, subject) {
  let link;
  await expect.poll(async () => {
    const message = (await messages(request, email, since))
      .find(item => !subject || item.Subject === subject);
    if (!message) return false;
    const response = await safeGet(request, `/__mailpit/api/v1/message/${encodeURIComponent(message.ID)}`);
    try {
      expect(response?.status(), 'Mailpit message status').toBe(200);
      const body = await response.json();
      link = `${body.Text || ''}\n${body.HTML || ''}`.match(pattern)?.[0];
      return Boolean(link);
    } finally {
      await response?.dispose();
    }
  }, { timeout: 60_000, intervals: [1000, 2500, 5000], message: 'Expected link in the player mailbox' }).toBe(true);
  const origin = stagingOrigin();
  const url = URL.parse(link.replaceAll('&amp;', '&'));
  const mailOrigin = process.env.STAGING_MAIL_LINK_ORIGIN ?? origin;
  expect(url?.origin === mailOrigin && !url.username && !url.password,
    'Portal mail link uses the configured origin').toBe(true);
  return new URL(origin + url.pathname + url.search);
}

async function register(page, lang) {
  const account = identity();
  const since = Date.now() - 5000;
  const route = `/${lang}/register`;
  const fields = {
    email: account.email, password: account.password, password_confirmation: account.password,
    terms: true, privacy: true,
  };
  const response = await retrySharedLimit(async () => {
    expect((await open(page, route)).status()).toBe(200);
    const target = page.locator(form(route));
    const world = target.locator('select[name=world]');
    if (await world.count()) {
      const worldId = await world.locator('option:not([value=""])').first().getAttribute('value');
      await world.selectOption(worldId);
      await target.locator('select[name=sex]').selectOption('Female');
      await target.locator('select[name=vocation]').selectOption('Monk');
    }
    let challengeLimit;
    const observeChallenge = response => {
      if (response.status() === 429 && new URL(response.url()).pathname === '/register/abuse/challenge') {
        challengeLimit = response;
      }
    };
    page.on('response', observeChallenge);
    try {
      const submitted = await submit(page, form(route), fields, { timeout: 250_000 });
      return challengeLimit ?? submitted;
    } finally {
      page.off('response', observeChallenge);
    }
  });
  expect(response.status(), 'Registration POST').toBe(303);
  await expect(page).toHaveURL(`/${lang}/register/check-inbox`);
  await expect(page.locator('main')).toContainText(lang === 'pl'
    ? 'Sprawdź skrzynkę odbiorczą. Jeśli możemy wysłać wiadomość, znajdziesz w niej dalsze kroki.'
    : 'Check your inbox for an e-mail with the next steps.');
  return { ...account, since };
}

export async function activePlayer(page, request, lang) {
  const account = await register(page, lang);
  const pattern = /https:\/\/[^/\s<>"\x27]+\/(?:pl|en)\/verify-email\?token=[a-f0-9]+(?:&[^\s<>"\x27]*)?/;
  const url = await mailLink(request, account.email, account.since, pattern);
  expect((await open(page, url.href)).status(), 'Verification GET').toBe(200);
  const response = await submit(page, 'main form', { password: account.password });
  expect(response.status(), 'Verification POST').toBe(200);
  await expect(page.locator('main')).toContainText(lang === 'pl'
    ? 'Twój adres e-mail został zweryfikowany.' : 'Your e-mail has been verified.');
  return account;
}

export async function retrySharedLimit(operation) {
  let response = await operation();
  for (let retry = 0; retry < 2 && response.status() === 429; retry++) {
    await waitForRetry(response);
    response = await operation();
  }
  return response;
}

export async function waitForRetry(response) {
  const seconds = Number((await response.allHeaders())['retry-after']);
  expect(seconds).toBeGreaterThanOrEqual(1);
  expect(seconds).toBeLessThanOrEqual(60);
  await delay(seconds * 1000 + randomInt(1000, 4001));
}

export function totp(secret, step = Math.floor(Date.now() / 30_000)) {
  const authenticator = secret.startsWith('otpauth:')
    ? OTPAuth.URI.parse(secret)
    : new OTPAuth.TOTP({ secret, algorithm: 'SHA1', digits: 6, period: 30 });
  return authenticator.generate({ timestamp: step * 30_000 });
}
