import { randomBytes } from 'node:crypto';
import { setTimeout as pause } from 'node:timers/promises';
import { test as base, expect } from '@playwright/test';
import { TOTP } from 'otpauth';

function setting(name) {
  const value = process.env[name];
  if (!value) throw new Error(`Set ${name} for the deployed staging run.`);
  return value;
}

function stagingOrigin(name) {
  const value = process.env[name];
  if (!URL.canParse(value)) throw new Error(`Set ${name} to an HTTPS staging origin.`);
  const url = new URL(value);
  if (url.protocol !== 'https:' || url.username || url.password
      || url.pathname !== '/' || url.search || url.hash) {
    throw new Error(`Set ${name} to an HTTPS staging origin.`);
  }
  return url.origin;
}

function accessHeaders() {
  if (!process.env.STAGING_CF_ACCESS_CLIENT_ID && !process.env.STAGING_CF_ACCESS_CLIENT_SECRET) return {};
  return {
    'CF-Access-Client-Id': setting('STAGING_CF_ACCESS_CLIENT_ID'),
    'CF-Access-Client-Secret': setting('STAGING_CF_ACCESS_CLIENT_SECRET'),
  };
}

export const test = base.extend({
  stagingURL: async ({}, use) => {
    await use(stagingOrigin('STAGING_URL'));
  },
  staging: async ({ stagingURL, browser }, use, info) => {
    const headers = accessHeaders();
    const contexts = [];
    const { locale, viewport, serviceWorkers } = info.project.use;
    try {
      await use({
        async openPage({ staff = false } = {}) {
          const baseURL = staff ? stagingOrigin('STAGING_ADMIN_URL') : stagingURL;
          const context = await browser.newContext({ baseURL, locale, viewport, serviceWorkers });
          contexts.push(context);
          // Scope Access headers to a single request on the configured origin.
          // Follow redirects in the browser so those headers cannot carry over.
          if (Object.keys(headers).length) {
            await context.route(`${baseURL}/**`, async route => {
              const response = await route.fetch({
                headers: { ...route.request().headers(), ...headers },
                maxRedirects: 0,
                timeout: 20000,
              });
              try {
                await route.fulfill({ response });
              } finally {
                await response.dispose();
              }
            });
          }
          return context.newPage();
        },
      });
    } finally {
      for (const context of contexts) {
        await context.unrouteAll({ behavior: 'wait' });
        await context.close();
      }
    }
  },
});

export const runId = () => randomBytes(7).toString('hex');
export const pathOf = page => new URL(page.url()).pathname;
export const formFor = (page, action) => page.locator(`main form:is([action$="${action}"], [action*="${action}?"])`);
export const adminForm = (page, action) => page.locator(`main form:has(input[name=action][value="${action}"])`);

export async function ready(page) {
  await expect.poll(async () => {
    try {
      const response = await page.request.get('/readyz', {
        headers: accessHeaders(), maxRedirects: 0, timeout: 8000,
      });
      const status = response.status();
      await response.dispose();
      return status;
    } catch {
      return 'connection failed';
    }
  }, { message: 'Staging GET /readyz returns 200', timeout: 300_000, intervals: [5000] }).toBe(200);
}

export async function visit(page, path, status = 200) {
  const response = await page.goto(path, { waitUntil: 'domcontentloaded' });
  expect(response.status(), `GET ${path.split('?')[0]}`).toBe(status);
}

export async function click(form, fields = {}) {
  for (const [name, value] of Object.entries(fields)) {
    const field = form.locator(`[name="${name}"]`);
    if (typeof value === 'boolean') await field.setChecked(value);
    else if (await field.evaluate(element => element.tagName === 'SELECT')) await field.selectOption(value);
    else await field.fill(value);
  }
  await form.getByRole('button').first().click();
}

async function signInFields(form, fields, origin) {
  try {
    if (new URL(form.page().url()).origin !== origin
        || await form.evaluate(element => new URL(element.action).origin) !== origin) {
      throw new Error('Unexpected account form origin.');
    }
    await click(form, fields);
  } catch {
    throw new Error('Could not submit the staging account form.');
  }
}

export async function captureForm(form) {
  return form.evaluate(element => ({
    path: new URL(element.action).pathname,
    fields: Object.fromEntries(new FormData(element)),
  }));
}

export async function post(page, form, overrides = {}) {
  try {
    return await page.request.post(form.path, {
      form: { ...form.fields, ...overrides },
      headers: { ...accessHeaders(), origin: new URL(page.url()).origin },
      maxRedirects: 0,
      timeout: 15000,
    });
  } catch {
    throw new Error(`POST ${form.path} failed at the HTTP transport.`);
  }
}

