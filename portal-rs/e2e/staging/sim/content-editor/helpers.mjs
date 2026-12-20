import { chromium, expect, test as base } from '@playwright/test';
import { randomBytes, randomUUID } from 'node:crypto';
import { setTimeout as delay } from 'node:timers/promises';
import { TOTP } from 'otpauth';
import { staffLogin } from '../../../staff-login.mjs';

const mailbox = '/__mailpit/api/v1';
const sessionName = '__Host-oteryn_session';
const roleEnv = role => `OTERYN_SIM_${role.toUpperCase()}`;

function required(name) {
  const value = process.env[name];
  if (!value) throw new Error(`Set ${name} for the deployed staging suite.`);
  return value;
}

function origin(name) {
  try {
    const url = new URL(process.env[name]);
    if (url.protocol === 'https:' && url.href === `${url.origin}/`
        && url.hostname.includes('.') && !/^(?:127\.|0\.)/.test(url.hostname)
        && !url.hostname.endsWith('.localhost')) return url.origin;
  } catch {
    // Report the variable name without printing its value.
  }
  throw new Error(`Set ${name} to a deployed HTTPS staging origin.`);
}

export function staging() {
  return origin('OTERYN_SIM_STAGING_URL');
}

export function staffOrigin() {
  return process.env.OTERYN_SIM_STAFF_URL ? origin('OTERYN_SIM_STAFF_URL') : staging();
}

function accessHeaders() {
  const { STAGING_CF_ACCESS_CLIENT_ID: id, STAGING_CF_ACCESS_CLIENT_SECRET: secret } = process.env;
  if (!id && !secret) return {};
  return {
    'CF-Access-Client-Id': required('STAGING_CF_ACCESS_CLIENT_ID'),
    'CF-Access-Client-Secret': required('STAGING_CF_ACCESS_CLIENT_SECRET'),
  };
}

export function chromiumOptions() {
  return process.env.CHROMIUM_PATH ? { executablePath: process.env.CHROMIUM_PATH } : {};
}

function onStaging(url) {
  return [staging(), staffOrigin()].includes(url.origin);
}

export async function get(request, path, baseURL = staging()) {
  const url = new URL(path, baseURL);
  if (!onStaging(url)) throw new Error('Expected a staging request.');
  return request.get(url.href, {
    headers: accessHeaders(), maxRedirects: 0, timeout: 15_000,
  }).catch(() => {
    throw new Error('Staging GET failed before receiving a response.');
  });
}

async function routeStaging(context) {
  const headers = accessHeaders();
  await context.route('**/*', async route => {
    const request = route.request();
    if (!onStaging(new URL(request.url()))) {
      return request.isNavigationRequest() && !request.frame().parentFrame()
        ? route.abort() : route.continue();
    }
    // Use one-hop fetch so Access headers never propagate to redirect targets.
    try {
      const response = await route.fetch({
        headers: { ...request.headers(), ...headers }, maxRedirects: 0, timeout: 15_000,
      });
      try {
        const location = response.headers().location;
        if (response.status() >= 300 && response.status() < 400 && location
            && !onStaging(new URL(location, request.url()))) return await route.abort();
        await route.fulfill({ response });
      } finally {
        await response.dispose();
      }
    } catch {
      await route.abort();
    }
  });
}

export async function visit(page, path, status = 200, label = path) {
  const response = await page.goto(path, { waitUntil: 'domcontentloaded' }).catch(() => {
    throw new Error(`Could not open ${label} on staging.`);
  });
  expect(response?.status(), `GET ${label}`).toBe(status);
  return response;
}

export async function submitResponse(page, selector, fields = {}, button = 'button', timeout = 90_000) {
  const form = page.locator(selector).first();
  for (const [name, value] of Object.entries(fields)) {
    const input = form.locator(`[name="${name}"]`);
    if (typeof value === 'boolean') await input.setChecked(value);
    else await input.fill(value).catch(() => {
      throw new Error(`Could not fill the ${name} field.`);
    });
  }
  const [response] = await Promise.all([
    page.waitForResponse(response => response.request().isNavigationRequest()
      && response.request().method() === 'POST', { timeout }),
    form.locator(button).first().click(),
  ]).catch(() => {
    throw new Error('The staging form did not submit.');
  });
  await page.waitForLoadState('domcontentloaded').catch(() => {
    throw new Error('The staging form did not finish loading.');
  });
  return response;
}

