import { createHash, randomUUID } from 'node:crypto';
import { expect } from '../fixtures.mjs';
import { mailLink, password, seedPasswordRange, submit } from '../helpers.mjs';
import { cookie, expectSession, hash } from '../security/auth-fixtures.mjs';
import { query } from '../staff-rbac-helpers.mjs';

export const challenge = 'main form[action$="/mfa/challenge"]';
export const route = (lang, path) => new RegExp(`/${lang}/${path}$`);

export async function registerAndVerify(page, lang) {
  const { account, fields } = await prepareRegistration(page, lang);
  await submit(page, 'main form', fields);
  return verifyRegistration(page, lang, account);
}

export async function prepareRegistration(page, lang) {
  const account = { email: `lifecycle-${randomUUID()}@local.test`, password: password() };
  await seedPasswordRange(account.password);
  await page.goto(`/${lang}/register`);
  await page.locator('[name=work_token]').waitFor({ state: 'attached' });
  // The stock launcher enables character creation on the registration form.
  const surname = randomUUID().slice(0, 8).replace(/\d/g, digit => 'ghijklmnop'[Number(digit)]);
  await page.locator('main [name=world]').selectOption({ label: 'Local Bazaar World' });
  await page.locator('main [name=sex]').selectOption('Female');
  await page.locator('main [name=vocation]').selectOption('Monk');
  const fields = {
    ...account, character_name: `Aldric ${surname}`,
    password_confirmation: account.password, terms: true, privacy: true,
  };
  return { account, fields };
}

export async function verifyRegistration(page, lang, account) {
  await expect(page).toHaveURL(route(lang, 'register/check-inbox'), { timeout: 90_000 });

  const state = () => query(
    'SELECT id, status, locale, email_verified_at FROM accounts WHERE email=$1', [account.email],
  );
  const [pending] = await state();
  expect(pending).toMatchObject({ status: 'pending_verification', locale: lang, email_verified_at: null });
  // The sink helper matches before and after decoding quoted-printable.
  const link = await mailLink(page, account.email,
    new RegExp(`https://localhost:18443/${lang}/verify-email\\?token=(?:3D)?[a-f0-9]{64}`));
  await page.goto(link);
  await expect(page.locator('main form[action*="/verify-email"]')).toBeVisible();
  expect(await state()).toEqual([pending]);
  await submit(page, 'main form[action*="/verify-email"]', {
    password: account.password, password_confirmation: account.password,
  });
  await expect(page.locator('main')).toContainText(lang === 'pl'
    ? 'Twój adres e-mail został zweryfikowany.'
    : 'Your e-mail has been verified.');
  expect(await state()).toEqual([{
    ...pending, status: 'active', email_verified_at: expect.any(Date),
  }]);
  return { ...account, id: pending.id };
}

export async function expectSignedIn(page, lang, account) {
  await expect(page).toHaveURL(route(lang, ''));
  const session = await cookie(page.context());
  await expectSession(session, account.id);
  return session;
}

export async function finishChallenge(page, lang, account, code) {
  await expect(page).toHaveURL(route(lang, 'mfa/challenge'));
  await expectSession(await cookie(page.context()), null);
  await submit(page, challenge, { code });
  return expectSignedIn(page, lang, account);
}

export async function freshTotp(totp, account) {
  const [{ last_step: lastStep }] = await query(
    'SELECT last_step FROM account_mfa_totp WHERE account_id=$1 AND confirmed', [account.id],
  );
  await expect.poll(() => Math.floor(Date.now() / (totp.period * 1000)), { timeout: 35_000 })
    .toBeGreaterThan(Number(lastStep));
  return totp.generate();
}

export function wrongTotp(totp) {
  const timestamp = Date.now();
  const nearby = new Set([-2, -1, 0, 1, 2].map(offset =>
    totp.generate({ timestamp: timestamp + offset * totp.period * 1000 })));
  return ['000000', '111111', '222222', '333333', '444444', '555555']
    .find(code => !nearby.has(code));
}

export async function waitForAccountLoginBudget(email, needed) {
  // The portal charges both the normalized e-mail and the source. The shared
  // login helper waits for the source; this waits for the account's real window.
  const policy = 'identity-login';
  const digest = createHash('sha256');
  for (const part of [policy, email.toLowerCase(), '127.0.0.1']) {
    const length = Buffer.alloc(8);
    length.writeBigUInt64BE(BigInt(Buffer.byteLength(part)));
    digest.update(length).update(part);
  }
  const key = digest.digest();
  await expect.poll(async () => (await query(`
    SELECT COALESCE(max(count),0)::int AS used FROM web_rate_limits
    WHERE limiter_name=$1 AND key_hash=$2 AND window_start=date_trunc('minute',clock_timestamp())
  `, [policy, key]))[0].used, { timeout: 65_000, intervals: [1000] }).toBeLessThanOrEqual(5 - needed);
}

export async function requestReset(page, lang, account) {
  await page.goto(`/${lang}/forgot-password`);
  await submit(page, 'main form', { email: account.email });
  return expectResetMail(page, lang, account);
}

export async function expectResetMail(page, lang, account) {
  await expect(page.locator('main [role=status]')).toHaveText(lang === 'pl'
    ? 'Jeśli konto z tym adresem istnieje, wysłaliśmy link do zresetowania hasła.'
    : 'If an account exists for that email, a password reset link has been sent.');
  return mailLink(page, account.email,
    new RegExp(`https://localhost:18443/${lang}/reset-password/[a-f0-9]{64}`));
}

export async function submitReset(page, link, values) {
  await page.goto(link);
  await submit(page, 'main form', values);
}

export async function expectResetRefused(page, lang, link) {
  expect(new URL(page.url()).pathname === new URL(link).pathname, 'the reset form was redisplayed').toBe(true);
  await expect(page.locator('main [role=alert]')).toHaveText(lang === 'pl'
    ? 'Link jest nieprawidłowy lub wygasł albo hasła nie są identyczne. W razie potrzeby poproś o nowy link.'
    : 'This password reset link is invalid or expired, or the passwords do not match. Request a new link if needed.');
}

export async function resetState(account) {
  const [row] = await query(`
    SELECT a.password_hash, r.used_at, r.expires_at, r.expires_at > clock_timestamp() AS live
    FROM accounts a JOIN account_password_resets r ON r.account_id=a.id WHERE a.id=$1
  `, [account.id]);
  expect(Boolean(row), 'database has the reset issued for this account').toBe(true);
  return row;
}

export const passwordFields = value => ({ password: value, password_confirmation: value });

export async function createAccountTicket(page, lang, subject, body) {
  await page.goto(`/${lang}/support/tickets/create`);
  await submit(page, 'main form', { subject, body });
  await expect(page).toHaveURL(route(lang, 'support/tickets/[a-f0-9-]+'));
  await expect(page.locator('main')).toContainText(body);
  return new URL(page.url()).pathname.split('/').at(-1);
}

export async function enableSudo(page, lang, account) {
  await page.goto(`/${lang}/account/sudo`);
  await submit(page, 'main form', { current_password: account.password });
  const [session] = await query(`
    SELECT account_id, sudo_until > clock_timestamp() AS recent FROM web_sessions
    WHERE id_hash=$1
  `, [hash(await cookie(page.context()))]);
  expect(session).toEqual({ account_id: account.id, recent: true });
}