async function mailGet(request, path, timeout) {
  try {
    const response = await request.get(path, { headers: accessHeaders(), timeout, maxRedirects: 0 });
    try {
      expect(response.status(), 'Staging Mailpit request').toBe(200);
      return await response.json();
    } finally {
      await response.dispose();
    }
  } catch {
    throw new Error('Could not retrieve the simulation message from staging Mailpit.');
  }
}

export async function newestMail(request, address, since, { subject, includes } = {}) {
  const deadline = Date.now() + 60_000;
  const query = new URLSearchParams({ query: `to:${address}`, limit: '100' });
  const remaining = () => Math.min(10_000, Math.max(1000, deadline - Date.now()));
  while (deadline - Date.now() > 1000) {
    const { messages } = await mailGet(request, `/__mailpit/api/v1/search?${query}`, remaining());
    for (const item of messages ?? []) {
      if (Date.parse(item.Created) < since || (subject && item.Subject !== subject)
          || !item.To?.some(to => to.Address.toLowerCase() === address.toLowerCase())) continue;
      const message = await mailGet(request, `/__mailpit/api/v1/message/${encodeURIComponent(item.ID)}`, remaining());
      if (!includes || message.Text?.includes(includes)) return message;
    }
    await pause(Math.min(2500, Math.max(0, deadline - Date.now())));
  }
  throw new Error('No matching message for the simulation recipient within 60 seconds.');
}

async function verifyEmail(page, message, password) {
  const source = `${message.Text ?? ''}\n${message.HTML ?? ''}`.replaceAll('&amp;', '&');
  const origin = stagingOrigin('STAGING_URL');
  const link = (source.match(/https?:\/\/[^\s"'<>]+/g) ?? [])
    .filter(candidate => URL.canParse(candidate))
    .map(candidate => new URL(candidate))
    .find(url => url.origin === origin && /^\/(en|pl)\/verify-email$/.test(url.pathname)
      && /^[a-f0-9]+$/.test(url.searchParams.get('token')));
  if (!link) throw new Error('The email has no verification link on the staging origin.');
  try {
    const response = await page.goto(link.href, { waitUntil: 'domcontentloaded' });
    expect(response.status(), 'Email confirmation opens').toBe(200);
    await signInFields(formFor(page, '/verify-email'), { password }, origin);
  } catch {
    throw new Error('Could not confirm the simulation email.');
  }
}

export async function register(page, language, run, number) {
  const origin = stagingOrigin('STAGING_URL');
  const email = `sim-support-flow-${run}-${number}@${setting('STAGING_TEST_EMAIL_DOMAIN')}`;
  const password = `N7!a-${randomBytes(28).toString('base64url')}`;
  await visit(page, `/${language}/register`);
  const since = Date.now() - 2000;
  await signInFields(formFor(page, '/register'), {
    email, password, password_confirmation: password, terms: true, privacy: true,
  }, origin);
  await expect(page).toHaveURL(`/${language}/register/check-inbox`);
  await verifyEmail(page, await newestMail(page.request, email, since), password);
  await visit(page, `/${language}/login`);
  await signInFields(formFor(page, '/login'), { email, password }, origin);
  await expect(page).not.toHaveURL(/\/login(?:\?|$)/);
  return { email, password };
}

export async function staffSignIn(page, language, role) {
  const origin = stagingOrigin('STAGING_ADMIN_URL');
  const prefix = `STAGING_${role.toUpperCase()}`;
  const email = setting(`${prefix}_EMAIL`);
  const password = setting(`${prefix}_PASSWORD`);
  const secret = setting(`${prefix}_TOTP_SECRET`);
  await visit(page, `/${language}/login?next=%2Fadmin`);
  await signInFields(formFor(page, '/login'), { email, password }, origin);
  await expect(page).toHaveURL(/\/mfa\/challenge(?:\?|$)/);
  // Use a fresh counter because projects reuse the staging staff accounts.
  await pause(30_000 - Date.now() % 30_000 + 300);
  let code;
  try {
    code = new TOTP({ secret }).generate();
  } catch {
    throw new Error(`Invalid authenticator configuration for ${role}.`);
  }
  await signInFields(formFor(page, '/mfa/challenge'), { code }, origin);
  await expect(page).toHaveURL(/\/(?:en\/|pl\/)?admin\/?$/);
}

export async function playerId(page, language, player) {
  await visit(page, `/${language}/account/sudo`);
  const form = page.locator('main form[method=post]');
  await signInFields(form, { current_password: player.password }, stagingOrigin('STAGING_URL'));
  await visit(page, `/${language}/account/privacy/export`);
  const exported = await post(page, await captureForm(form));
  try {
    expect(exported.status(), 'The player can read their own account data').toBe(200);
    const { account } = await exported.json();
    expect(/^[a-f0-9-]{36}$/.test(account.id), 'Export supplies the player account ID').toBe(true);
    return account.id;
  } finally {
    await exported.dispose();
  }
}
