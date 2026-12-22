import { spawnSync } from 'node:child_process';
import path from 'node:path';
import { test, expect } from '../fixtures.mjs';
import { csrfRejected, login, password, pool } from '../helpers.mjs';
import { query } from '../staff-rbac-helpers.mjs';
import { messages } from '../public-depth-helpers.mjs';
import { paidTopup, seasonPassFixture, uuid7 } from '../staff-commerce-helpers.mjs';

test('season pass spends sandbox coins once and gives its Premium days once', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const pass = `/${lang}/pass`;
  const labels = messages('templates/pass', lang);
  const days = 7;
  const season = uuid7();
  const reward = uuid7();
  const account = { email: `pass-${uuid7()}@example.invalid`, password: password() };
  const buy = `${pass}/${season}/buy`;
  const claim = `${pass}/${season}/claim`;
  const binary = process.env.PORTAL_E2E_BINARY || path.resolve(
    process.env.CARGO_TARGET_DIR || '../target', 'debug/oteryn-portal',
  );
  const db = pool();
  try {
    const seed = spawnSync(binary, ['seed', 'account', JSON.stringify({
      ...account, locale: lang,
    })], {
      env: { ...process.env, OTERYN_ENV: 'testing', OTERYN_DATABASE_URL: process.env.PORTAL_E2E_DATABASE_URL || process.env.OTERYN_DATABASE_URL },
      encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'],
    });
    expect(seed.status, 'seed CLI creates the isolated player').toBe(0);
    const seeded = JSON.parse(seed.stdout);
    expect(seeded.status).toBe('active');
    await seasonPassFixture(db, async client => {
      await client.query(`INSERT INTO pass_seasons(id,starts_at,ends_at,price)
        VALUES ($1,statement_timestamp()-interval '1 day',statement_timestamp()+interval '41 days',100)`, [season]);
      await client.query(`INSERT INTO pass_challenges(id,season_id,source,metric,target,xp)
        VALUES ($1,$2,'journal','synthetic.challenge',1,1)`, [uuid7(), season]);
      await client.query(`INSERT INTO pass_rewards(id,season_id,track,xp,kind,grant_key,grant_revision,premium_days)
        VALUES ($1,$2,'paid',1,'PREMIUM_TIME','premium_time','1',$3)`, [reward, season, days]);
    });

    const anonymous = await page.request.get(pass, { maxRedirects: 0 });
    expect(anonymous.status()).toBe(303);
    expect(anonymous.headers().location).toBe(`/${lang}/login`);
    await login(page, lang, account);
    const sessionTimestamps = () => query(`SELECT last_seen_at::text, updated_at::text,
      idle_expires_at::text, absolute_expires_at::text FROM web_sessions WHERE account_id=$1`, [seeded.accountId]);
    const before = await sessionTimestamps();
    expect(before).toHaveLength(1);
    const writer = await db.connect();
    let committed = false;
    try {
      await writer.query('BEGIN');
      await writer.query(`UPDATE accounts
        SET email_change_blocked_until=clock_timestamp()+interval '1 hour' WHERE id=$1`, [seeded.accountId]);
      // The configured overview must read committed eligibility while the update holds a row lock.
      const overview = await page.goto(pass);
      expect(overview.status()).toBe(200);
      expect(overview.headers()['cache-control']).toBe('private, no-store');
      await writer.query('COMMIT');
      committed = true;
      expect((await page.request.get(pass)).status()).toBe(403);
    } finally {
      try {
        if (committed) {
          await writer.query('UPDATE accounts SET email_change_blocked_until=DEFAULT WHERE id=$1', [seeded.accountId]);
        } else {
          await writer.query('ROLLBACK');
        }
      } finally {
        writer.release();
      }
    }
    await expect(page.locator('html')).toHaveAttribute('lang', lang);
    // The exact reward is visible before the purchase.
    const rewardCard = page.locator('article').filter({ hasText: `${labels['premium-days']}: ${days}` });
    await expect(rewardCard).toHaveCount(1);
    await expect(rewardCard).toContainText(labels['paid-required']);
    expect(await query('SELECT season_id FROM pass_progress WHERE account_id=$1 AND season_id=$2',
      [seeded.accountId, season])).toEqual([]);
    expect(await sessionTimestamps()).toEqual(before);
    const form = page.locator(`form[action="${buy}"]`);
    let operation = await form.locator('[name=operation]').inputValue();
    let csrf = await form.locator('[name=_csrf]').inputValue();
    const post = (target, payload) => page.request.post(target, {
      form: { _csrf: csrf, operation, ...payload },
      headers: { origin: new URL(page.url()).origin },
      maxRedirects: 0,
    });
    await csrfRejected(page, buy, { operation });
    expect((await post(buy, { operation: 'invalid' })).status()).toBe(422);
    expect((await post(buy, { price: '1' })).status()).toBe(422);
    expect((await post(buy, {})).status()).toBe(403);
    expect(await query('SELECT id FROM wallet_operations WHERE id=$1', [operation])).toEqual([]);
    // Points alone do not open a paid reward.
    await db.query('INSERT INTO pass_progress(account_id,season_id,xp) VALUES ($1,$2,1)', [seeded.accountId, season]);
    expect((await post(claim, { operation: uuid7(), reward })).status()).toBe(403);
    await db.query('DELETE FROM pass_progress WHERE account_id=$1 AND season_id=$2', [seeded.accountId, season]);

    const funding = await paidTopup(page, lang, db);
    expect(funding.coins).toBe('1234');
    expect((await page.goto(pass)).status()).toBe(200);
    operation = await form.locator('[name=operation]').inputValue();
    csrf = await form.locator('[name=_csrf]').inputValue();
    // A season with a reward that cannot be delivered is not sold.
    const cosmetic = uuid7();
    await seasonPassFixture(db, client => client.query(`INSERT INTO pass_rewards(id,season_id,track,xp,grant_key,grant_revision)
      VALUES ($1,$2,'free',1,'synthetic.frame','1')`, [cosmetic, season]));
    const refused = await post(buy, {});
    expect(refused.status()).toBe(409);
    expect(await refused.text()).toContain(labels['rewards-unavailable']);
    expect(await query('SELECT id FROM wallet_operations WHERE id=$1', [operation])).toEqual([]);
    await seasonPassFixture(db, client => client.query('DELETE FROM pass_rewards WHERE id=$1', [cosmetic]));
    await expect(form).toHaveAttribute('method', 'post');
    const buyUrl = new URL(buy, page.url()).href;
    const [first] = await Promise.all([
      page.waitForResponse(response => response.url() === buyUrl && response.request().method() === 'POST'),
      form.getByRole('button', { name: lang === 'pl' ? 'Kup ścieżkę płatną' : 'Buy paid track', exact: true }).click(),
    ]);
    expect(first.status()).toBe(303);
    expect(first.headers().location).toBe(pass);
    await expect(page).toHaveURL(new URL(pass, buyUrl).href);
    expect((await post(buy, {})).status()).toBe(303);
    expect((await post(buy, { operation: uuid7() })).status()).toBe(409);
    expect((await post(`${pass}/${uuid7()}/buy`, {})).status()).toBe(409);
    expect((await post(claim, { operation: uuid7(), reward })).status()).toBe(403);
    expect((await page.goto(pass)).status()).toBe(200);
    await expect(form).toHaveCount(0);
    await expect(page.locator('form[action$="/claim"]')).toHaveCount(0);

    expect(await query(`SELECT paid,purchase_key,xp FROM pass_progress
      WHERE account_id=$1 AND season_id=$2`, [seeded.accountId, season]))
      .toEqual([{ paid: true, purchase_key: operation, xp: '0' }]);
    expect(await query(`SELECT SUM(e.available_delta)::bigint AS ledger,
      COUNT(*) FILTER (WHERE o.kind='pass_purchase' AND o.id=$2)::int AS debits
      FROM wallet_entries e
      JOIN wallet_operations o ON o.id=e.operation_id
      WHERE e.account_id=$1`, [seeded.accountId, operation]))
      .toEqual([{ ledger: '1134', debits: 1 }]);
    expect(await query("SELECT target,after->>'available' AS available FROM audit_log WHERE action='pass.purchase.debited' AND request_id=$1", [operation]))
      .toEqual([{ target: seeded.accountId, available: '1134' }]);
    expect(await query('SELECT id FROM pass_claims WHERE season_id=$1', [season])).toEqual([]);

    // The journal challenge has no accepted Game source yet, so the points come from the fixture.
    await db.query('UPDATE pass_progress SET xp=1 WHERE account_id=$1 AND season_id=$2', [seeded.accountId, season]);
    await page.goto(pass);
    const claimForm = page.locator(`form[action="${claim}"]`);
    const claimed = await claimForm.locator('[name=operation]').inputValue();
    await csrfRejected(page, claim, { operation: claimed, reward });
    expect((await post(claim, { operation: claimed, reward: 'invalid' })).status()).toBe(422);
    const [granted] = await Promise.all([
      page.waitForResponse(response => response.url() === new URL(claim, buyUrl).href && response.request().method() === 'POST'),
      claimForm.getByRole('button', { name: `${labels.claim}: ${labels['premium-days']}: ${days}`, exact: true }).click(),
    ]);
    expect(granted.status()).toBe(303);
    await expect(rewardCard).toContainText(labels['premium-added']);
    await expect(claimForm).toHaveCount(0);
    expect((await post(claim, { operation: claimed, reward })).status()).toBe(303);
    expect((await post(claim, { operation: uuid7(), reward })).status()).toBe(409);
    expect(await query('SELECT id,reward_id FROM pass_claims WHERE season_id=$1', [season]))
      .toEqual([{ id: claimed, reward_id: reward }]);
    // The Game Premium snapshot reads this ledger.
    expect(await query(`SELECT l.request_id=c.delivery_id AS linked,
      (EXTRACT(EPOCH FROM l.effective_until-l.effective_from)/86400)::int AS days
      FROM premium_ledger l JOIN pass_claims c ON c.account_id=l.account_id
      WHERE l.account_id=$1`, [seeded.accountId])).toEqual([{ linked: true, days }]);
  } finally {
    await db.query('DELETE FROM pass_claims WHERE season_id=$1', [season]);
    await db.query('DELETE FROM pass_progress WHERE season_id=$1', [season]);
    await seasonPassFixture(db, async client => {
      await client.query('DELETE FROM pass_rewards WHERE season_id=$1', [season]);
      await client.query('DELETE FROM pass_challenges WHERE season_id=$1', [season]);
      await client.query('DELETE FROM pass_seasons WHERE id=$1', [season]);
    });
    await db.end();
  }
});
