import { TOTP } from 'otpauth';
import { setTimeout as delay } from 'node:timers/promises';
import { expect } from '@playwright/test';
import { mailLink, password, safeForm, status, test, visit } from './helpers.mjs';

function totp(secret) {
  return new TOTP({ secret, algorithm: 'SHA1', digits: 6, period: 30 }).generate();
}

async function signIn(page, email, chosenPassword) {
  await visit(page, '/en/login', 200);
  await safeForm(page.locator('main form[action$="/login"]'), { email, password: chosenPassword });
}

async function staffSession(page, link, email) {
  const chosenPassword = password();
  try {
    const resetPage = await page.goto(link, { waitUntil: 'domcontentloaded' });
    if (resetPage.status() !== 200) throw new Error('Reset form unavailable.');
    const reset = page.locator('main form[action="/en/reset-password"], main form[action="/pl/reset-password"]');
    const [result] = await Promise.all([
      page.waitForResponse(response => response.request().method() === 'POST'
        && /\/(?:pl|en)\/reset-password$/.test(new URL(response.url()).pathname)),
      safeForm(reset, { email, password: chosenPassword, password_confirmation: chosenPassword }),
    ]);
    if (result.status() !== 303) throw new Error('Reset did not redirect to login.');
    if (!/\/(?:pl|en)\/login$/.test(new URL(page.url()).pathname)) throw new Error('Reset did not finish.');

    await signIn(page, email, chosenPassword);
    if (new URL(page.url()).pathname === '/en/mfa/challenge') {
      const secret = process.env.STAGING_EDITOR_TOTP_SECRET;
      if (!secret) throw new Error('The editor has MFA enrolled.');
      await safeForm(page.locator('main form[action="/en/mfa/challenge"]'), { code: totp(secret) });
      if (new URL(page.url()).pathname !== '/en/') throw new Error('MFA sign-in did not finish.');
      return;
    }
    if (new URL(page.url()).pathname !== '/en/') throw new Error('Staff sign-in did not finish.');

    await visit(page, '/en/mfa', 200);
    await safeForm(page.locator('main form[action="/en/mfa/enroll"]'), { password: chosenPassword });
    const secret = await page.locator('main .op-prose').innerText();
    await safeForm(page.locator('main form[action="/en/mfa/confirm"]'), { password: chosenPassword, code: totp(secret) });
    if (!await page.locator('main textarea[readonly]').count()) throw new Error('Enrollment did not finish.');

    // Confirmation can consume the current authenticator step.
    await delay(30_000 - (Date.now() % 30_000) + 1000);
    await signIn(page, email, chosenPassword);
    if (new URL(page.url()).pathname !== '/en/mfa/challenge') throw new Error('MFA challenge unavailable.');
    await safeForm(page.locator('main form[action="/en/mfa/challenge"]'), { code: totp(secret) });
    if (new URL(page.url()).pathname !== '/en/') throw new Error('MFA sign-in did not finish.');
  } catch {
    throw new Error('The browser did not complete editor recovery and MFA. Check the dedicated account and its configured authenticator.');
  }
}

test('Content editor recovery and CMS refusal on the public host', async ({ page, request }) => {
  const email = process.env.STAGING_EDITOR_EMAIL;
  if (!email) throw new Error('Set STAGING_EDITOR_EMAIL to a disposable staging editor account.');

  const requestedAt = Date.now() - 2000;
  await visit(page, '/en/forgot-password', 200, 'Reset password');
  await safeForm(page.locator('main form[action="/en/forgot-password"]'), { email });
  await expect(page.locator('main [role=status]')).toHaveText(
    'If an account exists for that email, a password reset link has been sent.',
  );
  const link = await mailLink(request, email, requestedAt, /Reset your Oteryn password|Zresetuj hasło do Oteryn/,
    /^\/(?:pl|en)\/reset-password\/[a-f0-9]+$/);
  expect(Boolean(link), 'editor reset mail delivered within 60 seconds').toBe(true);

  await staffSession(page, link, email);
  await visit(page, '/en/account', 200);
  for (const path of ['/admin', '/admin/news', '/admin/pages', '/admin/events',
    '/admin/announcements', '/admin/media', '/admin/wiki']) {
    await status(page.request, 'GET', path, 404);
  }
});
