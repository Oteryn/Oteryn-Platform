import { readFileSync, readdirSync } from 'node:fs';
import path from 'node:path';
import pg from 'pg';
import { test, expect } from '../fixtures.mjs';
import { messages } from '../public-depth-helpers.mjs';
import { seededStaff } from '../staff-rbac-helpers.mjs';
import { fixture, policy, withReleasePortal } from '../support/signed-release-portal.mjs';

const metadata = readdirSync(path.join(fixture, 'metadata'))
  .map(name => path.join(fixture, 'metadata', name));
const downloads = '/admin/downloads';

test('operators publish signed releases and inspect publication and catalog status', async ({ browser }, info) => {
  const lang = info.project.metadata.locale;
  const labels = messages('templates/admin', lang);
  const catalog = messages('templates/admin/world', lang);
  await withReleasePortal(async (origin, snapshot) => {
    const context = await browser.newContext({
      baseURL: origin, locale: lang, viewport: info.project.use.viewport, ignoreHTTPSErrors: true,
    });
    try {
      const page = await context.newPage();
      const staff = await seededStaff(page, lang, 'platform_admin');
      const home = new URL('/admin', origin).href;
      expect((await page.goto(home)).status()).toBe(200);
      const downloadsLink = page.locator(`main nav a[href="${downloads}"]`);
      await expect(downloadsLink).toHaveText(labels['downloads-title']);
      await downloadsLink.click();
      await expect(page.locator('html')).toHaveAttribute('lang', lang);
      const form = page.locator('#signed-release');
      await expect(form.locator('select')).toHaveValue('stable');
      await expect(form.locator('option')).toHaveCount(1);
      await expect(form.locator('option:checked')).toHaveText(labels['downloads-stable']);
      const csrf = await form.locator('input[name=_csrf]').inputValue();
      const target = new URL(downloads, origin).href;
      const payload = {
        channel: 'stable',
        policy: readFileSync(policy).toString('base64'),
        metadata: metadata.map(file => ({ name: path.basename(file), content: readFileSync(file).toString('base64') })),
      };
      expect((await page.request.post(target, { data: payload, headers: { origin } })).status()).toBe(403);

      const unavailable = await page.request.post(target, {
        data: {...payload, channel: 'beta'}, headers: { origin, 'x-csrf-token': csrf },
      });
      expect(unavailable.status()).toBe(503);
      expect(await unavailable.json()).toEqual({error: 'unavailable'});
      const refused = new pg.Client({ connectionString: process.env.PORTAL_E2E_DATABASE_URL });
      await refused.connect();
      try {
        const counts = await refused.query(
          'SELECT (SELECT count(*)::int FROM client_channels) AS channels, (SELECT count(*)::int FROM client_releases) AS releases',
        );
        expect(counts.rows).toEqual([{channels: 0, releases: 0}]);
      } finally {
        await refused.end();
      }

      const otherContext = await browser.newContext({
        baseURL: origin, locale: lang, viewport: info.project.use.viewport, ignoreHTTPSErrors: true,
      });
      try {
        const other = await otherContext.newPage();
        const anonymous = await other.request.get(target, {maxRedirects: 0});
        expect(anonymous.status()).toBe(303);
        expect(anonymous.headers().location).toBe('/login?next=%2Fadmin%2Fdownloads');
        await seededStaff(other, lang, 'moderator');
        expect((await other.goto(home)).status()).toBe(200);
        await expect(other.locator('main nav a[href="/admin/downloads"]')).toHaveCount(0);
        expect((await other.request.get(target)).status()).toBe(403);
        // Use a token issued to this signed-in staff account for the permission check.
        const loginForm = await other.goto(`${origin}/${lang}/account/security`);
        expect(loginForm.status()).toBe(200);
        const otherToken = await other.locator('input[name=_csrf]').first().inputValue();
        expect((await other.request.post(target, {
          data: payload, headers: { origin, 'x-csrf-token': otherToken },
        })).status()).toBe(403);
      } finally {
        await otherContext.close();
      }

      for (const [contentType, status] of [['application/json', 400], ['text/plain', 415]]) {
        const invalid = await page.request.post(target, {
          data: Buffer.from('{'),
          headers: { origin, 'x-csrf-token': csrf, 'content-type': contentType },
        });
        expect(invalid.status()).toBe(status);
        expect(await invalid.json()).toEqual({ error: 'invalid' });
      }

      const button = form.getByRole('button', { name: labels['downloads-publish'] });
      const policyInput = form.locator('input[name=policy]');
      const metadataInput = form.locator('input[name=metadata]');
      await policyInput.setInputFiles({ name: 'policy-v1.json', mimeType: 'application/json', buffer: Buffer.from('{') });
      await metadataInput.setInputFiles(metadata);
      await button.click();
      await expect(form.getByRole('alert')).toHaveText(labels['downloads-invalid']);

      await policyInput.setInputFiles(policy);
      await metadataInput.setInputFiles(metadata.map(file => ({
        name: path.basename(file),
        mimeType: 'application/json',
        buffer: path.basename(file) === 'timestamp.json'
          ? Buffer.from(JSON.stringify({ ...JSON.parse(readFileSync(file, 'utf8')), signatures: [] }))
          : readFileSync(file),
      })));
      await button.click();
      await expect(form.getByRole('alert')).toHaveText(labels['downloads-verification-failed']);
      const publicPolicy = new URL('/updates/stable/policy-v1.json', origin).href;
      expect((await page.request.get(publicPolicy)).status()).toBe(404);

      await metadataInput.setInputFiles(metadata);
      await button.click();
      await expect(page).toHaveURL(/\/admin\/downloads\?publication=([0-9a-f-]+)#publication-\1$/);
      const release = page.locator(new URL(page.url()).hash);
      await expect(release).toContainText('1.0.0 · rel-a');
      await expect(release).toContainText(labels['downloads-verified']);
      await expect(release).toContainText(labels['downloads-active']);
      await expect(release).toContainText(staff);
      const result = await page.request.get(publicPolicy);
      expect(result.status()).toBe(200);
      expect(await result.body()).toEqual(readFileSync(policy));
      expect((await page.request.post(target, {
        data: payload, headers: { origin, 'x-csrf-token': csrf },
      })).status()).toBe(409);
      await expect(page.locator('article[id^=publication-]')).toHaveCount(1);
      expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(info.project.use.viewport.width);

      const db = new pg.Client({ connectionString: process.env.PORTAL_E2E_DATABASE_URL });
      await db.connect();
      try {
        await db.query(
          `INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count)
           SELECT 'downloads-publish', sha256(uuid_send($1)),
                  date_trunc('minute', now()) + offset_minute * interval '1 minute', 10
             FROM generate_series(0,1) AS offset_minute
           ON CONFLICT(limiter_name,key_hash,window_start) DO UPDATE SET count=EXCLUDED.count`,
          [staff],
        );
        await policyInput.setInputFiles(policy);
        await metadataInput.setInputFiles(metadata);
        const submitted = page.waitForResponse(response => response.url() === target
          && response.request().method() === 'POST');
        await button.click();
        const limited = await submitted;
        expect(limited.status()).toBe(429);
        expect(limited.headers()['retry-after']).toMatch(/^[1-9]\d*$/);
        await expect(form.getByRole('alert')).toHaveText(labels['downloads-limited']);
      } finally {
        await db.end();
      }

      await page.goto(home);
      await page.getByRole('link', { name: labels['downloads-catalog'], exact: true }).click();
      const status = page.locator('#catalog-status');
      await expect(status.getByRole('heading')).toHaveText(catalog.candidates);
      await expect(status).toContainText(snapshot);
      await expect(status).toContainText(catalog.verified);
      await expect(status).toContainText(catalog.inactive);
      await expect(page.locator('main')).toContainText(catalog.unavailable);
      expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(info.project.use.viewport.width);
    } finally {
      await context.close();
    }
  });
});

test('i18n-parity for download publication and catalog status', () => {
  for (const [directory, keys] of [
    ['templates/admin', ['downloads-title', 'downloads-verification-failed', 'downloads-catalog', 'downloads-stable', 'downloads-beta', 'downloads-limited']],
    ['templates/admin/world', ['candidates', 'activation', 'selected_for_publication', 'unavailable']],
  ]) {
    const [en, pl] = ['en', 'pl'].map(lang => messages(directory, lang));
    expect(Object.keys(en).sort()).toEqual(Object.keys(pl).sort());
    for (const key of keys) {
      expect(en[key]).toBeTruthy();
      expect(pl[key]).toBeTruthy();
    }
  }
});
