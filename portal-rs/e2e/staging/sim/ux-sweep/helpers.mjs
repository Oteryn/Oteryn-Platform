import { randomBytes } from 'node:crypto';
import { readdirSync, readFileSync } from 'node:fs';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { expect, request } from '@playwright/test';
import { Secret, TOTP } from 'otpauth';

function required(name) {
  const value = process.env[name];
  if (!value) throw new Error(`Set ${name} for the deployed staging sweep`);
  return value;
}

function httpsOrigin(value, name) {
  const url = URL.parse(value);
  if (!url || url.protocol !== 'https:' || url.username || url.password || url.href !== url.origin + '/') {
    throw new Error(`${name} must be a deployed staging HTTPS origin`);
  }
  return url.origin;
}

export const stagingOrigin = () => httpsOrigin(required('OTERYN_STAGING_URL'), 'OTERYN_STAGING_URL');
export const staffOrigin = () => process.env.OTERYN_STAGING_ADMIN_URL
  ? httpsOrigin(process.env.OTERYN_STAGING_ADMIN_URL, 'OTERYN_STAGING_ADMIN_URL')
  : stagingOrigin();

const sensitive = new Set();
function registerSensitive(...values) {
  for (const value of values) {
    if (value) sensitive.add(value);
  }
}

function accessHeaders(origin) {
  const prefix = origin !== stagingOrigin() && origin === staffOrigin() ? 'STAGING_ADMIN_CF' : 'STAGING_CF';
  const id = process.env[prefix + '_ACCESS_CLIENT_ID'];
  const secret = process.env[prefix + '_ACCESS_CLIENT_SECRET'];
  if (!id && !secret) return {};
  if (!id || !secret) throw new Error(`Provide both ${prefix} Access variables`);
  registerSensitive(id, secret);
  return { 'CF-Access-Client-Id': id, 'CF-Access-Client-Secret': secret };
}

