import { test, expect } from '../fixtures.mjs';
import { query, seededAccount, seededLogin, seededMfaAccount, seededSudo } from '../staff-rbac-helpers.mjs';

test.use({ trace: 'off', screenshot: 'off' });

for (const [method, seed] of [['password', seededAccount], ['password_totp', seededMfaAccount]]) {
  test(`player confirmation records ${method} on the rotated session`, async ({ page }, info) => {
    const lang = info.project.metadata.locale;
    const account = await seed(lang);
    await seededLogin(page, lang, account);
    const grants = () => query(`
      SELECT data->'sudo_proof'->>'method' AS method,
             data->'sudo_proof'->'verified_at' = to_jsonb(extract(epoch FROM sudo_until) - 900) AS timed
      FROM web_sessions WHERE account_id=$1 AND sudo_until>clock_timestamp()
    `, [account.id]);
    expect(await grants()).toEqual([]);
    await seededSudo(page, lang, account);
    expect(await grants()).toEqual([{ method, timed: true }]);
    expect((await page.goto(`/${lang}/mfa`)).status()).toBe(200);
  });
}
