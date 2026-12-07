import { staffLogin } from '../staff-login.mjs';
import { expect, test } from '@playwright/test';
import { TOTP } from 'otpauth';
import { query } from '../staff-rbac-helpers.mjs';

const forms = [
  ['/console/dashboard', 'ops.overview.get'],
  ['/console/worlds', 'world.list'],
  ['/console/nodes', 'node.list'],
  ['/console/database', 'db.status'],
];
const searchPath = '/admin/console/players';
const stepUp = '/admin/control/step-up';
const adm3Reads = [
  ['GET', '/console/analytics/query-charts'],
  ['GET', '/console/monitoring/alerts'],
  ['GET', '/console/monitoring/logs'],
  ['GET', '/console/monitoring/logs.js'],
  ['GET', '/console/monitoring/nodes'],
  ['GET', '/console/worlds/daily'],
];
const missingTarget = 'local-authz-no-game-agent';
const missingReceipt = '019a541b-a000-7000-8000-000000000001';
const adm3Writes = [
  ['POST', '/console/analytics/query-charts', { query: 'gold_supply', target: missingTarget, range: '1h' }],
  ['POST', '/console/monitoring/alerts', { scope: `world:${missingTarget}` }],
  ['POST', '/console/monitoring/alerts/ack', { request: missingReceipt, alert_id: 'missing-alert' }],
  ['POST', '/console/monitoring/logs', { target: `node:${missingTarget}` }],
  ['POST', '/console/monitoring/nodes', { node: missingTarget, metric: 'cpu_percent' }],
];
const adm3Cases = [...adm3Reads, ...adm3Reads.map(([, path]) => ['HEAD', path]), ...adm3Writes];
export const consoleRoutes = [
  ...forms.map(([path]) => ['POST', path]), ['POST', searchPath], ['POST', stepUp], ...adm3Cases,
];

async function exerciseAdm3(request, locale, token, definition, routes, origin, snapshot, verifyRefusal) {
  for (const [method, path, form] of adm3Cases) {
    const { guard, source } = routes.find(r => r.listener === 'public' && r.method === method && r.path === path).registrations[0];
    const anonymous = definition.key === 'anonymous';
    const allowed = guard.all.every(permission => definition.permissions.includes(permission));
    await test.step(`${method} ${path}`, async () => {
      const before = form && !allowed ? await snapshot() : null;
      const response = await request.fetch(`${path}?lang=${locale}`, {
        method, maxRedirects: 0,
        ...(form && { form: { ...form, lang: locale, _csrf: token }, headers: { origin, 'x-csrf-token': token } }),
      });
      try {
        const admitted = form ? 303 : path === '/console/worlds/daily' ? 503 : 200;
        expect(response.status(), source).toBe(allowed ? admitted : anonymous ? 303 : 403);
        if (method === 'HEAD') expect((await response.body()).length).toBe(0);
        if (form && allowed) {
          const location = new URL(response.headers().location, origin);
          expect(location.pathname).toBe(path.replace(/\/ack$/, ''));
          expect(location.searchParams.get('lang')).toBe(locale);
          expect(location.searchParams.get('request')).toBe(path.endsWith('/ack') ? missingReceipt : null);
        }
        if (before) {
          const outerDenial = definition.role && !definition.permissions.includes('admin.access');
          await verifyRefusal(before, outerDenial ? ['admin.access.denied'] : []);
        }
      } finally {
        await response.dispose();
      }
    });
  }
}

export async function exerciseConsole(request, locale, token, definition, accountId, totpSecret, routes, snapshot, verifyRefusal) {
  const origin = process.env.PORTAL_E2E_ORIGIN || 'https://localhost:18443';
  const anonymous = definition.key === 'anonymous';
  await exerciseAdm3(request, locale, token, definition, routes, origin, snapshot, verifyRefusal);
  for (const [path, operation] of forms) {
    const route = routes.find(r => r.listener === 'public' && r.method === 'POST' && r.path === path);
    const { guard } = route.registrations[0];
    const allowed = guard.all.every(permission => definition.permissions.includes(permission));
    await test.step(`POST ${path}`, async () => {
      const before = allowed ? null : await snapshot();
      const response = await request.post(path, {
        form: { _csrf: token, operation, agent: 'local-authz-no-game-agent', lang: locale },
        headers: { origin, 'x-csrf-token': token }, maxRedirects: 0,
      });
      try {
        expect(response.status(), 'crates/admin/src/console/mod.rs:765').toBe(allowed ? 503 : anonymous ? 303 : 403);
        if (anonymous) expect(response.headers().location).toBe(staffLogin('POST', '/console'));
        if (before) {
          const outerDenial = definition.role && !definition.permissions.includes('admin.access');
          await verifyRefusal(before, outerDenial ? ['admin.access.denied'] : []);
        }
      } finally {
        await response.dispose();
      }
    });
  }
  const row = routes.find(r => r.listener === 'public' && r.method === 'POST' && r.path === searchPath);
  const { guard } = row.registrations[0];
  const allowed = guard.all.every(permission => definition.permissions.includes(permission));
  await test.step(`POST ${searchPath}`, async () => {
    const before = allowed ? null : await snapshot();
    const response = await request.post(searchPath, {
      form: { _csrf: token, q: 'Local Fixture', lang: locale },
      headers: { origin, 'x-csrf-token': token }, maxRedirects: 0,
    });
    try {
      expect(response.status(), 'crates/admin/src/console/players.rs:337').toBe(allowed || anonymous ? 303 : 403);
      if (anonymous) expect(response.headers().location).toBe(staffLogin('POST', '/console'));
      if (allowed) {
        const location = new URL(response.headers().location, origin);
        expect(location.pathname).toBe(searchPath);
        expect(location.searchParams.get('q')).toBe('Local Fixture');
      }
      if (before) {
        const outerDenial = definition.role && !definition.permissions.includes('admin.access');
        await verifyRefusal(before, outerDenial ? ['admin.access.denied'] : []);
      }
    } finally {
      await response.dispose();
    }
  });
  const control = routes.find(r => r.listener === 'public' && r.method === 'POST' && r.path === stepUp);
  const { guard: stepGuard, source } = control.registrations[0];
  const authorized = stepGuard.all.every(permission => definition.permissions.includes(permission));
  await test.step(`POST ${stepUp}`, async () => {
    const [{ id }] = await query('SELECT uuidv7() AS id');
    const before = authorized ? null : await snapshot();
    const code = authorized ? new TOTP({ secret: totpSecret, algorithm: 'SHA1', digits: 6, period: 30 }).generate() : '000000';
    const response = await request.post(`${stepUp}?request_id=${id}`, {
      form: { _csrf: token, code }, headers: { origin, 'x-csrf-token': token }, maxRedirects: 0,
    });
    try {
      expect(response.status(), source).toBe(authorized ? 200 : anonymous ? 303 : 403);
      if (anonymous) expect(response.headers().location).toBe(staffLogin('POST', '/console'));
      if (before) await verifyRefusal(before, definition.role ? ['admin.access.denied'] : []);
      if (authorized) {
        expect((await query("SELECT 1 FROM audit_log WHERE actor=$1 AND action='admin.control.totp.verified'",
          [accountId])).length).toBe(1);
      }
    } finally {
      await response.dispose();
    }
  });
}
