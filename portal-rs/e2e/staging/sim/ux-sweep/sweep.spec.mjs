import { mkdir, writeFile } from 'node:fs/promises';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { expect, test } from '@playwright/test';
import {
  apiContext, characterFields, credentialsPath, expectPath, follow, get, languageOf,
  localeText, localization, mailLink, open, playerCredentials, projects, protect, redact,
  routeKey, safeError, staffCredentials, staffOrigin, stagingOrigin, submit, visibleText,
} from './helpers.mjs';

const layout = 'portal-rs/templates/layout.html';
const limits = { pages: 180, depth: 7, tabs: 32 };
const ui = 'crates/ui/i18n/{lang}.ftl';
const loginLocale = 'templates/account/login/{lang}.ftl';
const mfaLocale = 'templates/account/mfa/{lang}.ftl';
const searchLocale = 'crates/web/src/search/{lang}.ftl';
const routeInventory = JSON.parse(readFileSync(new URL('../../../route-expectations.json', import.meta.url), 'utf8'));
const knownCold = routeInventory.filter(row => row.method === 'GET' && row.status === 503).map(row =>
  new RegExp('^' + row.route.replace('{lang}', '(?:en|pl)').replace(/\{[^}]+\}/g, '[^/]+') + '$'));
const bazaar = /^\/(?:en|pl)\/bazaar$/;
const league = /^\/(?:en|pl)\/league$/;
const shopFallback = /^\/static\/thais\/shop-(?:en|pl)\.html$/;
const shopClosed = {
  en: 'The shop is currently closed. Purchases and coin top-ups are temporarily unavailable.',
  pl: 'Sklep jest obecnie zamknięty. Zakupy i doładowania są chwilowo niedostępne.',
};


test.beforeEach(async () => {
  const origin = stagingOrigin();
  const api = await apiContext();
  try {
    const response = await get(api, new URL('/readyz', origin));
    expect(response.status(), 'Staging readiness').toBe(200);
  } catch (error) {
    throw new Error(safeError(error));
  } finally {
    await api.dispose();
  }
});

async function screen(browser, project, origin) {
  return protect(await browser.newContext({
    baseURL: origin,
    locale: project.lang,
    viewport: project.viewport,
    hasTouch: project.viewport.width === 390,
    isMobile: project.viewport.width === 390,
    serviceWorkers: 'block',
    acceptDownloads: false,
  }), origin);
}

function requestDetails(page, origin) {
  const collected = [];
  const add = (kind, url, detail) => {
    const parsed = new URL(url || page.url(), origin);
    const path = (parsed.origin === origin ? '' : parsed.hostname + ' ') + routeKey(parsed);
    const statusMessage = /^Failed to load resource: the server responded with a status of \d{3}\b/.exec(detail);
    collected.push({ kind, path, detail: kind === 'HTTP' ? String(detail) : statusMessage?.[0] || 'Browser error' });
  };
  page.on('response', response => {
    if (response.status() >= 400) add('HTTP', response.url(), response.status());
  });
  page.on('requestfailed', request => add('request failed', request.url(), request.failure()?.errorText));
  page.on('pageerror', error => add('page error', page.url(), error.message));
  page.on('console', message => {
    if (message.type() === 'error') add('console error', message.location().url, message.text());
  });
  return {
    issues(path, status) {
      return [...new Map(collected.filter(issue =>
        !(issue.path === path && status >= 400 &&
          (issue.kind === 'HTTP' || issue.detail.startsWith(`Failed to load resource: the server responded with a status of ${status}`))) &&
        !(issue.kind === 'HTTP' && issue.detail === '429') &&
        !/^Failed to load resource: the server responded with a status of 429\b/.test(issue.detail),
      ).map(issue => [JSON.stringify(issue), issue])).values()].map(issue => ({
        check: issue.kind, detail: `${issue.path}: ${issue.detail}`,
        source: `${layout}:8`,
      }));
    },
  };
}

