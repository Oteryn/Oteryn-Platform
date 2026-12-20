import { test, expect } from '@playwright/test';
import { stagingFixture } from './gap-43-helpers.mjs';

// Storage states belong to staging and stay outside the repository. The staff
// fixtures have admin access with MFA, with and without marketplace permission.
test('players and staff can read Bazaar qualification and listing status', async ({ browser }, info) => {
  const fixture = stagingFixture();
  const { locale, viewport } = info.project.use;
  const pl = locale === 'pl';
  const publicPath = `/${locale}/bazaar/readiness`;
  const staffPath = `/admin/${locale}/bazaar/readiness`;
  const lookup = `${staffPath}?listing=${fixture.listing}`;
  const title = pl ? 'Gotowość bazaru' : 'Bazaar readiness';
  const pending = pl ? 'Kwalifikacja produkcyjna w toku' : 'Production qualification pending';
  const contexts = [];

  async function open(baseURL, storageState) {
    const context = await browser.newContext({ baseURL, storageState, locale, viewport });
    contexts.push(context);
    return context.newPage();
  }

  try {
    const player = await open(fixture.publicOrigin, fixture.playerState);
    await player.goto(`/${locale}/account/bazaar`);
    await player.locator(`main a[href="${publicPath}"], header a[href="${publicPath}"]`).click();
    await expect(player).toHaveURL(new URL(publicPath, fixture.publicOrigin).href);
    await expect(player.getByRole('heading', { name: title, exact: true })).toBeVisible();
    await expect(player.getByRole('heading', { name: pending, exact: true })).toBeVisible();
    await expect(player.locator('main form')).toHaveCount(0);
    expect(await player.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(viewport.width);

    const denied = await open(fixture.staffOrigin, fixture.deniedState);
    expect((await denied.goto(`/admin?lang=${locale}`)).status()).toBe(200);
    await expect(denied.locator(`main nav a[href="${staffPath}"]`)).toHaveCount(0);
    expect((await denied.request.get(lookup, { maxRedirects: 0 })).status()).toBe(403);

    const staff = await open(fixture.staffOrigin, fixture.staffState);
    await staff.goto(`/admin?lang=${locale}`);
    await staff.locator(`main nav a[href="${staffPath}"]`).click();
    await expect(staff.getByRole('heading', { name: title, exact: true })).toBeVisible();
    await staff.locator('input[name=listing]').fill(fixture.listing);
    await staff.locator('main form button').click();
    await expect(staff).toHaveURL(new URL(lookup, fixture.staffOrigin).href);
    await expect(staff.locator('[data-listing-state]')).toHaveText(pl ? 'Szkic' : 'Draft');
    await expect(staff.locator('[data-settlement-state]')).toHaveText(pl ? 'Brak zapisu' : 'No record');
    expect(await staff.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(viewport.width);
    expect((await staff.request.get(`${staffPath}?listing=invalid`)).status()).toBe(422);
    expect((await staff.request.get(`${staffPath}?listing=${fixture.missingListing}`)).status()).toBe(404);
  } finally {
    await Promise.all(contexts.map(context => context.close()));
  }
});
