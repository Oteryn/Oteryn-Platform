import { randomInt } from 'node:crypto';
import { messages, withAtlasPublication } from '../public-depth-helpers.mjs';
import { test, expect } from '../fixtures.mjs';
import { action, query, seededAccount, seededLogin, seededStaff } from '../staff-rbac-helpers.mjs';

test('Atlas moderation and reporter history retain publication across a map switch', async ({ page, browser }, info) => withAtlasPublication(async version => {
  const lang = info.project.metadata.locale;
  const origin = new URL(info.project.use.baseURL).origin;
  const history = `/${lang}/support/reports`;
  const staffQueue = '/admin/moderation/reports';
  const contextOptions = {
    baseURL: origin, ignoreHTTPSErrors: true, locale: lang, viewport: info.project.use.viewport,
  };
  const staffContext = await browser.newContext(contextOptions);
  const otherContext = await browser.newContext(contextOptions);
  let replacement;
  try {
    await seededLogin(page, lang, await seededAccount(lang));
    await page.goto(`/${lang}/`);

    const markers = await page.request.get('/atlas/private-markers');
    expect(markers.status()).toBe(200);
    const { csrf_token } = await markers.json();
    const headers = { origin, 'x-csrf-token': csrf_token };
    const intake = '/atlas/map-reports';
    const report = { version, x: randomInt(1, 256), y: randomInt(1, 256), floor: 7, text: 'A map correction from the Atlas browser flow.' };
    expect((await page.request.post(intake, { headers: { origin }, data: report })).status()).toBe(403);
    expect((await page.request.post(intake, { headers, data: { ...report, x: -1 } })).status()).toBe(422);
    expect((await page.request.post(intake, { headers, data: { ...report, text: 'a'.repeat(2001) } })).status()).toBe(422);
    expect((await page.request.post(intake, { headers, data: report })).status()).toBe(201);
    const [saved] = await query(
      'SELECT id,account_id FROM atlas_map_reports WHERE world_version_id=$1', [version],
    );
    const [legacy] = await query(
      "INSERT INTO atlas_map_reports(account_id,x,y,floor,description) VALUES ($1,0,0,7,'Legacy report') RETURNING id",
      [saved.account_id],
    );
    const [map] = await query(
      "INSERT INTO world_versions(id,source_commit,status) VALUES(uuidv7(),repeat('a',40),'ready') RETURNING id",
    );
    replacement = map.id;
    await query('UPDATE world_active_version SET version_id=$1 WHERE singleton AND version_id=$2', [replacement, version]);
    const unknown = lang === 'pl' ? 'Nieznana publikacja' : 'Unknown publication';

    const staff = await staffContext.newPage();
    await seededStaff(staff, lang, 'platform_admin');
    await staff.setExtraHTTPHeaders({ 'accept-language': lang });
    expect((await staff.goto('/admin')).status()).toBe(200);
    const queueLink = staff.locator(`main nav a[href="${staffQueue}"]`);
    await expect(queueLink).toHaveText(lang === 'pl' ? 'Moderacja zgłoszeń' : 'Report moderation');
    await queueLink.click();
    await expect(staff).toHaveURL(new URL(staffQueue, origin).href);
    await expect(staff.locator(`main li:has(a[href="${staffQueue}/${saved.id}"])`)).toContainText(version);
    const legacyQueueEntry = staff.locator(`main li:has(a[href="${staffQueue}/${legacy.id}"])`);
    await expect(legacyQueueEntry).toContainText(unknown);
    await legacyQueueEntry.getByRole('link').click();
    await expect(staff.locator('main')).toContainText(unknown);
    await staff.goto(staffQueue);
    await staff.getByRole('link', { name: `Atlas · (${report.x}, ${report.y}, ${report.floor})`, exact: true }).click();
    const staffDetail = new URL(staff.url()).pathname;
    const id = staffDetail.split('/').at(-1);
    await expect(staff.locator('main')).toContainText(report.text);
    await expect(staff.locator('main')).toContainText(version);
    await expect(staff.locator('main')).not.toContainText(replacement);
    const moderation = 'form:has(input[value=moderate])';
    const statusOptions = staff.locator(`${moderation} select[name=status] option`);
    expect(await statusOptions.evaluateAll(options => options.map(option => option.value))).toEqual([
      'submitted', 'reviewing', 'actioned', 'rejected',
    ]);
    const outcome = 'Atlas landmark corrected <north of the bridge>.';
    const notes = 'Internal map review record.';
    await action(staff, moderation, {
      status: 'actioned', public_outcome: outcome, moderator_notes: notes,
    });
    await expect(staff).toHaveURL(new RegExp(`/${id}$`));
    await expect(staff.locator('main')).toContainText(outcome);
    await expect(statusOptions).toHaveCount(1);
    await expect(statusOptions.first()).toHaveAttribute('value', 'closed');

    if (info.project.use.viewport.width <= 960) {
      await page.locator('#portal-menu-toggle').click();
    }
    await page.locator('[data-account-link]').click();
    await page.locator(`#podglad-konta a[href="${history}"]`).click();
    await expect(page).toHaveURL(new URL(history, origin).href);
    const entry = page.locator(`main article:has(a[href="${history}/${id}"])`);
    await expect(entry).toContainText(lang === 'pl' ? 'Błąd mapy' : 'Map error');
    await expect(entry).toContainText(lang === 'pl' ? 'Rozwiązane' : 'Resolved');
    await expect(entry).toContainText(outcome);
    await expect(entry).toContainText(version);
    await expect(page.locator(`main article:has(a[href="${history}/${legacy.id}"])`)).toContainText(unknown);
    await entry.getByRole('link').click();
    await expect(page.locator('main')).toContainText(report.text);
    await expect(page.locator('main')).toContainText(version);
    await expect(page.locator('main')).not.toContainText(replacement);
    await expect(page.locator('main')).toContainText(outcome);
    await expect(page.locator('main')).not.toContainText(notes);
    for (const screen of [page, staff]) {
      expect(await screen.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(info.project.use.viewport.width);
    }

    const other = await otherContext.newPage();
    await seededStaff(other, lang, 'moderator');
    const refusal = await other.request.get(`${history}/${id}`);
    expect(refusal.status()).toBe(404);
    expect(await refusal.text()).not.toContain(outcome);
    expect((await other.goto('/admin')).status()).toBe(200);
    await expect(other.locator(`main nav a[href="${staffQueue}"]`)).toHaveCount(0);
    expect((await other.request.get(staffQueue)).status()).toBe(403);
    expect((await other.request.get(staffDetail)).status()).toBe(403);

    await action(staff, moderation, { status: 'closed', public_outcome: outcome, moderator_notes: notes });
    await expect(staff.locator('main')).toContainText(outcome);
    await expect(staff.locator(moderation)).toHaveCount(0);
    await expect(staff.locator('main')).toContainText(version);
    await page.goto(`${history}/${legacy.id}`);
    await expect(page.locator('main')).toContainText(unknown);
  } finally {
    try {
      if (replacement) {
        await query('UPDATE world_active_version SET version_id=$1 WHERE singleton AND version_id=$2', [version, replacement]);
        await query('DELETE FROM world_versions WHERE id=$1', [replacement]);
      }
    } finally {
      await Promise.all([staffContext.close(), otherContext.close()]);
    }
  }
}));

test('i18n-parity for the reports page', () => {
  for (const [directory, required] of [
    ['crates/support/src/reports', ['atlas', 'map-error', 'resolved', 'rejected', 'outcome']],
    ['templates/admin', ['reports']],
  ]) {
    const [en, pl] = ['en', 'pl'].map(lang => messages(directory, lang));
    expect(Object.keys(en).sort()).toEqual(Object.keys(pl).sort());
    for (const key of required) {
      expect(en[key]).toBeTruthy();
      expect(pl[key]).toBeTruthy();
    }
  }
});
