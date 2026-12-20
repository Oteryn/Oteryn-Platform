import { TOTP, URI } from 'otpauth';
import { setTimeout as delay } from 'node:timers/promises';
import { atPath, expect, submit, test, visit } from './fixtures.mjs';
import { copy, login, logout, verifiedLogin } from './identity.mjs';

const stepMs = 30_000;

async function usableStep(after = 0) {
  const now = Date.now();
  const step = Math.floor(now / stepMs);
  if (step > after && now % stepMs < 25_000) return step;
  const next = Math.max(step, after) + 1;
  await delay(next * stepMs - now + 500);
  return Math.floor(Date.now() / stepMs);
}

async function enroll(page, lang, account, mail) {
  await verifiedLogin(page, lang, account, mail);
  await visit(page, `/${lang}/mfa`);
  await submit(page, `/${lang}/mfa/enroll`, 200, { password: account.password });
  const secret = (await page.locator('main .op-prose').innerText()).trim();
  const authenticator = secret.startsWith('otpauth:')
    ? URI.parse(secret)
    : new TOTP({ secret, algorithm: 'SHA1', digits: 6, period: 30 });
  const step = await usableStep();
  await submit(page, `/${lang}/mfa/confirm`, 200, { password: account.password, code: authenticator.generate({ timestamp: step * stepMs }) });
  const codes = page.locator('textarea[readonly]');
  await expect(codes.first(), 'MFA confirmation displays recovery codes').toBeVisible();
  return { authenticator, step, recovery: (await codes.first().inputValue()).trim() };
}

async function challenge(page, lang, code, accepted) {
  const path = `/${lang}/mfa/challenge`;
  await submit(page, path, 302, { code }, 'main form[action$="/mfa/challenge"]');
  await atPath(page, accepted ? `/${lang}/` : path);
  if (accepted) {
    await visit(page, `/${lang}/account`);
  } else {
    await expect(page.locator('main [role=alert]'), `POST ${path} generic refusal`).toHaveText(copy[lang].loginError);
  }
}

test('4.1 TOTP enrollment and an authenticator challenge grant account access', { tag: '@mail' }, async ({ mail, page, lang, account }) => {
  const { authenticator, step } = await enroll(page, lang, account, mail);
  await login(page, lang, account, 'mfa/challenge');
  const next = await usableStep(step);
  await challenge(page, lang, authenticator.generate({ timestamp: next * stepMs }), true);
});

test('4.2 A wrong authenticator code is refused', { tag: '@mail' }, async ({ mail, page, lang, account }) => {
  const { authenticator } = await enroll(page, lang, account, mail);
  await login(page, lang, account, 'mfa/challenge');
  const step = await usableStep();
  const nearby = new Set([-2, -1, 0, 1, 2].map(offset => authenticator.generate({ timestamp: (step + offset) * stepMs })));
  const wrong = ['000000', '111111', '222222', '333333', '444444', '555555'].find(code => !nearby.has(code));
  await challenge(page, lang, wrong, false);
});

test('4.3 A recovery code grants access once and fails on reuse', { tag: '@mail' }, async ({ mail, page, lang, account }) => {
  const { recovery } = await enroll(page, lang, account, mail);
  await login(page, lang, account, 'mfa/challenge');
  await challenge(page, lang, recovery, true);
  await logout(page, lang);
  await login(page, lang, account, 'mfa/challenge');
  await challenge(page, lang, recovery, false);
});
