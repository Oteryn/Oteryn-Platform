import { randomUUID } from 'node:crypto';
import { withAtlasPublication } from '../public-depth-helpers.mjs';
import { staffLogin } from '../staff-login.mjs';
import { mirrorHead } from './head.mjs';
import { readFileSync } from 'node:fs';
import { expect, test } from '@playwright/test';
import { query } from '../staff-rbac-helpers.mjs';
import { actorDefinitions, csrfPage, openActor, sessionHash as hashSession } from './actors.mjs';
import { assertRefusalState, database } from './database.mjs';
import { editorialRoutes, exerciseEditorial } from './editorial.mjs';

const { routes, roles } = JSON.parse(readFileSync(new URL('./routes.json', import.meta.url), 'utf8'));
const fixtures = JSON.parse(readFileSync(new URL('./protected-reads.json', import.meta.url), 'utf8'));
const publicRoutes = new Map(routes.filter(r => r.listener === 'public').map(r => [`${r.method} ${r.path}`, r]));
const reads = fixtures.flatMap(fixture => {
  const route = publicRoutes.get(`GET ${fixture.path}`);
  if (!route) throw new Error(`No public registration for GET ${fixture.path}`);
  const { guard } = route.registrations[0];
  const row = { ...fixture, guard, method: 'GET' };
  const head = publicRoutes.get(`HEAD ${fixture.path}`);
  return head ? [row, { ...row, method: 'HEAD' }] : [row];
});

function fixturePath(target, locale) {
  return target.replaceAll(/\{(?:language|lang|locale)\}/g, locale);
}

function expectedRead(fixture, definition) {
  if (definition.key === 'anonymous') return fixture.anonymousStatus;
  if (definition.role && fixture.mfaStatus) return fixture.mfaStatus;
  if (definition.restricted && fixture.restrictedStatus) return fixture.restrictedStatus;
  const { guard } = fixture;
  if (guard.kind !== 'staff') return fixture.status;
  const permits = permission => definition.permissions.includes(permission);
  const allowed = guard.all.every(permits)
    && (!guard.any || guard.any.some(permits))
    && (!guard.anyAll || guard.anyAll.some(group => group.every(permits)));
  return allowed ? fixture.status : fixture.deniedStatus;
}

test.describe('protected reads and identity writes', () => {
  for (const definition of actorDefinitions(roles)) {
    test(definition.key, async ({}, info) => {
      const { locale } = info.project.metadata;
      const anonymous = definition.key === 'anonymous';
      const issuer = definition.restricted
        ? (await query("SELECT id FROM accounts WHERE email='bazaar-escrow@local.test'"))[0].id
        : undefined;
      const { request, account, accountId } = await openActor(info.project.metadata.locale, definition, issuer);
      try {
        for (const fixture of reads) {
          const target = fixturePath(fixture.target, locale);
          await test.step(`${fixture.method} ${fixture.path}`, async () => {
            const response = await request.fetch(target, { method: fixture.method, maxRedirects: 0 });
            try {
              const status = expectedRead(fixture, definition);
              const source = (definition.restricted && fixture.restrictedSource) || fixture.source;
              if (fixture.method === 'HEAD') expect((await response.body()).length).toBe(0);
              expect.soft(response.status(), `${fixture.method} ${target} (${source})`).toBe(status);
              if (status === 302 || status === 303) {
                const location = response.headers().location;
                if (anonymous && fixture.guard.kind === 'staff') {
                  expect.soft(location, target).toBe(staffLogin(fixture.method, target));
                } else if (anonymous) expect.soft(location, target).toMatch(/^\/(?:pl\/|en\/)?login$/);
                else if (fixture.signedInLocationSuffix) {
                  expect.soft(location?.endsWith(fixture.signedInLocationSuffix), target).toBe(true);
                }
              }
            } finally {
              await response.dispose();
            }
          });
        }
        await withAtlasPublication(async version => {
          await assertIdentityWrites(request, locale, account, version);
          await assertExport(request, locale, accountId, version);
        });
        await exerciseEditorial(request, locale, definition, publicRoutes);
      } finally {
        await request.dispose();
      }
    });
  }
});

