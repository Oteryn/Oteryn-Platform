import { randomBytes } from 'node:crypto';
import { setTimeout as sleep } from 'node:timers/promises';
import { expect, test as base } from '@playwright/test';

import { origin } from './staging-origin.mjs';

const id = process.env.STAGING_CF_ACCESS_CLIENT_ID;
const secret = process.env.STAGING_CF_ACCESS_CLIENT_SECRET;
if (Boolean(id) !== Boolean(secret)) throw new Error('Supply both staging Cloudflare Access variables');
const stagingHeaders = id ? {
  'CF-Access-Client-Id': id,
  'CF-Access-Client-Secret': secret,
} : {};
const mailRoot = '/__mailpit/api/v1';
const run = randomBytes(6).toString('hex');
let accounts = 0;

export const test = base.extend({
  page: async ({ context, page }, use) => {
    await restrictToStaging(context);
    await use(page);
  },
});

export async function restrictToStaging(context) {
  await context.route('**/*', async route => {
    const browserRequest = route.request();
    const url = new URL(browserRequest.url());
    if (url.origin !== origin) return route.abort();

    // A header override on route.continue() follows redirects. Fetch one hop
    // and let Chromium handle the response without those request headers.
    let response;
    try {
      response = await route.fetch({
        headers: { ...browserRequest.headers(), ...stagingHeaders },
        maxRedirects: 0,
        timeout: 20_000,
      });
      const location = response.headers().location;
      if (response.status() >= 300 && response.status() < 400 && location
          && new URL(location, browserRequest.url()).origin !== origin) return await route.abort();
      await route.fulfill({ response });
    } catch {
      await route.abort().catch(() => {});
    } finally {
      await response?.dispose().catch(() => {});
    }
  });
}

// APIRequestContext errors can include outgoing headers. Surface only the
// method and path template chosen by the test when transport fails.
export async function request(api, method, path, options = {}) {
  const url = new URL(path, origin);
  if (url.origin !== origin) throw new Error('Expected a staging path');
  try {
    return await api.fetch(url.href, {
      ...options, method, maxRedirects: 0, timeout: 12_000,
      headers: { origin, ...options.headers, ...stagingHeaders },
    });
  } catch {
    throw new Error(`Staging ${method} transport failed`);
  }
}

export async function status(api, method, path, expected, options) {
  const response = await request(api, method, path, options);
  expect(response.status(), `${method} ${path}`).toBe(expected);
  return response;
}

export async function ready(api) {
  await expect.poll(async () => {
    try {
      return (await request(api, 'GET', '/readyz')).status();
    } catch {
      return 0;
    }
  }, { timeout: 300_000, intervals: [2_000, 5_000], message: 'Staging /readyz' }).toBe(200);
}

export async function mailSearch(api, address = newAccount().email) {
  const query = new URLSearchParams({ query: `to:${address}` });
  const response = await request(api, 'GET', `${mailRoot}/search?${query}`);
  expect(response.status(), 'Mailpit recipient search HTTP status').toBe(200);
  const { messages } = await response.json();
  expect(messages === null || Array.isArray(messages), 'Mailpit search message list').toBe(true);
  return messages ?? [];
}

async function mail(api, address, since, match) {
  const deadline = Date.now() + 60_000;
  while (Date.now() < deadline) {
    const messages = await mailSearch(api, address);
    const candidates = messages.sort((a, b) => Date.parse(b.Created) - Date.parse(a.Created))
      .slice(0, 100).filter(entry =>
      Date.parse(entry.Created) >= since && entry.To?.some(recipient => recipient.Address === address));
    for (const entry of candidates) {
      const message = await request(api, 'GET', `${mailRoot}/message/${encodeURIComponent(entry.ID)}`);
      expect(message.status(), 'Mailpit message HTTP status').toBe(200);
      const { Text, HTML } = await message.json();
      const value = match([Text, HTML].filter(Boolean).join('\n'));
      if (value) return value;
    }
    await sleep(2_000);
  }
  throw new Error('No matching message to this test account arrived within 60 seconds');
}

function newAccount() {
  const suffix = `${run}-${++accounts}`;
  return {
    email: `sim-m-support-${suffix}@example.test`,
    password: `Qf7!${randomBytes(18).toString('base64url')}`,
    label: `Sim ${suffix}`,
  };
}

export async function fill(form, values) {
  for (const [name, value] of Object.entries(values)) {
    const field = form.locator(`[name="${name}"]`);
    if (typeof value === 'boolean') await field.setChecked(value);
    else if (await field.evaluate(el => el.tagName === 'SELECT')) await field.selectOption(value);
    else await field.fill(value);
  }
}

