import { createHash, randomUUID } from 'node:crypto';
import { spawnSync } from 'node:child_process';
import { expect } from '../fixtures.mjs';
import { login, password, pool } from '../helpers.mjs';
import { query } from '../staff-rbac-helpers.mjs';

export const sessionCookie = '__Host-oteryn_session';
export const deviceCookie = '__Host-oteryn_mfa_device';
export const emailAddress = () => `auth-${randomUUID()}@example.invalid`;
export const hash = value => createHash('sha256').update(value).digest();

export async function seedEntity(entity, input) {
  await pool().end();
  if ((process.env.PORTAL_E2E_ORIGIN || 'https://localhost:18443') !== 'https://localhost:18443') {
    throw new Error('Auth qualification requires the loopback HTTPS browser launcher');
  }
  const binary = process.env.PORTAL_E2E_BINARY;
  if (!binary || process.env.OTERYN_ENV !== 'testing' ||
      !process.env.OTERYN_DATABASE_URL ||
      process.env.OTERYN_DATABASE_URL !== process.env.PORTAL_E2E_DATABASE_URL) {
    throw new Error('Use the same portal binary and disposable testing database as the browser launcher');
  }
  const seeded = spawnSync(binary, ['seed', entity, JSON.stringify(input)], {
    encoding: 'utf8',
  });
  expect(seeded.status, `seed CLI completed ${entity}`).toBe(0);
  return JSON.parse(seeded.stdout);
}

export async function seedAccount(locale) {
  const account = { email: emailAddress(), password: password(), locale };
  const seeded = await seedEntity('account', account);
  return { ...account, id: seeded.accountId };
}

export function currentSessionCookie(cookies) {
  const order = entry => entry.name.slice(entry.name.lastIndexOf('_') + 1);
  const latest = kind => cookies
    .filter(entry => entry.name.startsWith(`${sessionCookie}_${kind}_`))
    .reduce((winner, entry) => !winner || order(entry) > order(winner) ? entry : winner, undefined);
  const auth = latest('auth');
  const logout = latest('logout');
  if (auth && (!logout || order(auth) > order(logout))) return auth;
  return latest('guest') ?? cookies.find(entry => entry.name === sessionCookie);
}

export async function cookie(context, name = sessionCookie) {
  const cookies = await context.cookies();
  const result = name === sessionCookie ? currentSessionCookie(cookies) : cookies.find(entry => entry.name === name);
  expect(Boolean(result), `${name} exists`).toBe(true);
  expect({ secure: result.secure, httpOnly: result.httpOnly, sameSite: result.sameSite,
    path: result.path, domain: result.domain }).toEqual({
    secure: true, httpOnly: true, sameSite: 'Lax', path: '/', domain: 'localhost',
  });
  return result.value;
}

export async function expectSession(value, account) {
  const [row] = await query('SELECT account_id FROM web_sessions WHERE id_hash=$1', [hash(value)]);
  expect(row?.account_id).toBe(account);
}

export async function otherBrowser(browser, info) {
  return browser.newContext({
    baseURL: info.project.use.baseURL,
    viewport: info.project.use.viewport,
    locale: info.project.use.locale,
    ignoreHTTPSErrors: true,
  });
}

export async function expectPasswordRedirect(page, lang, account, destination) {
  const path = `/${lang}/login`;
  let response;
  const capture = reply => {
    if (reply.request().isNavigationRequest() && reply.request().method() === 'POST'
        && new URL(reply.url()).pathname === path) response = reply;
  };
  page.on('response', capture);
  try {
    await login(page, lang, account);
    await expect.poll(() => Boolean(response), { message: `Browser submitted ${path}` }).toBe(true);
  } finally {
    page.off('response', capture);
  }
  const retry = response.headers()['retry-after'];
  expect(response.status(), `Password login to ${destination}${retry ? ` (Retry-After ${retry}s)` : ''}`).toBe(302);
  expect(response.headers().location, 'Password login redirect').toBe(destination);
  await expect.poll(async () => {
    const landing = await response.request().redirectedTo()?.response();
    return landing && { status: landing.status(), location: landing.headers().location };
  }, { message: `Browser followed the password login redirect to ${destination}` })
    .toEqual({ status: 200, location: undefined });
}

export async function postForm(page, selector, values, { headers = {}, action: override } = {}) {
  const form = page.locator(selector);
  const action = override || await form.getAttribute('action') || new URL(page.url()).pathname;
  const target = new URL(action, page.url());
  const fields = await form.evaluate(element => Object.fromEntries(new FormData(element)));
  return page.request.post(target.href, {
    form: { ...fields, ...values },
    headers: { origin: target.origin, ...headers },
    maxRedirects: 0,
  });
}
