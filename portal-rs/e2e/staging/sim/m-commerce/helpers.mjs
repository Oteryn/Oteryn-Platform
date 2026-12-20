import { randomBytes } from 'node:crypto';
import { setTimeout as delay } from 'node:timers/promises';
import { expect } from '@playwright/test';
import { TOTP } from 'otpauth';

function configuredOrigin() {
  const value = process.env.OTERYN_STAGING_URL;
  if (!value) return undefined;
  try {
    const url = new URL(value);
    if (url.protocol === 'https:' && !url.username && !url.password &&
        url.pathname === '/' && !url.search && !url.hash) return url.origin;
  } catch {
    // Omit the supplied value from diagnostics.
  }
  throw new Error('OTERYN_STAGING_URL must be an HTTPS origin');
}

export const origin = configuredOrigin();
export const proxy = process.env.HTTPS_PROXY ? { server: process.env.HTTPS_PROXY } : undefined;

function accessHeaders() {
  const id = process.env.STAGING_CF_ACCESS_CLIENT_ID;
  const secret = process.env.STAGING_CF_ACCESS_CLIENT_SECRET;
  if (!id && !secret) return {};
  if (!id || !secret) throw new Error('Staging Cloudflare Access credentials are required');
  return { 'cf-access-client-id': id, 'cf-access-client-secret': secret };
}

function stagingUrl(path) {
  const url = new URL(path, origin);
  if (url.origin !== origin || url.username || url.password) {
    throw new Error('Expected an HTTPS staging URL');
  }
  return url;
}

export async function stagingBrowser(context) {
  const access = accessHeaders();
  await context.route('**/*', async route => {
    const browserRequest = route.request();
    const url = new URL(browserRequest.url());
    if (url.origin !== origin) return route.abort('blockedbyclient');

    // continue({ headers }) would carry header overrides into redirects.
    // Fetch exactly one hop and let Chromium perform redirects itself.
    try {
      const response = await route.fetch({
        headers: { ...browserRequest.headers(), ...access },
        maxRedirects: 0,
        timeout: 20_000,
      });
      try {
        const location = response.headers().location;
        if (location && response.status() >= 300 && response.status() < 400) {
          const target = new URL(location, url);
          if (target.origin !== origin) return await route.abort('blockedbyclient');
        }
        await route.fulfill({ response });
      } finally {
        await response.dispose();
      }
    } catch {
      await route.abort('failed').catch(() => {});
    }
  });
}

export async function stagingRequest(context, path, options = {}) {
  const url = stagingUrl(path);
  try {
    return await context.fetch(url.href, {
      ...options,
      headers: { ...options.headers, ...accessHeaders() },
      maxRedirects: 0,
      timeout: 15_000,
    });
  } catch {
    // Playwright transport errors may embed request headers in their call log.
    throw new Error('Staging HTTP request did not complete');
  }
}

export async function ready(context) {
  if (!origin) throw new Error('Set OTERYN_STAGING_URL to the deployed staging HTTPS origin');
  accessHeaders();
  let last = 'no response';
  const until = Date.now() + 5 * 60_000;
  do {
    try {
      const response = await stagingRequest(context, '/readyz');
      last = response.status();
      await response.dispose();
      if (last === 200) return;
    } catch {
      last = 'no response';
    }
    await delay(5_000);
  } while (Date.now() < until);
  throw new Error(`Staging readiness did not reach HTTP 200 within five minutes (last: ${last})`);
}

class AccountSetupUnavailable extends Error {}
class AccountStepFailed extends Error {}

function checkStatus(actual, expected, step) {
  if (actual !== expected) {
    throw new AccountStepFailed(`${step} returned HTTP ${actual}, expected ${expected}`);
  }
}

async function latestMail(context, email, since, match) {
  const deadline = Date.now() + 60_000;
  const inspected = new Set();
  while (Date.now() < deadline) {
    const listing = await stagingRequest(context, '/__mailpit/api/v1/messages?limit=100');
    const status = listing.status();
    if (status === 404 || status === 405) {
      await listing.dispose();
      throw new AccountSetupUnavailable(`Mailpit is unavailable during account setup (HTTP ${status})`);
    }
    expect(status, 'Mailpit listing').toBe(200);
    const { messages } = await listing.json();
    await listing.dispose();
    const newest = messages.slice(0, 100)
      .filter(message => message.To.some(recipient => recipient.Address.toLowerCase() === email))
      .filter(message => Date.parse(message.Created) >= since && !inspected.has(message.ID))
      .sort((left, right) => Date.parse(right.Created) - Date.parse(left.Created));
    for (const message of newest) {
      const response = await stagingRequest(context, `/__mailpit/api/v1/message/${encodeURIComponent(message.ID)}`);
      expect(response.status(), 'Mailpit message detail').toBe(200);
      const { Text, HTML } = await response.json();
      await response.dispose();
      inspected.add(message.ID);
      const result = match(Text ?? '', HTML ?? '');
      if (result) return result;
    }
    await delay(3_000);
  }
  throw new AccountSetupUnavailable('No matching message reached the test account within 60 seconds');
}