async function documentFacts(page) {
  return page.evaluate(() => {
    const rendered = element => Boolean(element.getClientRects().length) &&
      getComputedStyle(element).visibility === 'visible';
    const describe = element => element.localName + (element.id ? '#' + element.id : '') +
      (element.name ? '[name=' + element.name + ']' : '');
    const text = element => (element?.innerText || element?.textContent || '').trim();
    const controls = [...document.querySelectorAll('input:not([type=hidden]),select,textarea,button,[role=textbox],[role=combobox],[role=checkbox],[role=radio],[role=switch],[role=button]')];
    const unnamed = controls.filter(element => {
      const labelledBy = (element.getAttribute('aria-labelledby') || '').split(/\s+/)
        .some(id => text(document.getElementById(id)));
      const button = element.matches('button,[role=button]');
      const namedInput = element.matches('input[type=submit],input[type=reset]') ||
        (element.matches('input[type=button],input[type=image]') && (element.value || element.alt));
      return !labelledBy && !element.getAttribute('aria-label')?.trim() &&
        !element.getAttribute('title')?.trim() &&
        !Array.from(element.labels || []).some(label => text(label) || label.querySelector('img[alt]:not([alt=""])')) &&
        !(button && (text(element) || element.querySelector('img[alt]:not([alt=""])'))) && !namedInput;
    });
    const visibleStrings = [...document.querySelectorAll('body *')].filter(element =>
      !element.matches('script,style,template,svg,svg *') && rendered(element)).flatMap(element => [
      ...(element.matches('h1,h2,h3,h4,a,button,label,p,summary,th,dt,option') ? [text(element)] : []),
      ...Array.from(element.childNodes).filter(node => node.nodeType === Node.TEXT_NODE).map(node => node.textContent),
      ...['alt', 'title', 'placeholder', 'aria-label'].map(attr => element.getAttribute(attr)).filter(Boolean),
    ]);
    return {
      lang: document.documentElement.lang,
      title: document.title,
      width: document.documentElement.scrollWidth,
      viewport: document.documentElement.clientWidth,
      imagesWithoutAlt: [...document.images].filter(image => !image.hasAttribute('alt'))
        .map(image => image.getAttribute('src') || describe(image)),
      unnamed: unnamed.map(describe),
      visibleStrings: [...new Set([...visibleStrings, document.title.split(' · ')[0]])].filter(Boolean),
      body: document.body?.innerText || '',
      ids: [...document.querySelectorAll('[id],a[name]')].map(element => element.id || element.name),
      links: [...document.querySelectorAll('a[href],area[href]')].map(link => ({
        href: link.getAttribute('href'), target: link.href, download: link.hasAttribute('download'),
      })),
    };
  });
}

