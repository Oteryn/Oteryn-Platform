import { expect, test } from '../fixtures.mjs';
import { login } from '../helpers.mjs';
import { seedAccount } from '../security/auth-fixtures.mjs';
import { query } from '../staff-rbac-helpers.mjs';
import { enqueue, waitForJob } from '../worker-jobs/worker.mjs';
import { actionForm, sandboxOrder, value } from './helpers.mjs';

test('the expiry worker cancels an unpaid order past 24 hours and leaves a younger order payable', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const pl = lang === 'pl';
  const buyer = await seedAccount(lang);
  await login(page, lang, buyer);
  const older = await sandboxOrder(page, lang, buyer.id);
  const younger = await sandboxOrder(page, lang, buyer.id);

  expect(await query(
    `UPDATE coin_purchase_orders
     SET created_at = clock_timestamp() - CASE WHEN id=$1 THEN interval '24 hours 1 minute' ELSE interval '23 hours' END
     WHERE id IN ($1,$2) AND payer_account_id=$3 RETURNING id`,
    [older.order, younger.order, buyer.id],
  )).toEqual(expect.arrayContaining([{ id: older.order }, { id: younger.order }]));

  const job = await enqueue('payments.coin_order_expiry');
  await waitForJob(job, 'done', 1);
  expect(await query(
    `SELECT o.state,o.code,o.cancelled_at,o.checkout_url,o.receipt_id,i.state AS intent_state
     FROM coin_purchase_orders o JOIN payment_intents i ON i.id=o.payment_intent_id WHERE o.id=$1`,
    [older.order],
  )).toEqual([{
    state: 'failed', code: 'COIN_ORDER_CANCELLED', cancelled_at: expect.any(Date),
    checkout_url: null, receipt_id: null, intent_state: 'failed',
  }]);
  expect(await query(
    `SELECT actor,after FROM audit_log WHERE target=$1 AND action='coin_purchase.cancelled'`, [older.order],
  )).toEqual([{ actor: null, after: { reason: 'unpaid_24h', provider_session_expired: false } }]);
  expect(await query('SELECT operation_id FROM wallet_entries WHERE account_id=$1', [buyer.id])).toEqual([]);

  await page.goto(older.url);
  const cancelled = pl ? 'Anulowano po 24 godzinach bez płatności' : 'Cancelled after 24 hours without payment';
  await expect(page.locator('[data-payment-state]')).toHaveText(cancelled);
  await expect(page.locator(actionForm('pay'))).toHaveCount(0);
  await page.goto(`/${lang}/panel/payments/coin-checkout`);
  const row = page.locator('article').filter({ has: page.locator(`a[href="/native-account/coin-checkout/${older.order}?lang=${lang}"]`) });
  await expect(value(row, 'Status')).toHaveText(cancelled);
  await page.goto(younger.url);
  await expect(page.locator('[data-payment-state]')).toHaveText(pl ? 'Oczekuje na płatność' : 'Awaiting payment');
  await expect(page.locator(actionForm('pay'))).toBeVisible();
  expect(await query(
    `SELECT o.cancelled_at,i.state FROM coin_purchase_orders o
     JOIN payment_intents i ON i.id=o.payment_intent_id WHERE o.id=$1`, [younger.order],
  )).toEqual([{ cancelled_at: null, state: 'pending' }]);
});