export async function submit(form, values) {
  await fill(form, values);
  await form.locator('button').click();
}

export async function formData(form) {
  return form.evaluate(element => ({
    path: new URL(element.action).pathname,
    values: Object.fromEntries(new FormData(element)),
  }));
}

async function startRegistration(page, lang, account) {
  for (let attempt = 0; attempt < 3; attempt++) {
    const outcome = await submitRegistration(page, lang, account);
    if (outcome.rateLimited === false) {
      expect(outcome.challengeCode, 'Registration challenge HTTP status').toBe(200);
      expect(outcome.code, 'Registration submission HTTP status').toBe(303);
      await expect(page).toHaveURL(new RegExp(`/${lang}/register/check-inbox$`), { timeout: 45_000 });
      await expect(page.locator('main h1')).toHaveText(lang === 'pl'
        ? 'Weryfikacja adresu e-mail' : 'E-mail verification');
      await expect(page.getByRole('status')).toHaveText(lang === 'pl'
        ? 'Sprawdź skrzynkę odbiorczą. Jeśli możemy wysłać wiadomość, znajdziesz w niej dalsze kroki.'
        : 'Check your inbox for an e-mail with the next steps.');
      return outcome.since;
    }
    if (attempt === 2) break;
    await sleep((outcome.retryAfter + 1) * 1_000);
  }
  throw new Error('Registration was rate limited after two delayed retries');
}

async function submitRegistration(page, lang, account) {
  const registration = await page.goto(`/${lang}/register`);
  expect(registration.status()).toBe(200);
  const form = page.locator('main form[action$="/register"]');
  await form.locator('[name="work_token"]').waitFor({ state: 'attached' });
  const since = Date.now() - 1_000;
  const challengeResponse = page.waitForResponse(response =>
    new URL(response.url()).pathname === `/${lang}/register/abuse/challenge`
      && response.request().method() === 'POST', { timeout: 30_000 });
  const outcome = page.waitForResponse(response => {
    const path = new URL(response.url()).pathname;
    return response.request().method() === 'POST' && (path === `/${lang}/register`
      || (path === `/${lang}/register/abuse/challenge` && response.status() !== 200));
  }, { timeout: 60_000 });
  const [challenge, response] = await Promise.all([
    challengeResponse,
    outcome,
    submit(form, {
      email: account.email, password: account.password, password_confirmation: account.password,
      terms: true, privacy: true,
    }),
  ]);
  const limited = [challenge, response].find(reply => reply.status() === 429);
  const retryAfter = Number(limited?.headers()['retry-after']);
  return {
    since,
    code: response.status(),
    challengeCode: challenge.status(),
    rateLimited: Boolean(limited),
    retryAfter: Number.isFinite(retryAfter) && retryAfter > 0 ? Math.min(60, retryAfter) : 60,
  };
}

export async function register(page, lang) {
  const account = newAccount();
  const since = await startRegistration(page, lang, account);
  const verification = await mail(page.request, account.email, since, body =>
    body.match(/\/(?:pl|en)\/verify-email\?token=[a-f0-9]+/)?.[0]);
  try {
    const response = await page.goto(verification);
    expect(response.status(), 'Email verification page').toBe(200);
    await submit(page.locator('main form[action*="/verify-email?"]'), { password: account.password });
    await expect(page.getByRole('status')).toHaveText(lang === 'pl'
      ? 'Twój adres e-mail został zweryfikowany.'
      : 'Your e-mail has been verified.');
  } catch {
    throw new Error('The account email verification did not complete');
  }
  try {
    await page.goto(`/${lang}/login`);
    await submit(page.locator('main form[action$="/login"]'), {
      email: account.email, password: account.password,
    });
    await expect(page).toHaveURL(new RegExp(`/${lang}/$`));
  } catch {
    throw new Error('Test account sign-in did not complete');
  }
  return account;
}

export async function openAccountLink(page, lang, section) {
  await page.goto(`/${lang}/`);
  const menu = page.locator('#portal-menu-toggle');
  if (await menu.isVisible()) await menu.click();
  const link = page.locator(`a[href="/${lang}/support/${section}"]`);
  const visibleLink = link.filter({ visible: true }).first();
  if (!await visibleLink.isVisible()) await page.locator('[data-account-link]').first().click();
  await visibleLink.click();
  await expect(page).toHaveURL(new RegExp(`/${lang}/support/${section}$`));
}
