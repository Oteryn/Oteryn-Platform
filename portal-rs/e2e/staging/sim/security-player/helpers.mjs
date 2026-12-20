import { test as base, expect, request } from '@playwright/test';
import { randomBytes } from 'node:crypto';
import { Secret, TOTP, URI } from 'otpauth';
import { setTimeout as delay } from 'node:timers/promises';

export { expect };
const stagingUrl = process.env.STAGING_BASE_URL;
export const origin = stagingUrl ? validateOrigin(stagingUrl) : undefined;
const emailDomain = process.env.STAGING_TEST_EMAIL_DOMAIN;
const mailApi = '/__mailpit/api/v1';
const proxyServer = process.env.HTTPS_PROXY || process.env.https_proxy;
const proxy = proxyServer ? { server: proxyServer } : undefined;
const runId = randomBytes(6).toString('hex');
let accountNumber = 0;

function validateOrigin(value) {
  const url = URL.parse(value);
  if (!url || url.protocol !== 'https:' || url.username || url.password
    || url.pathname !== '/' || url.search || url.hash
    || !url.hostname.includes('.') || /^(?:127\.|0\.)|\.localhost$/.test(url.hostname)) {
    throw new Error('STAGING_BASE_URL must be a deployed HTTPS origin');
  }
  return url.origin;
}

function accessHeaders() {
  const id = process.env.STAGING_CF_ACCESS_CLIENT_ID;
  const secret = process.env.STAGING_CF_ACCESS_CLIENT_SECRET;
  if (Boolean(id) !== Boolean(secret)) throw new Error('Set both staging Access variables together');
  return id ? { 'CF-Access-Client-Id': id, 'CF-Access-Client-Secret': secret } : {};
}

export default function requireStaging() {
  if (!origin) throw new Error('Set STAGING_BASE_URL to the deployed staging origin');
  if (!emailDomain || !/^[a-z0-9-]+(?:\.[a-z0-9-]+)+$/i.test(emailDomain)) {
    throw new Error('Set STAGING_TEST_EMAIL_DOMAIN to the staging mail sink domain');
  }
  accessHeaders();
}

// Avoid API transport errors that could include a request header dump.
export async function http(client, path, options = {}) {
  const target = new URL(path, origin);
  if (target.origin !== origin) throw new Error('Staging request points to another origin');
  const headers = { ...options.headers, ...accessHeaders() };
  try {
    return await client.fetch(target.href, {
      timeout: 12_000, ...options, headers, maxRedirects: 0,
    });
  } catch {
    throw new Error(`Staging HTTP transport failed (${options.method ?? 'GET'})`);
  }
}

export const tr = (lang, pl, en) => lang === 'pl' ? pl : en;
export const newPassword = () => `Sim!${randomBytes(16).toString('hex')}`;
export const newEmail = () => `sim-security-player-${runId}-${++accountNumber}@${emailDomain}`;
export const mainForm = page => page.locator('main form');

export async function open(page, path, status = 200) {
  const target = new URL(path, origin);
  if (target.origin !== origin) throw new Error('Staging page points to another origin');
  const result = await page.goto(target.href, { waitUntil: 'domcontentloaded' })
    .catch(() => { throw new Error('Staging navigation failed'); });
  expect(result.status(), 'Staging page status').toBe(status);
}

export async function submit(form, fields = {}, timeout = 30_000, alternateResponse = () => false) {
  for (const [name, value] of Object.entries(fields)) {
    const input = form.locator(`[name="${name}"]`);
    if (typeof value === 'boolean') await input.setChecked(value);
    else if (await input.evaluate(element => element.tagName === 'SELECT')) await input.selectOption(value);
    else await input.fill(value);
  }
  const page = form.page();
  const action = new URL(await form.getAttribute('action') || page.url(), page.url());
  if (action.origin !== origin) throw new Error('Staging form points to another origin');
  const [response] = await Promise.all([
    page.waitForResponse(result => result.request().method() === 'POST'
      && (result.url() === action.href || alternateResponse(result)), { timeout }),
    form.locator('button[type=submit], button:not([type])').first().click(),
  ]);
  return response;
}

