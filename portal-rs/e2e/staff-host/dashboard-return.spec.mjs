import { test, expect } from '../fixtures.mjs';
import { staffLogin } from '../staff-login.mjs';
import { submit, waitForLoginBudget } from '../helpers.mjs';
import { loginWithRecoveryCode, seedAccount } from '../staff-rbac-helpers.mjs';

test('the staff dashboard survives sign-in and MFA on a separate host', async ({ page, context }, { project }) => {
  const lang = project.metadata.locale;
  const { credentials, recoveryCodes } = await seedAccount(lang, 'moderator');
  await loginWithRecoveryCode(page, lang, credentials, recoveryCodes[0]);
  expect((await page.goto(`/${lang}/`)).status()).toBe(200);

  const publicOrigin = new URL(page.url()).origin;
  const staffOrigin = new URL(`https://${process.env.OTERYN_ADMIN_HOST}`).origin;
  const dashboardUrl = `${staffOrigin}/admin`;
  expect(new URL(staffOrigin).hostname).not.toBe(new URL(publicOrigin).hostname);
  expect((await context.cookies(staffOrigin)).filter(cookie => cookie.name === '__Host-oteryn_session')).toHaveLength(0);

  const toggle = page.locator('#portal-menu-toggle');
  if (await toggle.isVisible()) await toggle.click();
  await page.locator('[data-account-link]').click();
  const dashboard = page.locator('#podglad-konta').getByRole('link', {
    name: lang === 'pl' ? 'Panel administracyjny' : 'Staff dashboard',
    exact: true,
  });
  await expect(dashboard).toHaveAttribute('href', dashboardUrl);
  await dashboard.click();
  await expect(page).toHaveURL(`${staffOrigin}${staffLogin('GET', '/admin')}`);
  await expect(page.locator('main form')).toHaveAttribute('action', `/${lang}/login`);
  const signInTitle = lang === 'pl' ? 'Logowanie do panelu administracyjnego' : 'Admin panel sign-in';
  await expect(page).toHaveTitle(`${signInTitle} · Oteryn`);
  await expect(page.getByRole('heading', { level: 1, name: signInTitle, exact: true })).toBeVisible();

  const otherLang = lang === 'pl' ? 'en' : 'pl';
  const destination = `/admin?lang=${lang}`;
  expect((await page.goto(`${staffOrigin}${destination}`)).status()).toBe(200);
  await expect(page).toHaveURL(`${staffOrigin}${staffLogin('GET', destination)}`);
  const otherSignIn = `/${otherLang}/login`;
  expect((await page.goto(`${staffOrigin}${otherSignIn}`)).status()).toBe(200);
  await expect(page).toHaveURL(`${staffOrigin}${otherSignIn}`);
  await expect(page.locator('main form')).toHaveAttribute('action', otherSignIn);

  await waitForLoginBudget();
  await submit(page, 'main form', credentials);
  await expect(page).toHaveURL(`${staffOrigin}/${otherLang}/mfa/challenge`);
  const navigation = page.waitForNavigation();
  await submit(page, 'form[action$="/mfa/challenge"]', { code: recoveryCodes[1] });
  const response = await navigation;
  expect(response.status()).toBe(200);
  await expect(page).toHaveURL(`${staffOrigin}${destination}`);
  const home = await page.request.get(`${staffOrigin}/${otherLang}/`, {maxRedirects: 0});
  expect(home.status()).toBe(303);
  expect(home.headers().location).toBe('/admin');
  expect((await page.goto(`${staffOrigin}/${otherLang}/`)).status()).toBe(200);
  await expect(page).toHaveURL(dashboardUrl);
  expect((await page.goto(`${publicOrigin}/${lang}/`)).status()).toBe(200);
  await expect(page.locator('[data-account-link]')).toBeAttached();
});
