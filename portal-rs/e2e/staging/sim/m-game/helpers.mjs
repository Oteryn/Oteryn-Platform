import { randomBytes } from 'node:crypto';
import { isIP } from 'node:net';
import { expect, test as base } from '@playwright/test';

function stagingOrigin() {
  const url = URL.parse(process.env.STAGING_BASE_URL ?? '');
  if (!url || url.protocol !== 'https:' || url.username || url.password
    || url.pathname !== '/' || url.search || url.hash
    || !url.hostname.includes('.') || url.hostname.endsWith('.localhost') || isIP(url.hostname)) {
    throw new Error('Set STAGING_BASE_URL to the deployed public staging HTTPS origin.');
  }
  return url.origin;
}

function accessHeaders() {
  const id = process.env.STAGING_CF_ACCESS_CLIENT_ID;
  const secret = process.env.STAGING_CF_ACCESS_CLIENT_SECRET;
  if (Boolean(id) !== Boolean(secret)) throw new Error('Supply both staging Access variables together.');
  return id ? { 'cf-access-client-id': id, 'cf-access-client-secret': secret } : {};
}

export const test = base.extend({
  baseURL: async ({}, use) => {
    await use(stagingOrigin());
  },
  stagingReady: [async ({ request }, use) => {
    await expect.poll(async () => {
      try {
        const response = await staging(request, '/readyz');
        const status = response.status();
        await response.dispose();
        return status;
      } catch {
        return 0;
      }
    }, { timeout: 300_000, intervals: [2_000, 5_000, 10_000] }).toBe(200);
    await use();
  }, { auto: true, timeout: 310_000 }],
  screen: async ({ page, context, baseURL }, use) => {
    const headers = accessHeaders();
    if (Object.keys(headers).length) {
      const cdp = await context.newCDPSession(page);
      cdp.on('Fetch.requestPaused', async ({ requestId, request }) => {
        // CDP header overrides apply only to the current hop.
        const overrides = new URL(request.url).origin === baseURL
          ? Object.entries({ ...request.headers, ...headers }).map(([name, value]) => ({ name, value }))
          : undefined;
        await cdp.send('Fetch.continueRequest', { requestId, headers: overrides }).catch(() => {});
      });
      await cdp.send('Fetch.enable', { patterns: [{ urlPattern: `${baseURL}/*` }] });
    }
    await use(page);
  },
});

export { expect };

export function labels(lang) {
  return (pl, en) => lang === 'pl' ? pl : en;
}

export async function staging(request, path, options = {}) {
  const origin = stagingOrigin();
  const url = new URL(path, origin);
  if (url.origin !== origin) throw new Error('Staging API requests must stay on the staging origin.');
  try {
    return await request.fetch(url.href, {
      ...options,
      headers: accessHeaders(),
      maxRedirects: 0,
      timeout: 12_000,
    });
  } catch {
    throw new Error(`Staging ${options.method ?? 'GET'} request failed before an HTTP response.`);
  }
}

export function check(response, expected) {
  expect(response?.status(), response && new URL(response.url()).pathname).toBe(expected);
}

export async function verificationLink(request, address, since) {
  const query = new URLSearchParams({ query: `to:${address}` });
  let messageId;
  await expect.poll(async () => {
    const response = await staging(request, `/__mailpit/api/v1/search?${query}`);
    try {
      check(response, 200);
      const { messages } = await response.json();
      messageId = messages?.find(message => Date.parse(message.Created) >= since
        && /weryfik|potwierdź|verif/i.test(message.Subject)
        && message.To.some(to => to.Address.toLowerCase() === address.toLowerCase()))?.ID;
      return Boolean(messageId);
    } finally {
      await response.dispose();
    }
  }, { timeout: 60_000, intervals: [3_000] }).toBe(true);

  const detail = await staging(request, `/__mailpit/api/v1/message/${encodeURIComponent(messageId)}`);
  try {
    check(detail, 200);
    const message = await detail.json();
    const candidates = `${message.Text || ''}\n${message.HTML || ''}`.match(/https?:\/\/[^\s<>"']+/g) ?? [];
    for (const candidate of candidates) {
      const url = URL.parse(candidate.replaceAll('&amp;', '&'));
      if (url?.origin === stagingOrigin() && /^(?:\/(?:en|pl))?\/verify-email$/.test(url.pathname)) {
        return `${url.pathname}${url.search}`;
      }
    }
    throw new Error('The expected staging verification link was missing from the message.');
  } finally {
    await detail.dispose();
  }
}

export async function register(page, lang) {
  const domain = process.env.STAGING_SIGNUP_EMAIL_DOMAIN;
  if (!domain || !/^[a-z0-9-]+(?:\.[a-z0-9-]+)+$/i.test(domain)) {
    throw new Error('Set STAGING_SIGNUP_EMAIL_DOMAIN to a domain accepted by the staging mail sink.');
  }
  const email = `sim-m-game-${randomBytes(8).toString('hex')}@${domain}`;
  const password = `aA2!${randomBytes(18).toString('hex')}`;
  const form = page.locator('main form');
  await form.locator('[name=email]').fill(email);
  await form.locator('[name=password]').fill(password);
  await form.locator('[name=password_confirmation]').fill(password);
  await form.locator('[name=terms]').check();
  await form.locator('[name=privacy]').check();
  const since = Date.now() - 2_000;
  const [response] = await Promise.all([
    page.waitForResponse(reply => reply.request().method() === 'POST'
      && new URL(reply.url()).pathname === `/${lang}/register`, { timeout: 25_000 }),
    form.locator('button[type=submit]').click(),
  ]);
  return { email, password, since, response };
}

export async function signIn(page, lang, { email, password }) {
  await page.goto(`/${lang}/login`);
  const form = page.locator('main form').filter({ has: page.locator('input[name=password]') });
  await form.locator('[name=email]').fill(email);
  await form.locator('[name=password]').fill(password);
  await form.locator('button[type=submit]').click();
}