async function keyboardFocus(page) {
  const sampled = new Set();
  const missing = new Set();
  for (let i = 0; i < limits.tabs; i++) {
    await page.keyboard.press('Tab');
    const focus = await page.evaluate(async () => {
      // Scroll-to-focus and layout can complete after the keyboard event.
      await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
      const element = document.activeElement;
      if (!element || element === document.body) return null;
      const style = getComputedStyle(element);
      const label = element.id ? '#' + element.id : element.localName +
        (element.name ? '[name=' + element.name + ']' : '') + ' ' +
        (element.getAttribute('href') || '').split(/[?#]/)[0];
      const outline = style.outlineStyle !== 'none' && parseFloat(style.outlineWidth) > 0 &&
        !['transparent', 'rgba(0, 0, 0, 0)'].includes(style.outlineColor);
      const shadow = style.boxShadow !== 'none';
      const inViewport = () => {
        const rect = element.getBoundingClientRect();
        return rect.width > 0 && rect.height > 0 && rect.right > 0 && rect.bottom > 0 &&
          rect.left < innerWidth && rect.top < innerHeight;
      };
      if (!inViewport()) await new Promise(resolve => setTimeout(resolve, 320));
      const position = [...document.querySelectorAll('body *')].indexOf(element);
      return { label, visible: element.matches(':focus-visible') && (outline || shadow) &&
        inViewport(), position };
    });
    if (!focus) continue;
    if (sampled.has(focus.position)) break;
    sampled.add(focus.position);
    if (!focus.visible) missing.add(focus.label);
  }
  return { sampled: sampled.size, missing: [...missing].map(redact) };
}

function pathURL(value, origin) {
  const url = new URL(value, origin);
  const fragment = url.hash.slice(1);
  url.hash = '';
  return { url, fragment };
}

const stagingUnavailable = (path, status, facts, lang) => {
  if (status !== 503) return false;
  if (bazaar.test(path)) return facts.body.includes(localeText('templates/bazaar/{lang}.ftl', lang, 'authority-unavailable'));
  if (league.test(path)) return facts.visibleStrings.includes(localeText('crates/minigames/src/league/{lang}.ftl', lang, 'unavailable'));
  return knownCold.some(known => known.test(path)) && facts.visibleStrings.some(text =>
    lang === 'pl' ? /niedostępn|brak zatwierdzonych danych/i.test(text) : /unavailable|no qualified data/i.test(text));
};

async function crawl(context, origin, project, start, reportData, actor) {
  const queue = start.map(target => ({ url: new URL(target, origin), from: '(entry)', depth: 0 }));
  const visited = new Set(queue.map(item => item.url.href));
  const ids = new Map();
  const edges = [];
  for (const item of queue) {
    if (reportData.pages.length === limits.pages) break;
    if (item.depth > limits.depth) break;
    const path = routeKey(item.url);
    const row = { path, from: item.from, depth: item.depth, issues: [] };
    reportData.pages.push(row);
    const issue = (check, detail, source) => row.issues.push({ check, detail: redact(detail), source });
    if (item.download) {
      try {
        const response = await get(context.request, item.url);
        row.status = response.status();
        row.nonHtml = response.headers()['content-type'] || '(download)';
        await response.dispose();
        if (row.status !== 200) issue('HTTP', `Download link returned HTTP ${row.status}`, `${layout}:19`);
      } catch (error) {
        issue('download link', safeError(error), `${layout}:19`);
      }
      continue;
    }
    const page = await context.newPage();
    const network = requestDetails(page, origin);
    try {
      const { response, chain } = await open(page, item.url, origin);
      row.status = response?.status();
      row.final = routeKey(page.url());
      row.redirects = chain;
      if (row.status === 429) {
        row.blocked = 'Shared egress rate limit persisted after two retries';
        continue;
      }
      const final = new URL(page.url());
      const language = languageOf(item.url) || languageOf(final) || final.searchParams.get('lang') || project.lang;
      if (actor === 'anonymous' && /^\/(pl|en)\/support\/tickets\/create$/.test(item.url.pathname) &&
          (chain[0]?.status !== 303 || final.pathname !== `/${language}/login`)) {
        issue('redirect', `Expected HTTP 303 to /${language}/login, reached ${row.final}`,
          'portal-rs/crates/support/src/tickets/web.rs:438');
      }
      const contentType = response?.headers()['content-type'] || '';
      if (!contentType.includes('text/html')) {
        if (row.status !== 200) issue('HTTP', `Expected an available link; received HTTP ${row.status}`, `${layout}:19`);
        row.nonHtml = contentType || '(no content-type)';
        row.issues.push(...network.issues(row.final, row.status));
        continue;
      }
      const facts = await documentFacts(page);
      ids.set(item.url.href, new Set(facts.ids));
      ids.set(pathURL(final, origin).url.href, new Set(facts.ids));
      row.lang = facts.lang;
      row.available = !stagingUnavailable(final.pathname, row.status, facts, language);
      if (row.status === 200 && shopFallback.test(final.pathname)) {
        const shown = facts.visibleStrings.includes(shopClosed[language]);
        if (shown) row.available = false;
        else issue('store state', 'The storefront does not show its closed-state message', `portal-rs/static/thais/shop-${language}.html:38`);
      }
      if (row.status !== 200 && row.available) {
        issue('HTTP', `Expected HTTP 200 or an intended redirect; received HTTP ${row.status}`, `${layout}:19`);
      }
      if (facts.lang !== language) issue('html lang', `Expected ${language}; received ${facts.lang || '(empty)'}`, `${layout}:2`);
      if (!facts.title.trim()) issue('title', 'Document title is empty', `${layout}:7`);
      row.issues.push(...localization(facts.visibleStrings, language));
      if (project.viewport.width === 390 && (facts.width > 390 || facts.viewport > 390)) {
        issue('overflow', `${facts.width}px content in ${facts.viewport}px viewport`, `${layout}:5`);
      }
      for (const image of facts.imagesWithoutAlt) issue('image alt', image, `${layout}:19`);
      for (const field of facts.unnamed) issue('form label', field, `${layout}:19`);
      const focus = await keyboardFocus(page);
      row.focusSample = focus.sampled;
      if (!focus.sampled && facts.links.length) issue('keyboard focus', 'Tab did not reach an interactive target', `${layout}:19`);
      for (const target of focus.missing) issue('keyboard focus', target, `${layout}:19`);
      row.issues.push(...network.issues(row.final, row.status));
      row.external = 0;
      for (const link of facts.links) {
        if (link.target.startsWith('mailto:') || link.target.startsWith('tel:')) {
          if (!link.target.split(':')[1]) issue('external href', 'Empty address', `${layout}:19`);
          row.external++;
          continue;
        }
        if (/^(javascript|data|vbscript):/i.test(link.target.trim()) || !link.href?.trim()) {
          issue('link href', 'Anchor lacks a navigable href', `${layout}:19`);
          continue;
        }
        const { url, fragment } = pathURL(link.target, origin);
        if (url.origin !== origin) {
          if (!['http:', 'https:'].includes(url.protocol) || !url.hostname) {
            issue('external href', 'Anchor lacks a valid HTTP(S) destination', `${layout}:19`);
          }
          row.external++;
          continue;
        }
        if (fragment) edges.push({ row, url, fragment });
        if (languageOf(url) !== project.lang && /^\/(pl|en)\/$/.test(url.pathname) && !url.search) {
          // Each project explicitly exercises its counterpart home via the language links.
          reportData.otherLocale.add(routeKey(url));
          continue;
        }
        if (credentialsPath(url.pathname) || visited.has(url.href)) continue;
        if (actor === 'staff' && !/^\/(?:en\/|pl\/)?(?:admin|console)(?:\/|$)/.test(url.pathname)) continue;
        visited.add(url.href);
        queue.push({ url, from: path, depth: item.depth + 1, download: link.download });
      }
    } catch (error) {
      issue('navigation', safeError(error), `${layout}:19`);
    } finally {
      await page.close();
      await delay(150);
    }
  }
  for (const { row, url, fragment } of edges) {
    let anchor;
    try { anchor = decodeURIComponent(fragment); } catch { anchor = fragment; }
    if (!ids.has(url.href) || ids.get(url.href).has(anchor)) continue;
    if (!row.issues.some(issue => issue.check === 'fragment' && issue.detail === redact(`${routeKey(url)}#${anchor}`))) {
      row.issues.push({
        check: 'fragment', detail: redact(`${routeKey(url)}#${anchor}`),
        source: 'portal-rs/templates/components/thais-header.html:1',
      });

    }
  }
  reportData.pending = queue.slice(reportData.pages.length).map(item => routeKey(item.url));
}


async function save(info, project, actor, result) {
  const dir = join(info.config.outputDir, 'pages');
  await mkdir(dir, { recursive: true });
  await writeFile(join(dir, `${project}-${actor}.json`),
    JSON.stringify({ ...result, otherLocale: [...result.otherLocale] }, null, 2) + '\n');
}

function assertStatus(response, status, label) {
  expect(response?.status(), label).toBe(status);
}

const newReport = () => ({ pages: [], pending: [], otherLocale: new Set(), flow: [] });

function checkReport(result) {
  expect.soft(result.pages.filter(row => row.issues.length).map(row => row.path),
    'Pages with UX defects. See the per-page JSON report.').toEqual([]);
  expect.soft(result.pending, 'Crawl bound left reachable destinations pending').toEqual([]);
  expect.soft(result.pages.filter(row => row.blocked).map(row => row.path),
    'Destinations blocked by shared staging capacity').toEqual([]);
}

async function flow(result, label, run) {
  await test.step(label, async () => {
    try {
      await run();
      result.flow.push({ label, result: 'PASS' });
    } catch (error) {
      result.flow.push({ label, result: 'FAIL' });
      throw new Error(`${label}: ${safeError(error)}`);
    }
  });
}

test('anonymous navigation and public interaction', async ({ browser }, info) => {
  const project = info.project.metadata;
  const origin = stagingOrigin();
  const { lang } = project;
  const result = newReport();
  const context = await screen(browser, project, origin);
  const page = await context.newPage();
  try {
    await flow(result, 'Language link and browser history', async () => {
      const other = lang === 'pl' ? 'en' : 'pl';
      assertStatus((await open(page, `/${lang}/`)).response, 200, 'Home');
      const switcher = page.locator(`.foot-langs a[hreflang="${other}"]`);
      await follow(page, () => switcher.click(), origin);
      await expectPath(page, `/${other}/`, 'Language switch destination');
      await expect(page.locator('html')).toHaveAttribute('lang', other);
      await page.goBack({ waitUntil: 'load' });
      await expectPath(page, `/${lang}/`, 'Back returns to original language');
      await expect(page.locator('html')).toHaveAttribute('lang', lang);
    });
    await flow(result, 'World navigation opens and reaches the wiki', async () => {
      assertStatus((await open(page, `/${lang}/`)).response, 200, 'Home opens');
      const menu = page.locator('#portal-menu-toggle');
      if (project.viewport.width === 390) {
        await menu.tap();
        await expect(menu).toHaveAttribute('aria-expanded', 'true');
      }
      const world = page.locator('#portal-world-button');
      await world.focus();
      await page.keyboard.press('ArrowDown');
      await expect(world).toHaveAttribute('aria-expanded', 'true');
      const wiki = page.locator(`#portal-world-panel a[href="/${lang}/wiki"]`);
      await expect(wiki).toBeVisible();
      await follow(page, () => wiki.click(), origin);
      await expectPath(page, `/${lang}/wiki`, 'Wiki opens from navigation');
    });
    await flow(result, 'Public search success and invalid input', async () => {
      assertStatus((await open(page, `/${lang}/search`)).response, 200, 'Search form');
      await visibleText(page.locator('h1'), localeText(searchLocale, lang, 'title'), 'Search title');
      const valid = await submit(page, 'main form', { q: 'ux sweep no matching editorial item', kind: '' });
      assertStatus(valid.response, 200, 'Valid search');
      await visibleText(page.locator('main p'), localeText(searchLocale, lang, 'empty'), 'Empty search result');
      assertStatus(await page.reload(), 200, 'Refresh the search results');
      await expect(page.locator('[name=q]')).toHaveValue('ux sweep no matching editorial item');
      await visibleText(page.locator('main p'), localeText(searchLocale, lang, 'empty'), 'Results persist after refresh');
      const invalid = await submit(page, 'main form', { q: 'x' });
      assertStatus(invalid.response, 400, 'One-character search');
      await visibleText(page.locator('main h1'), localeText(ui, lang, 'error-400-title'), 'Localized validation title');
      await visibleText(page.locator('main p'), localeText(searchLocale, lang, 'invalid'), 'Localized validation explanation');
    });
    await flow(result, 'Anonymous account access is refused', async () => {
      const target = await open(page, '/account');
      expect(target.chain[0]?.status, 'Anonymous account redirects').toBe(303);
      assertStatus(target.response, 200, 'Sign-in page opens');
      await visibleText(page.locator('main h1'), localeText(ui, languageOf(page.url()) ?? lang, 'shell-login'), 'Localized sign-in title');
    });
    await crawl(context, origin, project, [`/${lang}/`], result, 'anonymous');
    checkReport(result);
  } finally {
    await save(info, project.name, 'anonymous', result);
    await context.close();
  }
});

const registerForm = 'main form[action$="/register"]';
const signInForm = 'main form[action$="/login"]';
const mfaChallenge = 'main form[action$="/mfa/challenge"]';
const verificationSubjects = ['Potwierdź adres e-mail', 'Verify your email address'];

async function signIn(page, lang, credentials) {
  assertStatus((await open(page, `/${lang}/login`)).response, 200, 'Login form');
  return submit(page, signInForm, credentials);
}

async function registerPlayer(page, lang, credentials, doubleClick = false) {
  assertStatus((await open(page, `/${lang}/register`)).response, 200, 'Registration form');
  const since = Date.now();
  const character = await characterFields(page);
  const submitted = await submit(page, registerForm, {
    ...character, ...credentials, password_confirmation: credentials.password, terms: true, privacy: true,
  }, { doubleClick });
  assertStatus(submitted.response, 200, 'Registration inbox page');
  expect(submitted.status, 'Registration redirects to inbox page').toBe(303);
  await expectPath(page, `/${lang}/register/check-inbox`, 'Open the check-inbox page');
  await visibleText(page.getByRole('status'), localeText(ui, lang, 'verify-inbox'), 'Inbox instructions');
  assertStatus(await page.reload(), 200, 'Refreshing the inbox page preserves the instructions');
  await visibleText(page.getByRole('status'), localeText(ui, lang, 'verify-inbox'), 'Inbox instructions after refresh');
  return since;
}

async function verifyPlayer(page, api, origin, lang, credentials, since) {
  const link = await mailLink(api, {
    email: credentials.email, since, origin, subject: verificationSubjects, route: /^\/(pl|en)\/verify-email\?token=[0-9a-f]+$/i,
  });
  assertStatus((await open(page, link)).response, 200, 'Verification confirmation page');
  const verified = await submit(page, 'main form[action*="/verify-email"]', { password: credentials.password });
  assertStatus(verified.response, 200, 'Verification accepted');
  await visibleText(page.getByRole('status'), localeText(ui, lang, 'verify-success'), 'Verified address confirmation');
}

async function observePlayer(browser, staff, api, project, origin) {
  const context = await screen(browser, project, origin);
  const player = await context.newPage();
  const { lang } = project;
  const credentials = playerCredentials();
  const playersLocale = 'crates/admin/src/players/{lang}.ftl';
  try {
    const since = await registerPlayer(player, lang, credentials);
    assertStatus((await open(staff, `/admin/players?lang=${lang}`)).response, 200, 'Staff player search');
    const form = 'main form[method=get]';
    assertStatus((await submit(staff, form, { q: 'not an account address' })).response, 400, 'Malformed account search');
    assertStatus((await open(staff, `/admin/players?lang=${lang}`)).response, 200, 'Return to staff player search');
    assertStatus((await submit(staff, form, { q: credentials.email })).response, 200, 'Find the new player');
    const match = staff.locator('main ul a[href^="/admin/players/"]');
    await expect(match).toHaveCount(1);
    const detail = await match.getAttribute('href');
    await follow(staff, () => match.click(), staffOrigin());
    await expectPath(staff, detail, 'Staff opens the new player details');
    const verified = staff.locator('dt').filter({ hasText: localeText(playersLocale, lang, 'verified') })
      .locator('xpath=following-sibling::dd[1]');
    await visibleText(verified, localeText(playersLocale, lang, 'no'), 'Staff sees the pending address');
    await verifyPlayer(player, api, origin, lang, credentials, since);
    assertStatus(await staff.reload(), 200, 'Reload the same player details');
    await visibleText(verified, localeText(playersLocale, lang, 'yes'), 'Staff sees the verified address');
  } finally {
    await context.close();
  }
}


test('fresh player registration and account navigation', async ({ browser }, info) => {
  const project = info.project.metadata;
  const { lang } = project;
  const origin = stagingOrigin();
  const credentials = playerCredentials();
  const result = newReport();
  const context = await screen(browser, project, origin);
  const api = await apiContext();
  try {
    const page = await context.newPage();
    await flow(result, 'Registration rejects mismatched passwords', async () => {
      assertStatus((await open(page, `/${lang}/register`)).response, 200, 'Registration form');
      const character = await characterFields(page);
      const { response } = await submit(page, registerForm, {
        ...character, ...credentials, password_confirmation: playerCredentials().password,
        terms: true, privacy: true,
      });
      assertStatus(response, 422, 'Mismatched registration');
      await visibleText(page.locator('#confirmation-error'),
        localeText(ui, lang, 'register-confirm-error'), 'Password mismatch feedback');
    });
    let since;
    await flow(result, 'Double-click signup and refresh the inbox', async () => {
      since = await registerPlayer(page, lang, credentials, true);
    });
    await flow(result, 'Pending player is refused sign-in', async () => {
      assertStatus((await signIn(page, lang, credentials)).response, 200, 'Refusal renders sign-in');
      await expectPath(page, `/${lang}/login`, 'Pending player remains signed out');
      await visibleText(page.getByRole('alert'), localeText(loginLocale, lang, 'login-error'), 'Localized refusal');
    });
    await flow(result, 'Verify the address from the newest matching message', async () => {
      await verifyPlayer(page, api, origin, lang, credentials, since);
    });
    await flow(result, 'Account opens in a second tab and persists after refresh', async () => {
      assertStatus((await signIn(page, lang, credentials)).response, 200, 'Successful sign-in destination');
      const second = await context.newPage();
      try {
        assertStatus((await open(second, '/account')).response, 200, 'Account overview opens');
        await expectPath(second, '/account', 'Account overview destination');
        await expect(second.locator('[data-account-overview]')).toBeVisible();
        assertStatus(await second.reload(), 200, 'Account overview reload');
        await expect(second.locator('[data-account-overview]')).toBeVisible();
      } finally {
        await second.close();
      }
    });
    await crawl(context, origin, project, [`/${lang}/`, '/account'], result, 'player');
    assertStatus((await open(page, '/account')).response, 200, 'Account remains available');
    await expectPath(page, '/account', 'Player remains signed in');
    checkReport(result);
  } finally {
    await context.close();
    await api.dispose();
    await save(info, project.name, 'player', result);
  }
});

test('platform-admin sign-in and staff navigation', { tag: '@staff' }, async ({ browser }, info) => {
  const origin = stagingOrigin();
  const adminOrigin = staffOrigin();
  const credentials = staffCredentials();
  const first = projects[0];
  const result = newReport();
  const context = await screen(browser, first, adminOrigin);
  const api = await apiContext();
  try {
    const page = await context.newPage();
    await flow(result, 'Staff password and MFA sign-in', async () => {
      const { lang } = first;
      assertStatus((await signIn(page, lang, {
        email: credentials.email, password: credentials.password,
      })).response, 200, 'Staff challenge opens');
      await expectPath(page, `/${lang}/mfa/challenge`, 'Staff challenge destination');
      const rejected = await submit(page, mfaChallenge, { code: 'invalid code' });
      assertStatus(rejected.response, 200, 'Invalid code renders the challenge');
      await expectPath(page, `/${lang}/mfa/challenge`, 'Invalid code keeps staff at the challenge');
      await visibleText(page.getByRole('alert'), localeText(mfaLocale, lang, 'mfa-error'), 'Localized MFA refusal');
      if (Date.now() % 30_000 > 26_000) await delay(5_000);
      assertStatus((await submit(page, mfaChallenge, { code: credentials.code() })).response,
        200, 'MFA sign-in completes');
      assertStatus((await open(page, '/admin')).response, 200, 'Staff dashboard opens');
      await expectPath(page, '/admin', 'Staff dashboard destination');
    });
    await flow(result, 'Staff sees the new player change from pending to verified',
      () => observePlayer(browser, page, api, first, origin));
    const cookies = await context.cookies(adminOrigin);
    for (const project of projects) {
      const data = newReport();
      data.flow.push(...result.flow);
      await test.step(project.name, async () => {
        const view = await screen(browser, project, adminOrigin);
        try {
          await view.addCookies(cookies);
          const entry = `/admin?lang=${project.lang}`;
          await crawl(view, adminOrigin, project, [entry], data, 'staff');
          const dashboard = await view.newPage();
          assertStatus((await open(dashboard, entry)).response, 200, 'Staff dashboard remains available');
          await expectPath(dashboard, '/admin', 'Staff remains signed in');
          checkReport(data);
        } finally {
          await view.close();
          await save(info, project.name, 'staff', data);
        }
      });
    }
  } finally {
    await context.close();
    await api.dispose();
    await save(info, 'sign-in', 'staff', result);
  }
});
