import { test, expect } from '../fixtures.mjs';
import { submit, waitForLoginBudget } from '../helpers.mjs';
import { loginWithRecoveryCode, query, seedAccount } from '../staff-rbac-helpers.mjs';

async function expectStaffSignIn(page, lang, action) {
  const title = lang === 'pl' ? 'Logowanie do panelu administracyjnego' : 'Admin panel sign-in';
  await expect(page.locator('html')).toHaveAttribute('lang', lang);
  await expect(page).toHaveTitle(`${title} · Oteryn`);
  await expect(page.getByRole('heading', { level: 1, name: title, exact: true })).toBeVisible();
  await expect(page.locator(`main form[action="${action}"]`)).toBeVisible();
  await expect(page.locator('header, nav, footer, a[href$="/register"], a[href$="/account/passkeys"]')).toHaveCount(0);
}

test('the staff dashboard survives sign-in and MFA on a separate host', async ({ page, context }, { project }) => {
  const lang = project.metadata.locale;
  const { accountId, credentials, recoveryCodes } = await seedAccount(lang, 'moderator');
  const remainingCodes = async () => {
    const [row] = await query('SELECT count(*)::int AS count FROM account_recovery_codes WHERE account_id=$1', [accountId]);
    return row.count;
  };
  await loginWithRecoveryCode(page, lang, credentials, recoveryCodes[0]);
  expect((await page.goto(`/${lang}/`)).status()).toBe(200);

  const publicOrigin = new URL(page.url()).origin;
  const staffOrigin = new URL(`https://${process.env.OTERYN_ADMIN_HOST}`).origin;
  const dashboardUrl = `${staffOrigin}/admin`;
  expect(new URL(staffOrigin).hostname).not.toBe(new URL(publicOrigin).hostname);
  expect((await context.cookies(staffOrigin)).filter(cookie => cookie.name === '__Host-oteryn_session')).toHaveLength(0);
  expect((await page.request.get(`${publicOrigin}/admin`, { maxRedirects: 0 })).status()).toBe(404);

  const toggle = page.locator('#portal-menu-toggle');
  if (await toggle.isVisible()) await toggle.click();
  await page.locator('[data-account-link]').click();
  const dashboard = page.locator('#podglad-konta').getByRole('link', {
    name: lang === 'pl' ? 'Panel administracyjny' : 'Staff dashboard',
    exact: true,
  });
  await expect(dashboard).toHaveAttribute('href', dashboardUrl);
  const dashboardRedirect = page.waitForResponse(response => response.url() === dashboardUrl);
  await dashboard.click();
  const redirect = await dashboardRedirect;
  expect(redirect.status()).toBe(303);
  const signIn = '/login?next=%2Fadmin';
  expect(redirect.headers().location).toBe(signIn);
  await expect(page).toHaveURL(`${staffOrigin}${signIn}`);
  await expectStaffSignIn(page, lang, `/${lang}${signIn}`);

  await waitForLoginBudget();
  await submit(page, 'main form', credentials);
  const challenge = `/${lang}/mfa/challenge`;
  await expect(page).toHaveURL(`${staffOrigin}${challenge}`);
  await expectStaffSignIn(page, lang, challenge);
  const challengeForm = `form[action="${challenge}"]`;
  await submit(page, challengeForm, { code: recoveryCodes[0] });
  await expect(page.locator('#mfa-error')).toBeVisible();
  await expect(page).toHaveURL(`${staffOrigin}${challenge}`);
  expect(await remainingCodes()).toBe(recoveryCodes.length - 1);

  const navigation = page.waitForNavigation();
  await submit(page, challengeForm, { code: recoveryCodes[1] });
  const response = await navigation;
  expect(response.status()).toBe(200);
  await expect(page).toHaveURL(dashboardUrl);
  await expect(page.locator('nav[data-panel="admin"]')).toBeVisible();
  expect((await page.reload()).status()).toBe(200);
  await expect(page).toHaveURL(dashboardUrl);
  expect(await remainingCodes()).toBe(recoveryCodes.length - 2);
  expect((await page.goto(`${publicOrigin}/${lang}/`)).status()).toBe(200);
  await expect(page.locator('[data-account-link]')).toBeAttached();
  await expect(page.locator('#podglad-konta [data-staff-dashboard]')).toHaveAttribute('href', dashboardUrl);
});
