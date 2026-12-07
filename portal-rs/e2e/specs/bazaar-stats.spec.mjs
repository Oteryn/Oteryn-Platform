import { test, expect } from '../fixtures.mjs';

test('Bazaar reports handle missing projections in each public form', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const base = `/${lang}/bazaar/stats`;
  const unavailable = lang === 'pl' ? 'Dane niedostępne' : 'Data unavailable';
  const lastUpdate = lang === 'pl' ? 'Ostatnia aktualizacja' : 'Last update';
  const first = '0192a000-0000-7000-8000-000000000012';
  const other = '0192a000-0000-7000-8000-000000000013';

  await page.goto(`/${lang}/bazaar/history`);
  await page.locator(`a[href="${base}"]`).click();
  await expect(page).toHaveURL(new RegExp(`${base}$`));

  for (const [suffix, fields] of [
    ['', { world: first }],
    ['/estimate', { listing: first }],
    ['/compare', { left: first, right: other }],
  ]) {
    const route = base + suffix;
    if (suffix) await page.locator(`a[href="${route}"]`).click();
    const form = page.locator('main form');
    for (const [field, value] of Object.entries(fields)) {
      await form.locator(`[name="${field}"]`).fill(value);
    }
    const response = page.waitForResponse(response =>
      new URL(response.url()).pathname === route && response.request().isNavigationRequest(),
    );
    await form.getByRole('button').click();
    const submitted = await response;
    expect(submitted.status()).toBe(200);
    // The portal announcements layer sets this header on decorated HTML.
    expect(submitted.headers()['cache-control']).toBe('no-store, max-age=0');
    await expect(page.getByRole('status')).toHaveText(unavailable);
    await expect(page.locator('main')).toContainText(lastUpdate);
    await expect(page.locator('html')).toHaveAttribute('lang', lang);
  }
});
