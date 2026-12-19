import { randomUUID } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import { TOTP } from 'otpauth';
import { test, expect } from '../fixtures.mjs';
import { csrfRejected, login, logout, mailLink, password, seedPasswordRange, submit } from '../helpers.mjs';
import { cookie, deviceCookie, expectSession, hash, otherBrowser } from '../security/auth-fixtures.mjs';
import { freshTotpCode, query } from '../staff-rbac-helpers.mjs';
import {
  challenge, enableSudo, expectResetRefused, expectSignedIn, finishChallenge,
  passwordFields, registerAndVerify, requestReset, resetState, route, submitReset,
  waitForAccountLoginBudget, wrongTotp,
} from './helpers.mjs';

test.use({ trace: 'off', screenshot: 'off' });

test('verified account lifecycle from signup to personal data download', async ({ page, context, browser }, info) => {
  test.setTimeout(300_000); // Real TOTP, login quota and e-mail worker schedules.
  const lang = info.project.metadata.locale;
  const account = await test.step('Register and verify using the link delivered by SMTP', () =>
    registerAndVerify(page, lang));

  const readSessions = () => query('SELECT 1 FROM web_sessions WHERE account_id=$1', [account.id]);
  async function rejectPassword(email, rejected) {
    await login(page, lang, { email, password: rejected });
    await expect(page).toHaveURL(route(lang, 'login'));
    await expect(page.locator('main [role=alert]')).toBeVisible();
    expect(await readSessions()).toHaveLength(0);
  }

  const signedIn = await test.step('Refuse a wrong password and sign in with the verified account', async () => {
    await rejectPassword(account.email, password());
    await login(page, lang, account);
    return expectSignedIn(page, lang, account);
  });

  const { totp, recoveryCodes } = await test.step('Enroll an authenticator and require MFA on the next login', async () => {
    await page.goto(`/${lang}/mfa`);
    await submit(page, 'main form[action$="/mfa/enroll"]', { password: account.password });
    const secret = (await page.locator('main .op-prose').innerText()).trim();
    account.totpSecret = secret.trim();
    const totp = new TOTP({ secret: account.totpSecret, algorithm: 'SHA1', digits: 6, period: 30 });
    await submit(page, 'main form[action$="/mfa/confirm"]', { password: account.password, code: totp.generate() });
    const codes = page.locator('main textarea[readonly]');
    await expect(codes).toHaveCount(8);
    expect(await query(`
      SELECT a.login_mfa_required, m.confirmed FROM accounts a
      JOIN account_mfa_totp m ON m.account_id=a.id WHERE a.id=$1
    `, [account.id])).toEqual([{ login_mfa_required: true, confirmed: true }]);
    await expectSession(signedIn);
    const recoveryCodes = await codes.allTextContents();
    await page.goto(`/${lang}/account/sessions`);
    await expect(page).toHaveURL(route(lang, 'login'));
    await expect(page.locator('main form input[name=password]')).toBeVisible();
    return { totp, recoveryCodes };
  });

  const rememberedSession = await test.step('Refuse a wrong TOTP, then sign in and remember the browser', async () => {
    await login(page, lang, account);
    const pending = await cookie(context);
    await expect(page).toHaveURL(route(lang, 'mfa/challenge'));
    await expectSession(pending, null);
    const totpState = () => query('SELECT last_step FROM account_mfa_totp WHERE account_id=$1', [account.id]);
    const before = await totpState();
    await submit(page, challenge, { code: wrongTotp(totp), remember: true });
    await expect(page).toHaveURL(route(lang, 'mfa/challenge'));
    await expect(page.locator('main [role=alert]')).toBeVisible();
    await expectSession(await cookie(context), null);
    expect(await totpState()).toEqual(before);
    expect((await context.cookies()).some(entry => entry.name === deviceCookie)).toBe(false);

    await submit(page, challenge, { code: await freshTotpCode(account), remember: true });
    const signedInWithMfa = await expectSignedIn(page, lang, account);
    await expectSession(pending);
    const device = await cookie(context, deviceCookie);

    await logout(page, lang);
    await expectSession(signedInWithMfa);
    await page.goto(`/${lang}/account/sessions`);
    await expect(page).toHaveURL(route(lang, 'login'));
    await expect(page.locator('main form input[name=password]')).toBeVisible();
    expect(await cookie(context, deviceCookie) === device, 'logout preserved the remembered device').toBe(true);

    await login(page, lang, account);
    const remembered = await expectSignedIn(page, lang, account);
    const replacement = await cookie(context, deviceCookie);
    expect(replacement !== device, 'remembered-device login rotated its cookie').toBe(true);
    const devices = await query(`
      SELECT token_hash FROM account_mfa_tokens WHERE account_id=$1 AND purpose='trusted'
    `, [account.id]);
    expect(devices).toHaveLength(1);
    expect(devices[0].token_hash.equals(hash(replacement)), 'the replacement device is registered').toBe(true);
    return remembered;
  });

  const resetPassword = await test.step('Reset through mail, revoke both active sessions, and reject link reuse', async () => {
    const other = await otherBrowser(browser, info);
    const recovery = await otherBrowser(browser, info);
    try {
      const otherPage = await other.newPage();
      await login(otherPage, lang, account);
      const otherSession = await finishChallenge(otherPage, lang, account, recoveryCodes[0]);
      expect(await readSessions()).toHaveLength(2);

      const recoveryPage = await recovery.newPage();
      const link = await requestReset(recoveryPage, lang, account);
      const before = await resetState(account);
      expect(before).toMatchObject({ live: true, used_at: null });
      const next = await seedPasswordRange('changed');
      const values = { email: account.email, ...passwordFields(next) };
      await recoveryPage.goto(link);
      const token = await recoveryPage.locator('main [name=token]').inputValue();
      expect(token === new URL(link).pathname.split('/').at(-1), 'the form contains the mailed token').toBe(true);
      await csrfRejected(recoveryPage, `/${lang}/reset-password`, { ...values, token });
      expect(await resetState(account)).toEqual(before);
      expect(await readSessions()).toHaveLength(2);

      await submit(recoveryPage, 'main form', values);
      await expect(recoveryPage).toHaveURL(route(lang, 'login'));
      const completed = await resetState(account);
      expect(completed.used_at).toBeInstanceOf(Date);
      expect(completed.password_hash !== before.password_hash, 'the password hash changed').toBe(true);
      await expectSession(rememberedSession);
      await expectSession(otherSession);
      expect(await readSessions()).toHaveLength(0);
      expect(await query(`
        SELECT 1 FROM account_mfa_tokens WHERE account_id=$1 AND purpose='trusted'
      `, [account.id])).toHaveLength(0);
      for (const screen of [page, otherPage]) {
        await screen.goto(`/${lang}/account/sessions`);
        await expect(screen).toHaveURL(route(lang, 'login'));
        await expect(screen.locator('main form input[name=password]')).toBeVisible();
      }

      const replay = await seedPasswordRange('replay');
      await submitReset(recoveryPage, link, { email: account.email, ...passwordFields(replay) });
      await expectResetRefused(recoveryPage, lang, link);
      expect(await resetState(account)).toEqual(completed);
      return next;
    } finally {
      await Promise.all([other.close(), recovery.close()]);
    }
  });

  const renewedCodes = [];
  const updated = await test.step('Change the primary e-mail through account settings and confirm by mail', async () => {
    await waitForAccountLoginBudget(account.email, 3);
    await rejectPassword(account.email, account.password);
    const recovered = { ...account, password: resetPassword, totpSecret: undefined };
    // The authenticator was confirmed minutes before the e-mailed reset, and no
    // second factor was older, so the reset removed it and its recovery codes.
    await login(page, lang, recovered);
    await expectSignedIn(page, lang, recovered);
    expect(await query(`
      SELECT a.login_mfa_required,
        (SELECT count(*)::int FROM account_mfa_totp m WHERE m.account_id=a.id) AS authenticators,
        (SELECT count(*)::int FROM account_recovery_codes c WHERE c.account_id=a.id) AS codes
      FROM accounts a WHERE a.id=$1
    `, [account.id])).toEqual([{ login_mfa_required: false, authenticators: 0, codes: 0 }]);

    // Enroll again; the next sign-in is challenged with the new authenticator.
    await page.goto(`/${lang}/mfa`);
    await submit(page, 'main form[action$="/mfa/enroll"]', { password: recovered.password });
    recovered.totpSecret = (await page.locator('main .op-prose').innerText()).trim();
    const renewed = new TOTP({ secret: recovered.totpSecret, algorithm: 'SHA1', digits: 6, period: 30 });
    await submit(page, 'main form[action$="/mfa/confirm"]', { password: recovered.password, code: renewed.generate() });
    const codes = page.locator('main textarea[readonly]');
    await expect(codes).toHaveCount(8);
    renewedCodes.push(...await codes.allTextContents());
    await login(page, lang, recovered);
    await finishChallenge(page, lang, recovered, renewedCodes[0]);

    // A confirmed recovery key permits immediate application after e-mail proof.
    await page.goto(`/${lang}/account/recovery-key`);
    await submit(page, 'main form', { current_password: recovered.password });
    const key = (await page.locator('main .op-code').innerText()).trim();
    await submit(page, 'main form', { current_password: recovered.password, recovery_key: key });
    expect(await query(`
      SELECT confirmed_at IS NOT NULL AS confirmed FROM account_recovery_keys WHERE account_id=$1
    `, [account.id])).toEqual([{ confirmed: true }]);

    const email = `lifecycle-new-${randomUUID()}@local.test`;
    await page.goto(`/${lang}/account/security/email`);
    await submit(page, 'main form', {
      email, email_confirmation: email, current_password: recovered.password, proof: key, recovery: true,
    });
    const link = await mailLink(page, email, /https:\/\/localhost:18443\/email-change\/confirm\/[a-f0-9]{64}/, 80_000);
    await mailLink(page, account.email, /https:\/\/localhost:18443\/email-change\/revert\/[a-f0-9]{64}/, 80_000);
    const changeState = () => query(`
      SELECT a.email, c.new_email, c.confirmed_at, c.applied_at, a.email_verified_at
      FROM accounts a JOIN account_email_changes c ON c.account_id=a.id
      WHERE a.id=$1 AND c.kind='primary'
    `, [account.id]);
    expect(await changeState()).toEqual([{
      email: account.email, new_email: email, confirmed_at: null, applied_at: null,
      email_verified_at: expect.any(Date),
    }]);

    await page.goto(link);
    await submit(page, 'main form');
    await expect(page).toHaveURL(/\/(?:pl|en)\/login$/);
    const [applied] = await changeState();
    expect(applied).toMatchObject({ email, new_email: email, confirmed_at: expect.any(Date), applied_at: expect.any(Date) });
    expect(applied.email_verified_at).toEqual(applied.applied_at);
    return { ...recovered, email };
  });

  const finalAccount = await test.step('Change the password in settings and sign in with the new credentials', async () => {
    await login(page, lang, updated);
    await finishChallenge(page, lang, updated, renewedCodes[1]);
    await enableSudo(page, lang, updated);
    await page.goto(`/${lang}/password/change`);
    const next = await seedPasswordRange('replay');
    const before = await query('SELECT password_hash FROM accounts WHERE id=$1', [account.id]);
    await submit(page, 'main form', { current_password: updated.password, ...passwordFields(next) });
    await expect(page).toHaveURL(/\/(?:pl\/|en\/)?login$/);
    expect(await readSessions()).toHaveLength(0);
    const after = await query('SELECT password_hash FROM accounts WHERE id=$1', [account.id]);
    expect(after[0].password_hash !== before[0].password_hash, 'the settings password change persisted').toBe(true);

    await rejectPassword(updated.email, updated.password);
    const final = { ...updated, password: next };
    await login(page, lang, final);
    await finishChallenge(page, lang, final, renewedCodes[2]);
    return final;
  });

  await test.step('Request and read the protected personal data download in the browser', async () => {
    await enableSudo(page, lang, finalAccount);
    const path = `/${lang}/account/privacy/export`;
    await page.goto(path);
    const form = page.locator('main form[method=post]');
    await expect(form).toBeVisible();
    const [download] = await Promise.all([
      page.waitForEvent('download'),
      submit(page, 'main form[method=post]'),
    ]);
    expect(download.suggestedFilename()).toBe('account-data.json');
    const data = JSON.parse(await readFile(await download.path(), 'utf8'));
    expect(data.account).toMatchObject({
      id: account.id, email: finalAccount.email, status: 'active', locale: lang,
    });
    expect(data.account.email_verified_at).toEqual(expect.any(String));
    expect(data.account).not.toHaveProperty('password_hash');
    await download.delete();
  });
});