export async function postForm(form, fields = {}, path = null) {
  const page = form.page();
  const action = path || await form.getAttribute('action') || page.url();
  const defaults = await form.evaluate(element => Object.fromEntries(new FormData(element)));
  return http(page.request, action, {
    method: 'POST', headers: { origin }, form: { ...defaults, ...fields },
  });
}

export async function withSharedQuota(attempt) {
  for (let index = 0; index < 3; index++) {
    const response = await attempt();
    if (response.status() !== 429) return response;
    const seconds = Number(response.headers()['retry-after']) || 60;
    if (index === 2 || seconds > 65) break;
    await delay((seconds + 1) * 1000);
  }
  throw new Error('Staging shared rate limit persisted after waiting');
}

export async function login(page, lang, account) {
  const response = await withSharedQuota(async () => {
    await open(page, `/${lang}/login`);
    return submit(mainForm(page), account);
  });
  expect(response.status()).toBe(302);
}

export async function authenticated(page, lang) {
  await open(page, `/${lang}/account/privacy`);
  await expect(page.getByRole('heading', { name: tr(lang, 'Prywatność i język', 'Privacy and language') })).toBeVisible();
}

export async function signedOut(page, lang) {
  await open(page, `/${lang}/account/privacy`);
  await expect(page).toHaveURL(`${origin}/${lang}/login`);
  await expect(page.locator('main h1')).toHaveText(tr(lang, 'Zaloguj się', 'Sign in'));
}

export async function sudo(page, lang, password) {
  await open(page, `/${lang}/account/sudo`);
  const response = await submit(mainForm(page), { current_password: password });
  expect(response.status()).toBe(302);
  expect(response.headers().location).toBe(`/${lang}/account/security`);
}

export async function mail(client, address, since, subject, match) {
  const query = new URLSearchParams({ query: `to:${address}`, limit: '100' });
  const deadline = Date.now() + 60_000;
  do {
    const response = await http(client, `${mailApi}/search?${query}`, { timeout: Math.min(12_000, Math.max(1, deadline - Date.now())) });
    expect(response.status(), 'Mailpit message listing').toBe(200);
    const { messages } = await response.json();
    await response.dispose();
    const matching = messages
      .filter(message => message.To.some(to => to.Address.toLowerCase() === address.toLowerCase())
        && Date.parse(message.Created) >= since && (!subject || message.Subject === subject))
      .sort((left, right) => Date.parse(right.Created) - Date.parse(left.Created))
      .slice(0, 100);
    for (const message of matching) {
      const remaining = deadline - Date.now();
      if (remaining <= 0) break;
      const detail = await http(client, `${mailApi}/message/${encodeURIComponent(message.ID)}`,
        { timeout: Math.min(12_000, remaining) });
      expect(detail.status(), 'Mailpit message detail').toBe(200);
      const { Text, HTML } = await detail.json();
      await detail.dispose();
      const found = `${Text ?? ''}\n${HTML ?? ''}`.match(match);
      if (found) return found[0];
    }
    await delay(Math.min(2000, Math.max(0, deadline - Date.now())));
  } while (Date.now() < deadline);
  throw new Error('Expected message to the test-owned address did not arrive within 60 seconds');
}

export function mailPath(link) {
  const url = new URL(link);
  expect(url.origin === origin, 'mail link uses the configured staging origin').toBe(true);
  return url.href;
}

export async function submitRegistration(page, lang, fields) {
  return withSharedQuota(async () => {
    await open(page, `/${lang}/register`);
    await expect(page.locator('html')).toHaveAttribute('lang', lang);
    return submit(mainForm(page), { ...fields, terms: true, privacy: true }, 90_000, response => {
      const url = new URL(response.url());
      return response.status() === 429 && url.origin === origin
        && ['/register/abuse/challenge', `/${lang}/register/abuse/challenge`].includes(url.pathname);
    });
  });
}

