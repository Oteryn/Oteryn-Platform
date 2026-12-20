import AxeBuilder from '@axe-core/playwright';
import axeCore from 'axe-core';
import { test, expect } from '@playwright/test';
import { createHash } from 'node:crypto';
import { rename, writeFile } from 'node:fs/promises';
import { setTimeout as delay } from 'node:timers/promises';
import { actors, stagingOrigin } from './config.mjs';
import { browserPath, documentLanguage, languageFilter, matchingRoute, maxSamples, routes } from './routes.mjs';
import { assertKeyboard } from './keyboard.mjs';
import { assertBudgets, collectResponses, installVitals, startPaintTrace, vitals } from './performance.mjs';

const selected = process.env.PORTAL_QUALITY_ROUTE?.split(',').map(pattern => pattern.trim()) ?? [];
const wcag = ['wcag2a', 'wcag2aa'];
const requiredRules = ['color-contrast', 'label', 'bypass', 'select-name',
  'landmark-one-main', 'landmark-unique', 'region'];
const wcagRules = new Set(axeCore.getRules(wcag).map(rule => rule.ruleId));
const auditRules = [...new Set([...wcagRules, ...requiredRules])];
let nextWikiSample = 0;
const format = violations => violations.map(({ id, impact, nodes }) => ({
  id, impact, nodes: nodes.length,
}));

// Playwright can shard individual actor/project cases from this file.
// A shard still walks each assigned actor's entire linked inventory.
test.describe.configure({ mode: 'parallel' });

function addLinks(inventory, links, source) {
  for (const link of links) {
    const url = new URL(link);
    if (url.origin !== source.origin || !browserPath(url.pathname)) continue;
    if (url.pathname === source.pathname && url.search === source.search) continue;
    const row = matchingRoute(inventory, url.pathname);
    if (row) {
      const target = url.pathname + url.search;
      if (!row.paths.includes(target) && row.paths.length < maxSamples) row.paths.push(target);
    } else {
      // Bound unlisted routes as well, since deployed pages can contain dynamic links.
      const unlisted = inventory.find(entry => entry.pattern === '(linked document)');
      const target = url.pathname + url.search;
      if (!unlisted.paths.includes(target) && unlisted.paths.length < maxSamples) unlisted.paths.push(target);
    }
  }
}

async function discover(probe, entry, target, covered, origin) {
  const initial = new URL(target, origin);
  expect(initial.origin === origin, 'sample stays on staging origin').toBe(true);
  let requested = initial.href;
  let response;
  for (let hop = 0; hop < 10; hop++) {
    response = await probe.get(requested, { maxRedirects: 0 });
    const location = response.headers().location;
    if (![301, 302, 303, 307, 308].includes(response.status()) || !location) break;
    const url = new URL(location, response.url());
    const status = response.status();
    await response.dispose();
    response = undefined;
    if (url.origin !== origin) {
      return { record: {
        pattern: entry.pattern,
        status, outcome: 'external redirect',
      } };
    }
    requested = url.href;
  }
  expect(response, 'local redirect chain terminates').toBeDefined();
  try {
    const url = new URL(response.url());
    expect(url.origin, 'local document origin').toBe(origin);
    const status = response.status();
    const label = entry.pattern;
    const record = { pattern: entry.pattern, path: url.pathname, status };
    expect.soft(status === 503 || (status < 500 && status !== 429), `${label}: navigation response`).toBe(true);
    const headers = response.headers();
    if (!headers['content-type']?.startsWith('text/html')) return { record: { ...record, outcome: 'non-document' } };
    if (status === 503) {
      if (entry.documentedStatuses.length) {
        expect.soft(entry.documentedStatuses, `${label}: documented cold response`).toContain(503);
      }
      expect.soft(headers['cache-control'], `${label}: 503 cache policy`).toContain('no-store');
    }
    const markup = await response.text();
    if (!/<html[\s>]/i.test(markup)) return { record: { ...record, outcome: 'HTML fragment' } };
    // The shared refusal renderer can return the same document for many
    // resources. Keep each route outcome and audit each distinct refusal.
    const key = status >= 400
      ? JSON.stringify([status, headers['content-language'], createHash('sha256').update(markup).digest('hex')])
      : status + ' ' + url.pathname + url.search;
    if (covered.has(key)) return { record: { ...record, outcome: 'already audited', auditedAt: covered.get(key) } };
    return { record, key };
  } finally {
    await response.dispose();
  }
}

