import { randomBytes } from 'node:crypto';
import { isIP } from 'node:net';
import { setTimeout as delay } from 'node:timers/promises';
import { expect, test as base } from '@playwright/test';
import { TOTP } from 'otpauth';

function stagingOrigin(name, fallback) {
  const value = process.env[name] ?? fallback;
  let url;
  try {
    url = new URL(value);
  } catch {
    throw new Error(name + ' must name a deployed HTTPS staging origin');
  }
  if (url.protocol !== 'https:' || url.username || url.password ||
      url.pathname !== '/' || url.search || url.hash ||
      (!url.hostname.includes('.') || /\.localhost\.?$/i.test(url.hostname) || isIP(url.hostname))) {
    throw new Error(name + ' must name a deployed HTTPS staging origin');
  }
  return url.origin;
}

export const publicOrigin = () => stagingOrigin('STAGING_URL');
export const adminOrigin = () => stagingOrigin('STAGING_ADMIN_URL', publicOrigin());
const originFor = path => /^\/(?:en\/|pl\/)?admin(?:[/?]|$)/.test(path)
  ? adminOrigin() : publicOrigin();

function destination(path, origin) {
  const url = new URL(path, origin);
  if (url.origin !== origin) throw new Error('Expected a staging URL');
  return url;
}
const mail = '/__mailpit/api/v1';
const mailList = mail + '/messages?limit=100';

function accessHeaders() {
  const id = process.env.STAGING_CF_ACCESS_CLIENT_ID;
  const secret = process.env.STAGING_CF_ACCESS_CLIENT_SECRET;
  if (!id && !secret) return {};
  if (!id || !secret) throw new Error('Staging Cloudflare Access environment variables are required');
  return { 'CF-Access-Client-Id': id, 'CF-Access-Client-Secret': secret };
}

export async function stagingRequest(request, path, options = {}) {
  const url = destination(path, originFor(path));
  const headers = accessHeaders();
  try {
    return await request.fetch(url.href, {
      ...options,
      headers: { ...options.headers, ...headers },
      maxRedirects: 0,
      timeout: 15_000,
    });
  } catch {
    throw new Error('Staging HTTP request failed before an HTTP response');
  }
}

async function protect(context) {
  const headers = accessHeaders();
  const origins = new Set([publicOrigin(), adminOrigin()]);
  await context.route('**/*', async route => {
    const request = route.request();
    const url = new URL(request.url());
    if (!origins.has(url.origin)) {
      if (request.isNavigationRequest() && !request.frame().parentFrame()) await route.abort();
      else await route.continue();
      return;
    }
    if (!Object.keys(headers).length) {
      await route.continue();
      return;
    }
    // Sending these headers through continue() would also send them on redirects.
    let response;
    try {
      response = await route.fetch({
        headers: { ...await request.allHeaders(), ...headers },
        maxRedirects: 0,
        timeout: 15_000,
      });
    } catch {
      // Playwright transport errors can include request headers.
    }
    try {
      if (response) await route.fulfill({ response });
      else await route.abort();
    } catch (error) {
      // Reloads and closing a tab can cancel in-flight resources.
      if (!/already handled|has been closed|Invalid InterceptionId|Invalid requestId/i.test(error.message)) {
        throw new Error('Could not finish the routed staging request');
      }
    }
  });
}

export const test = base.extend({
  actors: async ({ browser, context, locale, viewport }, use) => {
    await protect(context);
    const extra = [];
    try {
      await use(async () => {
        const actor = await browser.newContext({
          locale, viewport, serviceWorkers: 'block',
        });
        extra.push(actor);
        await protect(actor);
        return actor.newPage();
      });
    } finally {
      await Promise.all(extra.map(actor => actor.close()));
    }
  },
  page: async ({ page, actors }, use) => {
    await use(page);
  },
});

async function waitReady(request) {
  publicOrigin();
  adminOrigin();
  accessHeaders();
  await expect.poll(async () => {
    try {
      const response = await stagingRequest(request, '/readyz');
      const status = response.status();
      await response.dispose();
      return status;
    } catch {
      return 0;
    }
  }, { timeout: 300_000, intervals: [1_000, 5_000], message: 'Staging readiness' }).toBe(200);
}

test.beforeEach(async ({ request }) => waitReady(request));

export { expect };
export const pathOf = page => new URL(page.url()).pathname;
export const language = (lang, pl, en) => lang === 'pl' ? pl : en;

const password = () => 'Qa!' + randomBytes(24).toString('base64url');

export function colleague() {
  const domain = process.env.STAGING_COLLEAGUE_EMAIL_DOMAIN;
  if (!domain || !/^[a-z0-9-]+(?:\.[a-z0-9-]+)+$/i.test(domain)) {
    throw new Error('STAGING_COLLEAGUE_EMAIL_DOMAIN must name the staging mail sink domain');
  }
  return {
    email: 'sim-platform-admin-' + randomBytes(8).toString('hex') + '@' + domain,
    password: password(),
  };
}