function mailLink(context, email, since, pathPattern) {
  return latestMail(context, email, since, (text, html) => {
    for (const candidate of (text + '\n' + html).match(/https?:\/\/[^\s<>"']+/g) ?? []) {
      let url;
      try {
        url = new URL(candidate.replaceAll('&amp;', '&'));
      } catch {
        continue;
      }
      if (pathPattern.test(url.pathname) && url.origin === origin) {
        return stagingUrl(url.pathname + url.search).href;
      }
    }
  });
}

async function form(page, path, fields) {
  const current = page.url();
  let status = await submit(page, path, fields);
  if (status === 429) {
    await delay(65_000);
    await page.goto(current);
    status = await submit(page, path, fields);
  }
  if (status === 429) {
    throw new AccountSetupUnavailable(`Account setup ${path} rate-limited both attempts (HTTP 429)`);
  }
  return status;
}

async function submit(page, path, fields) {
  const target = page.locator(`main form[action$="${path}"], main form[action*="${path}?"]`);
  for (const [name, value] of Object.entries(fields)) {
    const field = target.locator(`[name="${name}"]`);
    if (value === true) await field.check();
    else await field.fill(value);
  }
  const [submitted] = await Promise.all([
    page.waitForResponse(reply => reply.request().method() === 'POST' &&
      new URL(reply.url()).origin === origin && new URL(reply.url()).pathname.endsWith(path),
    { timeout: 45_000 }),
    target.locator('button:not([type=button])').first().click({ timeout: 15_000 }),
  ]);
  await page.waitForLoadState('domcontentloaded');
  return submitted.status();
}

function password() {
  return `Aa1!${randomBytes(20).toString('hex')}`;
}

async function guardedStep(label, action) {
  try {
    return await action();
  } catch (error) {
    if (error instanceof AccountSetupUnavailable || error instanceof AccountStepFailed) throw error;
    // Credentials, verification links and form values are kept out of assertion output.
    throw new Error(label);
  }
}

async function login(page, lang, email, pass) {
  await guardedStep('Login did not establish an account session', async () => {
    checkStatus((await page.goto(`/${lang}/login`)).status(), 200, 'Login form');
    checkStatus(await form(page, '/login', { email, password: pass }), 302, 'Login submission');
    if (new URL(page.url()).pathname.endsWith('/login')) {
      throw new AccountStepFailed('Login submission returned to the login form');
    }
  });
}

export async function registerPlayer(page, lang, suffix) {
  const email = `sim-m-commerce-${randomBytes(6).toString('hex')}-${suffix}@example.test`;
  const pass = password();
  const since = Math.floor(Date.now() / 1000) * 1000;
  expect((await page.goto(`/${lang}/register`)).status(), 'registration form').toBe(200);
  const status = await guardedStep('Registration form did not submit', () => form(page, '/register', {
    email, password: pass, password_confirmation: pass, terms: true, privacy: true,
  }));
  checkStatus(status, 303, 'Registration submission');
  await expect(page).toHaveURL(`/${lang}/register/check-inbox`);
  await expect(page.locator('main')).toContainText(lang === 'pl'
    ? 'Sprawdź skrzynkę odbiorczą — wysłaliśmy wiadomość z dalszymi krokami.'
    : 'Check your inbox for an e-mail with the next steps.');
  const link = await mailLink(page.request, email, since, /^\/(pl|en)\/verify-email$/);
  await guardedStep('Player email verification did not complete', async () => {
    expect((await page.goto(link)).status()).toBe(200);
    expect(await form(page, '/verify-email', { password: pass })).toBe(200);
    await expect(page.locator('main')).toContainText(lang === 'pl'
      ? 'Twój adres e-mail został zweryfikowany.' : 'Your e-mail has been verified.');
  });
  await login(page, lang, email, pass);
  await requireAccount(page, lang);
}

export async function signInStaff(page, lang, role) {
  const prefix = `OTERYN_STAGING_${role.toUpperCase().replaceAll('-', '_')}`;
  const email = process.env[`${prefix}_EMAIL`];
  const password = process.env[`${prefix}_PASSWORD`];
  const secret = process.env[`${prefix}_TOTP`];
  if (!email || !password || !secret) {
    throw new Error(`Set ${prefix}_EMAIL, ${prefix}_PASSWORD and ${prefix}_TOTP for the dedicated staging account`);
  }
  await login(page, lang, email, password);
  await guardedStep('Staff MFA did not establish a verified account session', async () => {
    await expect(page).toHaveURL(`/${lang}/mfa/challenge`);
    const code = new TOTP({ secret, algorithm: 'SHA1', digits: 6, period: 30 }).generate();
    checkStatus(await form(page, '/mfa/challenge', { code }), 302, 'TOTP challenge');
  });
  await requireAccount(page, lang);
}

async function requireAccount(page, lang) {
  await guardedStep('Could not verify the authenticated account page', async () => {
    checkStatus((await page.goto(`/${lang}/news`)).status(), 200, 'News page');
    await expect(page.locator(`form[action="/${lang}/logout"]`).first()).toBeAttached();
  });
}