async function assertAccessibility(page, label, scope) {
  const scanner = new AxeBuilder({ page }).withRules(auditRules);
  // A single document can use axe.run directly. Keep the frame-aware
  // aggregation path for pages that embed other documents.
  if (page.frames().length === 1) scanner.setLegacyMode();
  if (scope) scanner.include(scope);
  const axe = await scanner.analyze();
  const serious = format(axe.violations.filter(({ id, impact }) =>
    wcagRules.has(id) && ['serious', 'critical'].includes(impact)));
  const details = format(axe.violations.filter(({ id }) => requiredRules.includes(id)));
  expect.soft(serious, `${label}: WCAG 2 A/AA serious or critical`).toEqual([]);
  expect.soft(details, `${label}: contrast, labels, landmarks and skip links`).toEqual([]);
  return { serious, details };
}

async function assessPage(browser, info, session, entry, target, covered, inventory, origin, actor) {
  // Discovery and cold navigation both count against the shared wiki/search limit.
  if (/^\/(?:pl\/|en\/)?(?:wiki(?:\/|$)|search(?:\?|$))/.test(target)) {
    const wait = nextWikiSample - performance.now();
    if (wait > 0) await delay(wait);
    nextWikiSample = performance.now() + 4200;
  }
  const { record, key } = await discover(session.request, entry, target, covered, origin);
  if (actor === 'anonymous' && entry.pattern === '/{lang}/register') {
    expect.soft(record.status, 'registration form is available on staging').toBe(200);
  }
  if (record.outcome) return { pattern: record.pattern, status: record.status, outcome: record.outcome };
  const { status } = record;
  const label = entry.pattern;
  const context = await browser.newContext({
    ...info.project.use, baseURL: origin, storageState: await session.storageState(), serviceWorkers: 'block',
  });
  let stopTrace;
  try {
    await context.route('**/*', route => {
      const request = route.request();
      if (request.isNavigationRequest() && new URL(request.url()).origin !== origin) return route.abort();
      return route.continue();
    });
    const page = await context.newPage();
    await installVitals(page);
    stopTrace = await startPaintTrace(page);
    const transfers = collectResponses(page);
    let response;
    let attachment;
    page.on('download', download => { attachment = download; });
    try {
      response = await page.goto(target);
    } catch (error) {
      if (!error.message.includes('net::ERR_ABORTED')) throw error;
      attachment ??= await page.waitForEvent('download', { timeout: 3000 });
      await attachment.cancel();
      return { pattern: entry.pattern, outcome: 'download' };
    }
    expect(response, 'navigation produced a response').not.toBeNull();
    const url = new URL(page.url());
    expect(url.origin, 'local document origin').toBe(origin);
    expect(response.status(), `${label}: browser and source discovery agree on status`).toBe(status);
    expect(url.pathname === record.path, 'browser and source discovery agree on destination').toBe(true);
    await vitals(page);
    expect.soft(await page.locator('html').getAttribute('lang'), `${label}: document language`)
      .toBe(documentLanguage(url, entry.pattern, info.project.metadata.locale, status));
    await expect.soft(page.getByRole('main'), `${label}: main landmark`).toHaveCount(1);
    if (actor === 'anonymous' && entry.pattern === '/{lang}/register') {
      await expect.soft(page.locator('main form input[type="email"]')).toBeVisible();
    }

    const { serious, details } = await assertAccessibility(page, label);
    const links = await page.evaluate(() => [
      ...[...document.querySelectorAll('a[href]:not([hreflang],[download])')].map(anchor => anchor.href),
      ...[...document.forms].filter(form => form.method === 'get').map(form => form.action),
    ]);
    addLinks(inventory, links, url);
    const measurement = await page.evaluate(() => window.portalQualityVitals());
    const paintTrace = await stopTrace?.();
    stopTrace = undefined;
    const selectedLanguage = languageFilter(url, status);
    if (selectedLanguage) {
      const labelText = selectedLanguage === 'en' ? 'Skip to content' : 'Przejdź do treści';
      await expect.soft(page.locator('a[href="#main"]').first(), `${label}: skip link language`).toHaveText(labelText);
    }
    await assertKeyboard(page, label, async scope => {
      const disclosed = await assertAccessibility(page, label, scope);
      serious.push(...disclosed.serious);
      details.push(...disclosed.details);
    });
    const resources = await transfers();
    const totals = assertBudgets(measurement, resources, label);
    covered.set(key, label);
    return { pattern: entry.pattern, status, outcome: 'audited', lcp: measurement.lcp,
      cls: measurement.cls, paintTrace, ...totals,
      largest: Math.max(0, ...resources.map(resource => resource.bytes)), serious, details };
  } finally {
    try {
      await stopTrace?.();
    } finally {
      await context.close();
    }
  }
}