export async function visit(page, path, status = 200, origin = originFor(path)) {
  const url = destination(path, origin);
  let response;
  try {
    response = await page.goto(url.href, { waitUntil: 'domcontentloaded' });
  } catch {
    throw new Error('Staging navigation failed before an HTTP response');
  }
  expect(response?.status(), 'Navigation HTTP status').toBe(status);
  return response;
}

export async function form(page, selector, values, button = 'button', {
  sensitive = false, registration = false,
} = {}) {
  const target = page.locator(selector);
  const submit = async () => {
    for (const [name, value] of Object.entries(values)) {
      const field = target.locator('[name="' + name + '"]');
      if (typeof value === 'boolean') await field.setChecked(value);
      else if (await field.evaluate(node => node.tagName === 'SELECT')) await field.selectOption(value);
      else await field.fill(value);
    }
    const action = new URL(await target.evaluate(node => node.action));
    if (action.origin !== new URL(page.url()).origin) throw new Error('Expected a same-origin form');
    const result = page.waitForResponse(response =>
      response.request().method() === 'POST' && new URL(response.url()).pathname === action.pathname,
    { timeout: registration ? 250_000 : 25_000 });
    const [response] = await Promise.all([result, target.locator(button).click()]);
    return response;
  };
  for (let attempt = 0; attempt < 3; attempt++) {
    const formUrl = page.url();
    let rateLimit;
    const onResponse = response => {
      if (response.status() === 429 && new URL(response.url()).pathname === '/register/abuse/challenge') {
        rateLimit = response;
      }
    };
    if (registration) page.on('response', onResponse);
    let response;
    try {
      response = await submit();
    } catch (error) {
      if (!sensitive) throw error;
      throw new Error('Could not submit the credential form');
    } finally {
      if (registration) page.off('response', onResponse);
    }
    if (response.status() === 429) rateLimit = response;
    if (!rateLimit) return response;
    if (attempt === 2) throw new Error('Shared staging rate limit persisted after two waits');
    const retryAfter = Number(await rateLimit.headerValue('retry-after'));
    await delay(Math.min(120, Math.max(65, retryAfter || 0)) * 1_000);
    await visit(page, formUrl, 200, new URL(formUrl).origin);
  }
}

export async function waitForPath(page, path) {
  await expect.poll(() => pathOf(page)).toBe(path);
}

export async function checkMail(request) {
  const response = await stagingRequest(request, mailList);
  const status = response.status();
  await response.dispose();
  expect(status, 'Mailpit list status').toBe(200);
}

async function mailMessage(request, email, subject, since) {
  const deadline = Date.now() + 60_000;
  do {
    const response = await stagingRequest(request, mailList);
    const status = response.status();
    if (status !== 200) {
      await response.dispose();
        expect(status, 'Mailpit list status').toBe(200);
    }
    const { messages = [] } = await response.json();
    await response.dispose();
    const message = (messages ?? [])
      .filter(entry => subject.test(entry.Subject) && Date.parse(entry.Created) >= since &&
        entry.To.some(recipient => recipient.Address.toLowerCase() === email.toLowerCase()))
      .sort((a, b) => Date.parse(b.Created) - Date.parse(a.Created))
      .at(0);
    if (message) {
      const detail = await stagingRequest(request, mail + '/message/' + encodeURIComponent(message.ID));
      const status = detail.status();
      expect(status, 'Mailpit message status').toBe(200);
      const { Text, HTML } = await detail.json();
      await detail.dispose();
      return (Text ?? '') + '\n' + (HTML ?? '');
    }
    await delay(Math.max(0, Math.min(2_000, deadline - Date.now())));
  } while (Date.now() < deadline);
}

