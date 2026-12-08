import { test, expect } from '../fixtures.mjs';
import { login } from '../helpers.mjs';
import { seedAccount } from '../security/auth-fixtures.mjs';

test('account security collects the owner’s security and privacy actions', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const prefix = `/${lang}`;
  const security = `${prefix}/account/security`;
  const title = lang === 'pl' ? 'Bezpieczeństwo i prywatność' : 'Security and privacy';
  const navigation = page.locator('main').getByRole('navigation', { name: title, exact: true });

  await page.goto(security);
  await expect(navigation).toHaveCount(0);

  await login(page, lang, await seedAccount(lang));
  await page.goto(security);
  await expect(page.locator('html')).toHaveAttribute('lang', lang);
  await expect(navigation).toBeVisible();
  for (const path of [
    '/account/security/email',
    '/password/change',
    '/forgot-password',
    '/mfa',
    '/mfa#recovery-codes',
    '/account/passkeys/manage',
    '/account/sessions',
    '/mfa#remembered-devices',
    '/account/security/native-devices',
    '/account/privacy',
    '/account/privacy/export?start=true',
    '/account/privacy/delete',
  ]) {
    await expect(navigation.locator(`a[href="${prefix}${path}"]`)).toBeVisible();
  }
  const browsers = lang === 'pl' ? 'Zapamiętane przeglądarki' : 'Remembered browsers';
  const native = lang === 'pl' ? 'Zapamiętane urządzenia klienta gry' : 'Native remembered devices';
  await expect(navigation.getByRole('link', { name: browsers, exact: true })).toBeVisible();
  await expect(navigation.getByRole('link', { name: native, exact: true })).toBeVisible();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);

  await navigation.locator(`a[href="${prefix}/mfa#recovery-codes"]`).click();
  await expect(page).toHaveURL(url => url.pathname === `${prefix}/mfa` && url.hash === '#recovery-codes');
  await expect(page.locator('#recovery-codes')).toBeVisible();
  await page.goBack();
  await navigation.locator(`a[href="${prefix}/account/security/email"]`).click();
  await expect(page).toHaveURL(url => url.pathname === `${prefix}/account/security/email`);
});