for (const actor of actors) {
  test(`quality budgets for ${actor}`, async ({ browser }, info) => {
    const publicOrigin = stagingOrigin('PORTAL_STAGING_URL');
    const isStaff = actor !== 'anonymous' && actor !== 'player';
    const origin = isStaff ? stagingOrigin('PORTAL_STAGING_STAFF_URL') : publicOrigin;
    const variable = `PORTAL_QUALITY_STATE_${actor.toUpperCase()}`;
    const storageState = process.env[`${variable}_${info.project.metadata.locale.toUpperCase()}`] ?? process.env[variable];
    if (actor !== 'anonymous' && !storageState) throw new Error(`Set ${variable} to a staging storage-state file`);

    const locale = info.project.metadata.locale;
    const inventory = routes(locale, process.env.PORTAL_QUALITY_WORLD);
    inventory.push({ pattern: '(linked document)', paths: [], documentedStatuses: [] });
    const samples = process.env.PORTAL_QUALITY_SAMPLE_PATHS?.split(',') ?? [];
    for (const sample of samples) {
      if (!sample.startsWith('/') || new URL(sample, origin).origin !== origin) {
        throw new Error('Sample paths must be relative to the staging origin');
      }
    }
    addLinks(inventory, samples.map(sample => new URL(sample, origin)), new URL(origin));
    for (const pattern of selected) {
      expect(inventory.some(row => row.pattern === pattern), 'selected route pattern exists').toBe(true);
    }

    let session;
    try {
      session = await browser.newContext({
        ...info.project.use, baseURL: origin,
        storageState: actor === 'anonymous' ? undefined : storageState,
        extraHTTPHeaders: { accept: 'text/html', 'accept-language': locale },
      });
    } catch {
      throw new Error(`Could not open browser context for ${actor}`);
    }

    const covered = new Map();
    const evidence = [];
    let completed = false;
    const report = info.outputPath('quality-inventory.json');
    const reportData = () => JSON.stringify({ actor, locale, completed, evidence });
    async function checkpoint() {
      const temporary = report + '.tmp';
      await writeFile(temporary, reportData(), { mode: 0o600 });
      await rename(temporary, report);
    }
    let nextSessionCheck = 0;
    async function checkSession() {
      if (actor === 'anonymous' || performance.now() < nextSessionCheck) return;
      const probe = isStaff ? '/admin' : '/account';
      try {
        const response = await session.request.get(probe, { maxRedirects: 0 });
        try {
          expect(response.status(), 'renewal route is accessible').toBe(200);
        } finally {
          await response.dispose();
        }
      } catch {
        throw new Error(`Staging session renewal failed for ${actor}`);
      }
      nextSessionCheck = performance.now() + 300_000;
    }

    try {
      await checkpoint();
      await checkSession();
      const tested = new Map();
      let addedSamples;
      do {
        addedSamples = false;
        for (const entry of inventory) {
          if (selected.length && !selected.includes(entry.pattern)) continue;
          for (let index = tested.get(entry) ?? 0; index < entry.paths.length; index++) {
            await checkSession();
            tested.set(entry, index + 1);
            addedSamples = true;
            try {
              const result = await assessPage(
                browser, info, session, entry, entry.paths[index], covered, inventory, origin, actor,
              );
              evidence.push({ ...result, sample: index + 1 });
            } catch (error) {
              const location = error.stack?.match(/(?:quality\.spec|keyboard|performance)\.mjs:\d+:\d+/)?.[0];
              evidence.push({ pattern: entry.pattern, outcome: 'audit error', location });
              expect.soft(false, `${entry.pattern}: audit completed ${location ?? ''}`).toBe(true);
            }
            await checkpoint();
            if (evidence.length % 25 === 0) {
              console.info(`[quality] ${info.project.name} ${actor} processed ${evidence.length} samples and audited ${covered.size} documents`);
            }
          }
        }
      } while (addedSamples);
      expect(covered.size, 'rendered documents audited').toBeGreaterThan(0);
      completed = true;
    } finally {
      try {
        await session.close();
      } finally {
        await checkpoint();
        await info.attach('quality-inventory', { contentType: 'application/json', path: report });
      }
    }
  });
}