export async function submit(...args) {
  return (await submitResponse(...args)).status();
}

export async function postInvalidNews(page, changes, button = 'button[value=save]') {
  // Invalid fields may be blocked by native form validation. Submit the rendered
  // form's fields, including its CSRF and revision, to check server validation.
  const form = page.locator('main form').first();
  const values = await form.evaluate((element, selector) => {
    return Object.fromEntries(new FormData(element, element.querySelector(selector)));
  }, button);
  const url = new URL(await form.getAttribute('action'), page.url());
  if (url.origin !== staffOrigin()) throw new Error('Expected a staging staff form.');
  const response = await page.request.post(url.href, {
    form: { ...values, ...changes },
    headers: { ...accessHeaders(), origin: url.origin },
    maxRedirects: 0,
  });
  try {
    return response.status();
  } finally {
    await response.dispose();
  }
}

async function readMail(request, address, matchesSubject, since) {
  const search = new URLSearchParams({ query: `to:${address}` });
  const deadline = Date.now() + 60_000;
  while (Date.now() < deadline) {
    const listing = await get(request, `${mailbox}/search?${search}`);
    if (listing.status() !== 200) {
      throw new Error(`Staging mailbox search returned HTTP ${listing.status()}.`);
    }
    const { messages } = await listing.json();
    await listing.dispose();
    const message = (messages ?? []).find(message =>
      Date.parse(message.Created) >= since && matchesSubject(message.Subject)
      && message.To.some(to => to.Address.toLowerCase() === address.toLowerCase()));
    if (message) {
      const detail = await get(request, `${mailbox}/message/${encodeURIComponent(message.ID)}`);
      if (detail.status() !== 200) {
        throw new Error(`Staging mail retrieval returned HTTP ${detail.status()}.`);
      }
      const { Text, HTML } = await detail.json();
      await detail.dispose();
      return `${Text ?? ''}\n${HTML ?? ''}`;
    }
    await delay(2_000);
  }
  throw new Error('Expected staging email did not arrive.');
}

async function openMailLink(page, body, pattern) {
  const match = body.replaceAll('&amp;', '&').match(pattern);
  if (!match) throw new Error('Expected a portal link in the staging email.');
  // Use the configured origin, including when staging mail uses an internal origin.
  await visit(page, new URL(match[1], staging()).href, 200, 'the link from staging mail');
  return match[1].split('/')[1];
}

const password = () => `Sim!${randomBytes(24).toString('base64url')}`;

export async function login(page, path, account) {
  await visit(page, path);
  expect(await submit(page, 'main form', {
    email: account.email, password: account.password,
  }), 'Sign-in response').toBe(302);
}

async function completeMfa(page, totp) {
  await expect(page).toHaveURL(/\/(?:en|pl)\/mfa\/challenge$/);
  const timestamp = Date.now();
  expect(await submit(page, 'main form[action$="/mfa/challenge"]', {
    code: totp.generate({ timestamp }),
  }), 'MFA response').toBe(302);
  return timestamp;
}

