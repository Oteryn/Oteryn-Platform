import { test, expect } from '../fixtures.mjs';
import { login, password, seedPasswordRange } from '../helpers.mjs';
import { expectSession, otherBrowser, seedAccount } from '../security/auth-fixtures.mjs';
import { query } from '../staff-rbac-helpers.mjs';
import {
  expectResetRefused, expectSignedIn, passwordFields, requestReset, resetState, submitReset,
} from './helpers.mjs';

test.use({ trace: 'off', screenshot: 'off' });

test('an expired reset link preserves the password and an existing browser session', async ({ page, browser }, info) => {
  const lang = info.project.metadata.locale;
  const account = await seedAccount(lang);
  await login(page, lang, account);
  const session = await expectSignedIn(page, lang, account);

  const recovery = await otherBrowser(browser, info);
  try {
    const recoveryPage = await recovery.newPage();
    const link = await requestReset(recoveryPage, lang, account);
    const issued = await resetState(account);
    expect(issued).toMatchObject({ live: true, used_at: null });

    // Advance only this fixture's mailed token into the past.
    expect(await query(`
      UPDATE account_password_resets SET expires_at=clock_timestamp()-interval '1 second'
      WHERE account_id=$1 AND used_at IS NULL RETURNING account_id
    `, [account.id])).toEqual([{ account_id: account.id }]);
    const expired = await resetState(account);
    expect(expired).toMatchObject({ live: false, used_at: null });
    expect(expired.expires_at < issued.expires_at).toBe(true);

    const next = password();
    await seedPasswordRange(next);
    await submitReset(recoveryPage, link, { email: account.email, ...passwordFields(next) });
    await expectResetRefused(recoveryPage, lang, link);
    expect(await resetState(account)).toEqual(expired);
    await expectSession(session, account.id);

    // The signed-in browser can still open and use its protected sessions page.
    await page.goto(`/${lang}/account/sessions`);
    await expect(page.locator('main form[action$="/others"]')).toBeVisible();
  } finally {
    await recovery.close();
  }
});