async function mailLink(request, email, subject, since, path) {
  const message = await mailMessage(request, email, subject, since);
  if (!message) return;
  const links = message.match(/https?:\/\/[^\s<>"']+/g) ?? [];
  for (const candidate of links) {
    let link;
    try {
      link = new URL(candidate.replaceAll('&amp;', '&'));
    } catch {
      continue;
    }
    if (link.origin === publicOrigin() &&
        path.test(link.pathname)) {
      return link.pathname + link.search;
    }
  }
  throw new Error('The newest matching message did not contain the expected portal link');
}

export async function requestReset(page, lang, email) {
  await visit(page, '/' + lang + '/forgot-password');
  const response = await form(page, 'main form', { email }, 'button', { sensitive: true });
  expect(response.status()).toBe(302);
  await waitForPath(page, '/' + lang + '/forgot-password');
  await expect(page.getByRole('status')).toHaveText(language(lang,
    'Jeśli konto z tym adresem istnieje, wysłaliśmy link do zresetowania hasła.',
    'If an account exists for that email, a password reset link has been sent.'));
}

export async function signIn(page, lang, account, staff = false) {
  const origin = staff ? adminOrigin() : publicOrigin();
  const dedicated = staff && origin !== publicOrigin();
  const query = staff ? '?' + new URLSearchParams({ next: '/admin' }) : '';
  await visit(page, '/' + lang + '/login' + query, 200, origin);
  const response = await form(page, 'main form[action*="/login"]',
    { email: account.email, password: account.password }, 'button', { sensitive: true });
  const location = await response.headerValue('location');
  const challenge = location && /\/mfa\/challenge$/.test(destination(location, origin).pathname);
  expect(response.status(), 'Login accepted').toBe(dedicated && !challenge ? 303 : 302);
  if (challenge) {
    await waitForPath(page, '/' + lang + '/mfa/challenge');
    const code = account.codes?.shift() ?? (account.secret && await authenticatorCode(account.secret));
    expect(Boolean(code), 'MFA credential available').toBe(true);
    const result = await form(page, 'main form:has(input[name=code])', { code },
      'button', { sensitive: true });
    expect(result.status(), 'MFA challenge accepted').toBe(dedicated ? 303 : 302);
  }
  await waitForPath(page, staff ? '/admin' : '/' + lang + '/');
}

export async function founder(page, request, lang, staff = false) {
  await checkMail(request);
  const email = process.env.STAGING_FOUNDER_EMAIL;
  if (!email) throw new Error('STAGING_FOUNDER_EMAIL must name a dedicated staging account');
  const account = { email, password: password(), secret: process.env.STAGING_FOUNDER_TOTP_SECRET };
  // Reset delivery language follows the account preference, which may differ from this project.
  const since = Date.now() - 2_000;
  await requestReset(page, lang, account.email);
  const linkPattern = /^\/(pl|en)\/reset-password\/[a-f0-9]{64}$/;
  const link = await mailLink(request, account.email,
    /^Reset your Oteryn password$|^Zresetuj hasło do Oteryn$/, since, linkPattern);
  expect(Boolean(link), 'Founder reset mail arrived').toBe(true);
  const resetLang = link.split('/')[1];
  await visit(page, link);
  const fields = {
    email: account.email, password: account.password, password_confirmation: account.password,
  };
  const rejected = await form(page, 'main form', {
    ...fields, password_confirmation: account.password + 'x',
  }, 'button', { sensitive: true });
  expect(rejected.status(), 'Mismatched reset confirmation response').toBe(302);
  await expect(page.getByRole('alert')).toHaveText(language(resetLang,
    'Link jest nieprawidłowy lub wygasł albo hasła nie są identyczne. W razie potrzeby poproś o nowy link.',
    'This password reset link is invalid or expired, or the passwords do not match. Request a new link if needed.'));
  const reset = await form(page, 'main form', fields, 'button', { sensitive: true });
  expect(reset.status()).toBe(302);
  expect((await reset.headerValue('location')) === '/' + resetLang + '/login',
    'Password reset returned to sign-in').toBe(true);
  await signIn(page, lang, account, staff);
  return account;
}

export async function submitRegistration(page, account, password = account.password) {
  return form(page, 'main form[action$="/register"]', {
    email: account.email, password: account.password, password_confirmation: password,
    terms: true, privacy: true,
  }, 'button', { sensitive: true, registration: true });
}

export async function register(page, request, lang) {
  const account = colleague();
  const since = Date.now() - 2_000;
  await visit(page, '/' + lang + '/register');
  const response = await submitRegistration(page, account);
  expect(response.status(), 'Registration accepted').toBe(303);
  await waitForPath(page, '/' + lang + '/register/check-inbox');
  const link = await mailLink(request, account.email,
    /.+/, since, /^\/(pl|en)\/verify-email$/);
  expect(Boolean(link), 'Registration verification mail arrived').toBe(true);
  await visit(page, link);
  const verification = await form(page, 'main form[action*="/verify-email?"]',
    { password: account.password }, 'button', { sensitive: true });
  expect(verification.status(), 'Verification accepted').toBe(200);
  await expect(page.getByRole('status')).toHaveText(language(lang,
    'Twój adres e-mail został zweryfikowany.', 'Your e-mail has been verified.'));
  return account;
}

export async function authenticatorCode(secret, fresh = false) {
  if (!secret) throw new Error('An authenticator setup key is required');
  const remaining = 30_000 - Date.now() % 30_000;
  if (fresh || remaining < 5_000) await delay(remaining + 150);
  try {
    return new TOTP({ secret }).generate();
  } catch {
    throw new Error('Invalid authenticator setup key');
  }
}

export async function enroll(page, lang, account, staff = false) {
  await visit(page, '/' + lang + '/mfa', 200, staff ? adminOrigin() : publicOrigin());
  const start = await form(page, 'main form[action$="/mfa/enroll"]',
    { password: account.password }, 'button', { sensitive: true });
  expect(start.status(), 'Authenticator enrollment started').toBe(200);
  account.secret = await page.locator('main .op-prose').innerText();
  const confirm = await form(page, 'main form[action$="/mfa/confirm"]',
    { password: account.password, code: await authenticatorCode(account.secret) }, 'button', { sensitive: true });
  expect(confirm.status(), 'Authenticator enrollment accepted').toBe(200);
  const codes = page.locator('main textarea[readonly]');
  await expect(codes).toHaveCount(8);
  account.codes = await codes.allTextContents();
  await signIn(page, lang, account, staff);
}