async function recoverStaff(page, role, email, totp) {
  const account = { email, password: password() };
  const since = Date.now() - 1_000;
  await visit(page, '/en/forgot-password');
  expect(await submit(page, 'main form', { email }), 'Password reset request').toBe(302);
  await expect(page.getByRole('status')).toHaveText(
    'If an account exists for that email, a password reset link has been sent.',
  );
  const body = await readMail(page.request, email, subject =>
    ['Reset your Oteryn password', 'Zresetuj hasło do Oteryn'].includes(subject), since);
  const locale = await openMailLink(page, body,
    /https?:\/\/[^\s"'<>/]+(\/(?:en|pl)\/reset-password\/[a-f0-9]+(?:\?[^\s"'<>)]*)?)/);
  expect(await submit(page, 'main form', {
    ...account, password_confirmation: account.password,
  }), 'Password reset response').toBe(302);
  await expect(page).toHaveURL(new RegExp(`/${locale}/login$`));

  if (role === 'editor') {
    await login(page, `/${locale}/login`, account);
    const timestamp = await completeMfa(page, totp);
    await expect(page).toHaveURL(new RegExp(`/${locale}/$`));
    if (staffOrigin() !== staging()) {
      // Each accepted TOTP time step is consumed by the account.
      await delay(Math.max(0, totp.period * 1000 - timestamp % (totp.period * 1000)
        + 500 - (Date.now() - timestamp)));
    }
  }
  if (role === 'support' || staffOrigin() !== staging()) {
    const target = role === 'editor' ? '/admin/news/create' : '/admin';
    await login(page, new URL(staffLogin('GET', target), staffOrigin()).href, account);
    await completeMfa(page, totp);
    await expect(page).toHaveURL(new URL(target, staffOrigin()).href);
  }
}

export default async function setup() {
  const publicOrigin = staging();
  const cmsOrigin = staffOrigin();
  const actors = ['editor', 'support'].map(role => ({
    role,
    email: required(`${roleEnv(role)}_EMAIL`),
    totp: new TOTP({ secret: required(`${roleEnv(role)}_TOTP_SECRET`) }),
  }));
  required('OTERYN_SIM_PLAYER_EMAIL_DOMAIN');
  const browser = await chromium.launch(chromiumOptions());
  try {
    for (const { role, email, totp } of actors) {
      const context = await browser.newContext({
        baseURL: publicOrigin, locale: 'en-US', serviceWorkers: 'block',
      });
      try {
        await routeStaging(context);
        if (role === 'editor') {
          const ready = await get(context.request, '/readyz');
          expect(ready.status(), 'Staging readiness').toBe(200);
          const admin = await get(context.request, '/admin/news/create', cmsOrigin);
          expect(admin.status(), 'Staging staff sign-in redirect').toBe(303);
          if (cmsOrigin !== publicOrigin) {
            const publicAdmin = await get(context.request, '/admin/news/create', publicOrigin);
            expect(publicAdmin.status(), 'Public host hides staff routes').toBe(404);
          }
        }
        await recoverStaff(await context.newPage(), role, email, totp);
        const cookies = (await context.cookies([publicOrigin, cmsOrigin]))
          .filter(cookie => cookie.name === sessionName);
        for (const url of role === 'editor' ? [publicOrigin, cmsOrigin] : [cmsOrigin]) {
          expect(cookies.some(cookie => cookie.domain === new URL(url).hostname),
            `Staging ${role} session established`).toBe(true);
        }
        // Share only the portal session with Playwright workers, in memory.
        process.env[`${roleEnv(role)}_SESSION`] = JSON.stringify({ cookies, origins: [] });
      } finally {
        await context.close();
      }
    }
  } finally {
    await browser.close();
  }
}

export const test = base.extend({
  context: async ({ context }, use) => {
    await routeStaging(context);
    await use(context);
  },
  staffPage: async ({ browser, locale, viewport, isMobile, hasTouch }, use) => {
    await use(async role => {
      const context = await browser.newContext({
        locale, viewport, isMobile, hasTouch,
        baseURL: staffOrigin(),
        storageState: JSON.parse(required(`${roleEnv(role)}_SESSION`)),
        serviceWorkers: 'block',
      });
      await routeStaging(context);
      return { context, page: await context.newPage() };
    });
  },
});

export const unique = () => randomUUID().replaceAll('-', '').slice(0, 16);

export function playerAccount() {
  const domain = required('OTERYN_SIM_PLAYER_EMAIL_DOMAIN');
  return { email: `sim-content-editor-${unique()}@${domain}`, password: password() };
}

export async function verifyPlayer(page, account, since) {
  const body = await readMail(page.request, account.email, () => true, since);
  const locale = await openMailLink(page, body,
    /https?:\/\/[^\s"'<>/]+(\/(?:en|pl)\/verify-email\?token=[a-f0-9]{64})/);
  expect(await submit(page, 'main form', { password: account.password }), 'Email verification confirmation').toBe(200);
  await expect(page.getByRole('status')).toHaveText({
    en: 'Your e-mail has been verified.',
    pl: 'Twój adres e-mail został zweryfikowany.',
  }[locale]);
}

export { expect, staffLogin };