export function redact(value) {
  let result = String(value);
  for (const secret of sensitive) {
    result = result.replaceAll(secret, '[redacted]').replaceAll(encodeURIComponent(secret), '[redacted]');
  }
  return result.replace(/[\w.+-]+(?:@|%40)[\w.-]+\.[a-z]{2,}/gi, '[email]')
    .replace(/\b[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\b/gi, '[id]')
    .replace(/\b[0-9a-f]{32,}\b/gi, '[token]');
}

export const credentialsPath = path => /\/(?:mfa|verify-email|reset-password|logout|sign-out)(?:\/|$)/.test(path);

export function routeKey(value) {
  const url = new URL(value, stagingOrigin());
  const path = url.pathname.replace(/(\/(?:verify-email|reset-password)\/).+/, '$1[redacted]');
  return redact(path);
}

export function languageOf(value) {
  const { pathname } = new URL(value, stagingOrigin());
  return /^\/(?:language\/)?(pl|en)(?:\/|$)/.exec(pathname)?.[1]
    || /^\/static\/thais\/shop-(pl|en)\.html$/.exec(pathname)?.[1];
}

const proxyURL = process.env.HTTPS_PROXY || process.env.https_proxy;
const origins = new WeakMap();
const redirects = new WeakMap();

export async function apiContext() {
  return request.newContext({ ...(proxyURL && { proxy: { server: proxyURL } }) });
}

function scopedURL(target, origin) {
  const url = new URL(target, origin);
  if (url.origin !== origin || url.username || url.password) throw new Error('Request outside staging origin');
  return url;
}

export async function get(api, target, timeout = 15_000) {
  const url = new URL(target, stagingOrigin());
  if (![stagingOrigin(), staffOrigin()].includes(url.origin)) throw new Error('Request outside staging origins');
  return api.get(url.href, { headers: accessHeaders(url.origin), maxRedirects: 0, timeout });
}

export async function protect(context, origin) {
  origins.set(context, origin);
  const access = accessHeaders(origin);
  await context.route('**/*', async route => {
    const req = route.request();
    const url = new URL(req.url());
    if (url.origin !== origin) {
      return req.isNavigationRequest() && req.frame().parentFrame() === null
        ? route.abort() : route.continue();
    }
    if (!req.isNavigationRequest() && !Object.keys(access).length) return route.continue();
    try {
      // Send access headers on this hop only. Document redirects are followed
      // by the navigation helper after it checks the destination.
      const response = await route.fetch({
        headers: { ...await req.allHeaders(), ...access }, maxRedirects: 0, timeout: 20_000,
      });
      try {
        const headers = response.headers();
        if (req.isNavigationRequest() && response.status() >= 300 && response.status() < 400 && headers.location) {
          redirects.set(req, { status: response.status(), location: headers.location });
          for (const name of ['location', 'content-length', 'content-encoding', 'transfer-encoding']) {
            delete headers[name];
          }
          await route.fulfill({ status: 200, headers, body: '' });
        } else {
          await route.fulfill({ response });
        }
      } finally {
        await response.dispose();
      }
    } catch {
      await route.abort();
    }
  });
  return context;
}

async function resolve(page, response, origin) {
  const chain = [];
  for (let request = response?.request().redirectedFrom(); request; request = request.redirectedFrom()) {
    const previous = await request.response();
    if (previous) chain.unshift({ status: previous.status() });
  }
  while (response && redirects.has(response.request())) {
    const { status, location } = redirects.get(response.request());
    const url = scopedURL(new URL(location, response.url()), origin);
    if (chain.length >= 8 || ([307, 308].includes(status) && response.request().method() !== 'GET')) {
      throw new Error('Unexpected staging redirect chain');
    }
    chain.push({ status, to: routeKey(url) });
    response = await page.goto(url.href, { timeout: 25_000 });
  }
  scopedURL(page.url(), origin);
  return { response, chain, status: chain[0]?.status ?? response?.status() };
}

export async function open(page, target, origin = origins.get(page.context())) {
  const url = scopedURL(target, origin);
  for (let attempt = 0; ; attempt++) {
    const result = await resolve(page, await page.goto(url.href, { timeout: 25_000 }), origin);
    if (result.response?.status() !== 429 || attempt === 2) return result;
    const seconds = Number(result.response.headers()['retry-after']);
    await delay(Math.min(60, Math.max(10, seconds || 30)) * 1_000);
  }
}

export async function follow(page, action, origin = origins.get(page.context())) {
  const [response] = await Promise.all([
    page.waitForNavigation({ timeout: 45_000 }), action(),
  ]);
  return resolve(page, response, origin);
}

export async function submit(page, selector, fields = {}, { doubleClick = false } = {}) {
  const form = page.locator(selector);
  const action = await form.getAttribute('action');
  const origin = origins.get(page.context());
  scopedURL(new URL(action || page.url(), page.url()), origin);
  for (const [name, value] of Object.entries(fields)) {
    const field = form.locator(`[name="${name}"]`);
    if (typeof value === 'boolean') await field.setChecked(value);
    else if (await field.evaluate(element => element.tagName === 'SELECT')) await field.selectOption(value);
    else await field.fill(value);
  }
  const button = form.locator('button:not([type]), button[type=submit], input[type=submit]').first();
  return follow(page, () => doubleClick ? button.dblclick() : button.click(), origin);
}

function mailBase(origin) {
  const path = required('OTERYN_STAGING_MAIL_API_PATH');
  if (!path.startsWith('/') || !path.endsWith('/')) throw new Error('Set the staging mail API path with leading and trailing slashes');
  return scopedURL(path, origin);
}

export function playerCredentials() {
  const domain = required('OTERYN_STAGING_PLAYER_EMAIL_DOMAIN');
  if (!/^[a-z0-9.-]+\.[a-z]{2,}$/i.test(domain)) throw new Error('Invalid staging player email domain');
  const email = `sim-ux-sweep-${randomBytes(10).toString('hex')}@${domain}`;
  const password = 'Zq9!' + randomBytes(18).toString('base64url');
  registerSensitive(email, password);
  return { email, password };
}

export function staffCredentials() {
  const email = required('OTERYN_STAGING_ADMIN_EMAIL');
  const password = required('OTERYN_STAGING_ADMIN_PASSWORD');
  const seed = required('OTERYN_STAGING_ADMIN_TOTP_SECRET');
  registerSensitive(email, password, seed);
  const otp = new TOTP({ secret: Secret.fromBase32(seed) });
  return { email, password, code: () => otp.generate() };
}

export async function characterFields(page) {
  if (!(await page.locator('[name=character_name]').isVisible())) return {};
  const fields = {};
  for (const name of ['world', 'sex', 'vocation']) {
    fields[name] = await page.locator(`select[name=${name}] option[value]:not([value=""])`).first().getAttribute('value');
  }
  return fields;
}

export function safeError(error) {
  return redact(String(error.message || error).replace(/\x1b\[[\d;]*m/g, '').split('\n')[0].slice(0, 300));
}

class SweepError extends Error {}
export const projects = ['pl', 'en'].flatMap(lang => [1440, 390].map(width => ({
  name: `${lang}-${width}`, lang, viewport: { width, height: width === 390 ? 844 : 900 },
})));
const portal = fileURLToPath(new URL('../../../../', import.meta.url));
const localeFiles = readdirSync(portal + 'crates', { recursive: true })
  .map(name => 'crates/' + name)
  .concat(readdirSync(portal + 'templates', { recursive: true }).map(name => 'templates/' + name))
  .filter(name => /(?:^|[/_.])(?:en|pl)\.ftl$/.test(name));

const normalized = text => text.normalize('NFC').replace(/\s+/gu, ' ').trim();
const catalogs = new Map(localeFiles.map(file => [file, new Map(
  readFileSync(portal + file, 'utf8').split('\n').flatMap((line, index) => {
    const parts = /^([\w-]+)\s*=\s*(.+)$/.exec(line);
    return parts ? [[parts[1], { value: normalized(parts[2]), source: `portal-rs/${file}:${index + 1}` }]] : [];
  }),
)]));
const catalogValues = { en: new Set(), pl: new Set() };
const catalogKeys = new Map();
const counterparts = { en: new Map(), pl: new Map() };
for (const [file, entries] of catalogs) {
  const lang = /([a-z]{2})\.ftl$/.exec(file)[1];
  const other = lang === 'pl' ? 'en' : 'pl';
  const translated = catalogs.get(file.replace(new RegExp(`${lang}\\.ftl$`), other + '.ftl'));
  for (const [id, entry] of entries) {
    catalogKeys.set(id, entry.source);
    catalogValues[lang].add(entry.value);
    const target = translated?.get(id);
    if (target && target.value !== entry.value && !/[{}]/.test(entry.value) &&
        (/\s/u.test(entry.value) || /[ąćęłńóśźż]/i.test(entry.value) || /^[\p{L}]{5,}$/u.test(entry.value))) {
      counterparts[other].set(entry.value, { ...entry, target, id });
    }
  }
}

export function localeText(file, lang, id) {
  const item = catalogs.get(file.replace('{lang}', lang))?.get(id);
  if (!item) throw new SweepError(`Missing locale entry ${file} ${id}`);
  return item.value;
}

export function localization(segments, lang) {
  const findings = [];
  for (const text of new Set(segments.map(normalized))) {
    if (text.includes('-') && catalogKeys.has(text) && !catalogValues[lang].has(text)) {
      findings.push({ check: 'locale key', detail: text, source: catalogKeys.get(text) });
    }
    const foreign = counterparts[lang].get(text);
    if (foreign && !catalogValues[lang].has(text)) {
      findings.push({
        check: 'mixed language',
        detail: `${text} → ${foreign.target.value}`,
        source: foreign.target.source,
      });
    }
  }
  return findings;
}

async function newestMail(api, { email, since, subject, origin }) {
  const deadline = Date.now() + 60_000;
  do {
    const remaining = () => Math.min(15_000, Math.max(1, deadline - Date.now()));
    const response = await get(api, new URL('messages?limit=100', mailBase(origin)), remaining());
    const status = response.status();
    if (status !== 200) {
      await response.dispose();
      if ([404, 405].includes(status)) throw new SweepError(`Mailpit list returned HTTP ${status}`);
      if ([429, 502, 503, 504].includes(status)) {
        await delay(Math.min(2_000, Math.max(0, deadline - Date.now())));
        continue;
      }
      throw new SweepError(`Mailpit list returned HTTP ${status}`);
    }
    const { messages } = await response.json();
    await response.dispose();
    const entry = messages.sort((a, b) => Date.parse(b.Created) - Date.parse(a.Created))
      .slice(0, 100).find(message => message.To?.some(recipient =>
      recipient.Address.toLowerCase() === email.toLowerCase()) &&
      Date.parse(message.Created) >= since - 2_000 && subject.includes(message.Subject));
    if (entry) {
      const detail = await get(api, new URL('message/' + encodeURIComponent(entry.ID), mailBase(origin)), remaining());
      if (!detail.ok()) {
        const code = detail.status();
        await detail.dispose();
        if ([404, 429, 502, 503, 504].includes(code)) {
          await delay(Math.min(2_000, Math.max(0, deadline - Date.now())));
          continue;
        }
        throw new SweepError(`Newest addressed Mailpit message returned HTTP ${code}`);
      }
      try { return await detail.json(); } finally { await detail.dispose(); }
    }
    await delay(Math.min(2_000, Math.max(0, deadline - Date.now())));
  } while (Date.now() < deadline);
  throw new SweepError('No matching message arrived within 60 seconds');
}

export async function mailLink(api, { route, ...filters }) {
  const message = await newestMail(api, filters);
  for (const match of `${message.Text || ''}\n${message.HTML || ''}`.matchAll(/https?:\/\/[^\s<>'"]+/g)) {
    let url;
    try { url = new URL(match[0].replaceAll('&amp;', '&')); } catch { continue; }
    if (url.origin === filters.origin && route.test(url.pathname + url.search)) {
      registerSensitive(url.searchParams.get('token'));
      return new URL(url.pathname + url.search, filters.origin);
    }
  }
  throw new SweepError('Newest addressed Mailpit message has no expected staging link');
}

export async function expectPath(page, path, reason) {
  await expect.poll(() => new URL(page.url()).pathname === path, { message: reason }).toBe(true);
}

export async function visibleText(locator, text, reason) {
  await expect.poll(async () => {
    try {
      const content = await locator.filter({ visible: true }).allTextContents();
      return content.some(value => normalized(value).includes(normalized(text)));
    } catch (error) {
      if (!/Execution context was destroyed/.test(error.message)) throw error;
      return false;
    }
  }, { message: reason }).toBe(true);
}
