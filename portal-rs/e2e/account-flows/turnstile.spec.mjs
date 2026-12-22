import { test, expect } from '../fixtures.mjs';
import { submit, waitForLoginBudget } from '../helpers.mjs';
import { cookie, expectSession, seedAccount } from '../security/auth-fixtures.mjs';
import { query } from '../staff-rbac-helpers.mjs';
import {
  expectResetMail, expectSignedIn, prepareRegistration, resetState, route, verifyRegistration,
} from './helpers.mjs';

const mode = process.env.PORTAL_E2E_ACCOUNT_TURNSTILE ?? 'off';
if (!['off', 'pass', 'fail'].includes(mode)) {
  throw new Error('Start the account harness with PORTAL_E2E_ACCOUNT_TURNSTILE=off, pass or fail');
}

test.use({ trace: 'off', screenshot: 'off' });

async function checkWidget(page) {
  const widget = page.locator('main form .cf-turnstile');
  const token = page.locator('main form input[name="cf-turnstile-response"]');
  const script = page.locator('script[src^="https://challenges.cloudflare.com/turnstile/"]');
  if (mode === 'off') {
    await expect(widget).toHaveCount(0);
    await expect(token).toHaveCount(0);
    await expect(script).toHaveCount(0);
    return;
  }
  await expect(script).toHaveCount(1);
  await expect(widget).toHaveAttribute('data-sitekey', '1x00000000000000000000AA');
  await expect(widget).toBeVisible({ timeout: 20_000 });
  await expect(token).toHaveValue(/\S/, { timeout: 20_000 });
}

async function expectRefusal(page, lang, path) {
  await expect(page).toHaveURL(route(lang, path));
  await expect(page.locator('main [role=alert]')).toHaveText(lang === 'pl'
    ? 'Ukończ weryfikację bezpieczeństwa i wyślij formularz ponownie.'
    : 'Complete the security check and submit the form again.');
}

async function expectNoMail(page, email) {
  const messages = await (await page.request.get('/__mail')).json();
  expect(messages.some(message => message.to.includes(email))).toBe(false);
}

test.describe(`Turnstile ${mode}`, () => {
  test('login verifies the widget and applies the configured outcome', async ({ page }, info) => {
    const lang = info.project.metadata.locale;
    const account = await seedAccount(lang);
    await waitForLoginBudget();
    await page.goto(`/${lang}/login`);
    await checkWidget(page);
    await submit(page, 'main form', { email: account.email, password: account.password });
    if (mode === 'fail') {
      await expectRefusal(page, lang, 'login');
      await expectSession(await cookie(page.context()), null);
      expect(await query('SELECT 1 FROM web_sessions WHERE account_id=$1', [account.id])).toEqual([]);
    } else {
      await expectSignedIn(page, lang, account);
    }
  });

  test('signup verifies the widget before creating an account and sending mail', async ({ page }, info) => {
    test.setTimeout(200_000);
    const lang = info.project.metadata.locale;
    const { account, fields } = await prepareRegistration(page, lang);
    await checkWidget(page);
    await submit(page, 'main form', fields);
    if (mode === 'fail') {
      await expectRefusal(page, lang, 'register');
      expect(await query('SELECT id FROM accounts WHERE email=$1', [account.email])).toEqual([]);
      await expectNoMail(page, account.email);
    } else {
      // The form keeps an empty alert for its proof-of-work errors until it navigates.
      await expect(page).toHaveURL(route(lang, 'register/check-inbox'), { timeout: 90_000 });
      await expect(page.locator('main [role=alert]')).toHaveCount(0);
      await verifyRegistration(page, lang, account);
    }
  });

  test('forgot password verifies the widget before issuing a reset and sending mail', async ({ page }, info) => {
    const lang = info.project.metadata.locale;
    const account = await seedAccount(lang);
    await page.goto(`/${lang}/forgot-password`);
    await checkWidget(page);
    await submit(page, 'main form', { email: account.email });
    if (mode === 'fail') {
      await expectRefusal(page, lang, 'forgot-password');
      expect(await query('SELECT 1 FROM account_password_resets WHERE account_id=$1', [account.id])).toEqual([]);
      await expectNoMail(page, account.email);
    } else {
      await expectResetMail(page, lang, account);
      expect(await resetState(account)).toMatchObject({ live: true, used_at: null });
    }
  });
});