export async function signup(page, lang) {
  const account = { email: newEmail(), password: newPassword() };
  const since = Date.now() - 2000;
  const sent = await submitRegistration(page, lang, { ...account, password_confirmation: account.password });
  expect(sent.status(), 'registration submit').toBe(303);
  await expect(page).toHaveURL(`${origin}/${lang}/register/check-inbox`);
  await expect(page.locator('main [role=status]')).toHaveText(tr(lang,
    'Sprawdź skrzynkę odbiorczą — wysłaliśmy wiadomość z dalszymi krokami.',
    'Check your inbox for an e-mail with the next steps.'));
  return { account, since };
}

export async function verifyPlayer(page, lang, { account, since }) {
  const link = await mail(page.request, account.email, since, null,
    /https:\/\/[^\s"'<>]+\/verify-email\?token=[a-f0-9]{64}/);
  await open(page, mailPath(link));
  await submit(mainForm(page));
  await expect(page.locator('main [role=status]')).toHaveText(tr(lang,
    'Twój adres e-mail został zweryfikowany.', 'Your e-mail has been verified.'));
  await login(page, lang, account);
  await authenticated(page, lang);
  return account;
}

export const totpCounter = () => Math.floor(Date.now() / 30_000);

export function totp(provisioning, counter = totpCounter()) {
  const timestamp = counter * 30_000;
  return provisioning.startsWith('otpauth:')
    ? URI.parse(provisioning).generate({ timestamp })
    : new TOTP({ secret: Secret.fromBase32(provisioning), digits: 6, period: 30 }).generate({ timestamp });
}

export const test = base.extend({
  staging: async ({ browser }, use, info) => {
    requireStaging();
    const headers = accessHeaders();
    const contextOptions = {
      baseURL: origin, proxy, serviceWorkers: 'block',
      acceptDownloads: false,
      locale: info.project.use.locale,
      viewport: info.project.use.viewport,
    };
    const api = await request.newContext({ baseURL: origin, proxy });
    const contexts = [];
    try {
      await expect.poll(async () => {
        try {
          const ready = await http(api, '/readyz');
          const status = ready.status();
          await ready.dispose();
          return status;
        } catch {
          return 0;
        }
      }, { timeout: 300_000, intervals: [2000, 5000, 10_000], message: 'staging /readyz' }).toBe(200);
      await use({
        api,
        openPage: async ({ userAgent } = {}) => {
          const context = await browser.newContext({ ...contextOptions, userAgent });
          contexts.push(context);
          const page = await context.newPage();
          await context.route('**/*', async route => {
            const request = route.request();
            if (new URL(request.url()).origin !== origin) {
              return request.isNavigationRequest() && request.frame() === page.mainFrame()
                ? route.abort() : route.continue();
            }
            if (Object.keys(headers).length === 0) return route.continue();
            // Keep Access headers off Chromium's outgoing redirect chain. Fetch
            // a single hop and deliver its original status and Location.
            const response = await route.fetch({
              headers: { ...await request.allHeaders(), ...headers },
              maxRedirects: 0, maxRetries: 0, timeout: 15_000,
            }).catch(() => null);
            if (!response) return route.abort();
            try {
              await route.fulfill({ response });
            } finally {
              await response.dispose();
            }
          });
          return page;
        },
      });
    } finally {
      await Promise.all(contexts.map(context => context.close()));
      await api.dispose();
    }
  },
  page: async ({ staging }, use) => {
    await use(await staging.openPage());
  },
  player: async ({ page }, use, info) => {
    const lang = info.project.metadata.locale;
    await use(await verifyPlayer(page, lang, await signup(page, lang)));
  },
});
