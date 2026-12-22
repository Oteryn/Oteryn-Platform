import { randomInt } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { expect, test } from '@playwright/test';
import { png } from '../content-helpers.mjs';
import { matchedRouteHeader, publicRegistrations } from '../sec-headers/registrations.mjs';
import { csrfPage, openActor } from './actors.mjs';
import { withEmailChangeWorker } from './email-change-worker.mjs';
import { staffLogin } from '../staff-login.mjs';

const cases = JSON.parse(readFileSync(new URL('./browser-boundaries.json', import.meta.url)));
const id = '019a541b-a000-7000-8000-000000000001';
const parameters = {
  id, source: id, attachment: id, goal: id, listing: id, build: id, incident: id, request_id: id, season: id,
  slug: 'inventory-fixture-missing', floor: '7', x: '100', y: '100', platform: 'windows', channel: 'stable',
  architecture: 'x86_64', world: 'inventory-fixture-missing', revision: '1', file: 'not-a-chart.csv',
  asset: 'status.css', action: 'report', character: 'Inventory-fixture-missing', handle: 'inventory-fixture-missing',
};

function targetFor(pattern, locale) {
  return pattern.replaceAll(/\{([^}]+)\}/g, (_, name) => {
    if (['lang', 'language', 'locale'].includes(name)) return locale;
    if (!Object.hasOwn(parameters, name)) throw new Error('No browser probe input for ' + name);
    return parameters[name];
  });
}

async function check(request, method, target, row, actor, options = {}) {
  const response = await request.fetch(target, { method, maxRedirects: 0, ...options });
  try {
    const context = [actor, method, target].join(' ');
    expect.soft(response.status(), context).toBe(row[actor]);
    if (method === 'HEAD') expect.soft((await response.body()).length, context).toBe(0);
    const location = row[actor + 'Location'];
    const expected = location === 'staff-login' ? staffLogin(method, target) : location;
    expect.soft(response.headers().location, context).toBe(expected);
    return response.headers()[matchedRouteHeader];
  } finally {
    await response.dispose();
  }
}

function rowForLocale(row, locale) {
  return Object.fromEntries(Object.entries(row).map(([key, value]) => [
    key, key.endsWith('Location') ? value.replaceAll('{locale}', locale) : value,
  ]));
}

async function withActors(locale, run) {
  const guest = await openActor(locale, { key: 'anonymous' });
  try {
    const player = await openActor(locale, { key: 'player' });
    try {
      await run(guest.request, player.request);
    } finally {
      await player.request.dispose();
    }
  } finally {
    await guest.request.dispose();
  }
}

test('browser boundary reads reach their registered routes and enforce the expected access', async ({}, info) => {
  test.setTimeout(480_000);
  const { locale } = info.project.metadata;
  const report = publicRegistrations();
  await withActors(locale, async (guest, player) => {
    for (const raw of cases.filter(row => row.method === 'GET' && !row.profile)) {
      const row = rowForLocale(raw, locale);
      const target = targetFor(row.path, locale);
      for (const method of ['GET', 'HEAD']) {
        await test.step(method + ' ' + row.path, async () => {
          const matches = [
            await check(guest, method, target, row, 'guest'),
            await check(player, method, target, row, 'player'),
          ];
          if (row.legacy) {
            expect(report.legacy.map(([alias]) => alias)).toContain(row.path);
          } else {
            expect.soft(matches, 'Axum registration for ' + target).toContain(row.path);
          }
        });
      }
    }
  });
});

test('browser boundary writes enforce guest, account, and CSRF refusals', async ({}, info) => {
  test.setTimeout(480_000);
  const { locale } = info.project.metadata;
  const origin = process.env.PORTAL_E2E_ORIGIN || 'https://localhost:18443';
  // Each malformed request has its own trusted source in the local reverse proxy.
  // Locale aliases share the same recovery and signup abuse budgets.
  const subnet = randomInt(256);
  await withEmailChangeWorker(() => withActors(locale, async (guest, player) => {
    const guestToken = await csrfPage(guest, '/' + locale + '/login');
    const playerToken = await csrfPage(player, '/' + locale + '/');
    for (const [index, raw] of cases.filter(row => row.method !== 'GET').entries()) {
      const row = rowForLocale(raw, locale);
      const target = targetFor(row.path, locale);
      const headers = { origin, 'x-forwarded-for': ['198', '18', subnet, index + 1].join('.') };
      const input = csrf => row.multipart
        ? { multipart: { ...(csrf ? { _csrf: csrf } : {}), request_key: id, image: png }, headers }
        : { form: csrf ? { _csrf: csrf } : {},
            headers: { ...headers, ...(csrf ? { 'x-csrf-token': csrf } : {}) } };
      await test.step(row.method + ' ' + row.path, async () => {
        const matches = [
          await check(guest, row.method, target, row, 'guest', input(guestToken)),
          await check(player, row.method, target, row, 'player', input(playerToken)),
          await check(player, row.method, target, row, 'noCsrf', input()),
        ];
        expect.soft(matches, 'Axum registration for ' + target).toContain(row.path);
      });
    }
  }));
});

test('metrics require the configured bearer for GET and HEAD', async ({ request }) => {
  const row = cases.find(row => row.profile === 'metrics-token' && row.path === '/metrics');
  const token = process.env.OTERYN_METRICS_TOKEN;
  expect(Boolean(token), 'local metrics token is configured').toBe(true);
  for (const method of ['GET', 'HEAD']) {
    await check(request, method, row.path, row, 'guest');
    await check(request, method, row.path, row, 'player', {
      headers: { authorization: 'Bearer invalid-local-fixture-token' },
    });
    const response = await request.fetch(row.path, {
      method, headers: { authorization: 'Bearer ' + token }, maxRedirects: 0,
    });
    try {
      expect(response.status()).toBe(200);
      expect(response.headers()['content-type']).toContain('text/plain; version=0.0.4');
      if (method === 'HEAD') expect((await response.body()).length).toBe(0);
      else expect(await response.text()).toContain('# TYPE');
    } finally {
      await response.dispose();
    }
  }
});