const idFixture = '019a541b-a000-7000-8000-000000000001';
const atlasBody = ({ version }) => ({ version, request_key: randomUUID(), x: 1, y: 1, floor: 7, text: 'Local authorization map fixture' });
const identityWrites = [
  { method: 'POST', path: '/{lang}/account/consents', status: 303, refusal: 303,
    source: 'crates/identity/src/consents_http.rs:64',
    form: () => ({ kind: 'play_session', version: '2026-11-11.1', granted: 'true' }) },
  { method: 'POST', path: '/{lang}/atlas/places/participation', status: 303, refusal: 403,
    source: 'crates/playerdata/src/places/http.rs:187',
    form: () => ({ participating: 'true' }) },
  { method: 'POST', path: '/atlas/private-markers', status: 201, refusal: 401,
    source: 'crates/atlas/src/spawns.rs:414', json: atlasBody, captureMarker: true },
  { method: 'DELETE', path: '/atlas/private-markers/{id}', status: 204, refusal: 401,
    source: 'crates/atlas/src/spawns.rs:460', json: {} },
  { method: 'POST', path: '/atlas/map-reports', status: 201, refusal: 401,
    source: 'crates/atlas/src/spawns.rs:478', json: atlasBody },
  ...['POST', 'DELETE'].map(method => ({
    method, path: '/api/v1/stats/watches', refusal: 401, bearer: true,
    source: 'crates/stats/src/watch/http.rs:70', json: {},
  })),
  { method: 'POST', path: '/{lang}/account/privacy', status: 303, refusal: 403,
    source: 'crates/identity/src/privacy_web.rs:187',
    form: ({ locale }) => ({ locale, public_account_association: '1', public_status_visible: '0' }) },
  { method: 'PUT', path: '/{lang}/account/privacy', status: 303, refusal: 403,
    source: 'crates/identity/src/privacy_web.rs:187',
    form: ({ locale }) => ({ locale, public_account_association: '0', public_status_visible: '1' }) },
  { method: 'POST', path: '/{lang}/account/notifications', status: 303, refusal: 403,
    source: 'crates/identity/src/account_lifecycle_http.rs:343',
    form: () => ({ news_portal: 'true', support_portal: 'true' }) },
  ...['', '/en', '/pl'].map(prefix => ({
    method: 'POST', path: `${prefix}/account/sudo`, status: 302, refusal: 401,
    source: 'crates/identity/src/credentials_http.rs:323',
    form: ({ account }) => ({ current_password: account?.password ?? 'unused' }),
  })),
];
for (const { method, path } of [...identityWrites, ...editorialRoutes.map(([method, path]) => ({ method, path }))]) {
  if (!publicRoutes.has(`${method} ${path}`)) throw new Error(`No public registration for ${method} ${path}`);
}

async function assertIdentityWrites(request, locale, account, version) {
  const db = database();
  const origin = process.env.PORTAL_E2E_ORIGIN || 'https://localhost:18443';
  const entry = account ? `/${locale}/` : `/${locale}/login`;
  let markerId = idFixture;
  try {
    for (const fixture of identityWrites) {
      const url = fixturePath(fixture.path, locale).replace('{id}', markerId);
      const allowed = Boolean(account) && !fixture.bearer;
      await test.step(`${fixture.method} ${fixture.path}`, async () => {
        const token = await csrfPage(request, entry);
        const sessionHash = await hashSession(request);
        const before = allowed ? null : await db.snapshot(sessionHash);
        const json = typeof fixture.json === 'function' ? fixture.json({ version }) : fixture.json;
        const response = await request.fetch(url, {
          method: fixture.method,
          ...(json ? { data: json } : { form: { _csrf: token, ...fixture.form({ account, locale }) } }),
          headers: { 'x-csrf-token': token, origin },
          maxRedirects: 0,
        });
        try {
          expect(response.status(), `${fixture.method} ${url} (${fixture.source})`)
            .toBe(allowed ? fixture.status : fixture.refusal);
          if (allowed && fixture.captureMarker) {
            const marker = await response.json();
            expect(marker.version).toBe(version);
            markerId = marker.id;
            const [saved] = await query('SELECT world_version_id FROM atlas_private_markers WHERE id=$1', [markerId]);
            expect(saved?.world_version_id).toBe(version);
          }
          if (allowed && fixture.method === 'DELETE' && fixture.path === '/atlas/private-markers/{id}') {
            expect(await query('SELECT id FROM atlas_private_markers WHERE id=$1', [markerId])).toEqual([]);
          }
          if (allowed && fixture.path === '/atlas/map-reports') {
            const [saved] = await query(`
              SELECT r.world_version_id FROM atlas_submission_receipts k
              JOIN atlas_map_reports r ON r.id=k.annotation_id AND r.account_id=k.account_id
              WHERE k.kind='report' AND k.request_key=$1
            `, [json.request_key]);
            expect(saved?.world_version_id).toBe(version);
          }
          if (!allowed && fixture.refusal === 303) expect(response.headers().location).toBe(`/${locale}/login`);
          if (before) assertRefusalState(before, await db.snapshot(sessionHash));
        } finally {
          await response.dispose();
        }
      });
    }
  } finally {
    await db.close();
  }
}


async function assertExport(request, locale, accountId, version) {
  for (const lang of ['pl', 'en']) {
    const path = `/${lang}/account/privacy/export`;
    await test.step(`GET ${path} with the actor's sudo state`, async () => {
      if (!accountId) await csrfPage(request, `/${locale}/login`);
      const response = await request.get(path, { maxRedirects: 0 });
      try {
        expect(response.status(), 'owner-only export gate').toBe(accountId ? 200 : 303);
        if (!accountId) expect(response.headers().location).toMatch(/^\/(?:pl\/|en\/)?login$/);
        await mirrorHead(request, path, path, response);
        if (accountId) {
          expect(response.headers()['content-type']).toContain('text/html');
          const token = (await response.text()).match(/name="_csrf" value="([a-f0-9]{64})"/)?.[1];
          expect(Boolean(token), 'confirmed export has CSRF protection').toBe(true);
          if (lang === locale) {
            const origin = process.env.PORTAL_E2E_ORIGIN || 'https://localhost:18443';
            const download = await request.post(path, {
              form: { _csrf: token }, headers: { origin }, maxRedirects: 0,
            });
            try {
              expect(download.status(), 'confirmed export downloads JSON').toBe(200);
              const exported = await download.json();
              expect(exported.account.id).toBe(accountId);
              expect(exported.atlas_map_reports).toContainEqual(expect.objectContaining({ world_version_id: version }));
              expect(exported.atlas_private_markers).toEqual([]);
              expect(exported).not.toHaveProperty('atlas_submission_receipts');
            } finally {
              await download.dispose();
            }
          }
        }
      } finally {
        await response.dispose();
      }
    });
  }
}
