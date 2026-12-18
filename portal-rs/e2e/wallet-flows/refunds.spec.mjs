import { expect, test } from '../fixtures.mjs';
import { csrfRejected, login, submit } from '../helpers.mjs';
import { otherBrowser, seedAccount } from '../security/auth-fixtures.mjs';
import { query, seededStaff } from '../staff-rbac-helpers.mjs';
import { actionForm, coins, ledgerEntry, sandboxTopUp, value, walletBalances } from './helpers.mjs';
import { seedCoins } from '../admin-wallet/seed.mjs';

const partial = 617;
const amount = 125;
const spent = 25;
const separateBalance = 100;
const reason = 'Return part of the unspent purchase balance.';
const spentMessage = {
  pl: 'Zwrot przekracza liczbę niewydanych monet z tego zakupu.',
  en: 'The refund exceeds the unspent coins from this purchase.',
};
const partialState = { pl: 'Zwrócono część płatności', en: 'Partially refunded' };
const refundJobs = order => query(
  "SELECT state FROM outbox WHERE kind='payments.coin_refund' AND idempotency_key=$1", [order],
);
const remaining = order => query('SELECT remaining FROM wallet_purchase_lots WHERE purchase_id=$1', [order]);

async function purchaseWithSpend(page, lang) {
  const player = await seedAccount(lang);
  await login(page, lang, player);
  const payment = await sandboxTopUp(page, lang, player.id);
  // Give the buyer enough total coins for a full refund, but keep 25 coins
  // spent from this purchase. Seed the historical debit and its lot allocation
  // together in the disposable database.
  await seedCoins(player, separateBalance);
  expect(await query(
    `WITH lot AS (
       UPDATE wallet_purchase_lots SET remaining=remaining-$3
       WHERE purchase_id=$1 AND account_id=$2 RETURNING purchase_id,account_id,remaining
     ), operation AS (
       INSERT INTO wallet_operations(id,kind,account_id,amount,reason)
       SELECT uuidv7(),'store_purchase',account_id,-$3::bigint,'wallet-refund-fixture' FROM lot RETURNING id,account_id
     ), debit AS (
       INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta)
       SELECT uuidv7(),id,account_id,-$3::bigint,0 FROM operation
     )
     INSERT INTO wallet_lot_allocations(operation_id,position,purchase_id,coins,was_pending)
     SELECT operation.id,1,lot.purchase_id,$3,true FROM operation CROSS JOIN lot
     RETURNING operation_id,coins`,
    [payment.order, player.id, spent],
  )).toEqual([{ operation_id: expect.any(String), coins: String(spent) }]);
  await page.goto(`/${lang}/shop/history`);
  await walletBalances(page, lang, separateBalance, coins - spent);
  return { payment, player };
}

async function expectRefused(order, request) {
  expect(await refundJobs(order)).toEqual([]);
  expect(await query('SELECT id FROM wallet_operations WHERE id=$1', [request])).toEqual([]);
  expect(await remaining(order)).toEqual([{ remaining: String(coins - spent) }]);
}

async function expectRefund(page, lang, player, payment, request) {
  await expect.poll(() => refundJobs(payment.order), { timeout: 20_000 }).toEqual([{ state: 'done' }]);
  expect(await query(
    `SELECT o.state,o.code,i.state AS intent_state FROM coin_purchase_orders o
     JOIN payment_intents i ON i.id=o.payment_intent_id WHERE o.id=$1`, [payment.order],
  )).toEqual([{ state: 'paid', code: 'COIN_ORDER_PARTIALLY_REFUNDED', intent_state: 'succeeded' }]);
  expect(await query(
    `SELECT after FROM audit_log WHERE target=$1 AND request_id=$2 AND action='coin_purchase.refund_dispatched'`,
    [payment.order, request],
  )).toEqual([{ after: {
    coins: partial, amount: { minor_units: amount, currency: 'PLN' },
    provider_reference: `refund:${payment.id}`, prior_capture_refunded_minor: 0,
  } }]);
  expect(await query(
    'SELECT coins,was_pending FROM wallet_lot_allocations WHERE purchase_id=$1 AND operation_id=$2',
    [payment.order, request],
  )).toEqual([{ coins: String(partial), was_pending: true }]);
  await ledgerEntry(player.id, request, 'adjustment', -partial);
  expect(await remaining(payment.order)).toEqual([{ remaining: String(coins - spent - partial) }]);

  await page.goto(payment.url);
  await expect(page.locator('[data-payment-state]')).toHaveText(partialState[lang]);
  await page.goto(`/${lang}/panel/payments`);
  const row = page.locator('main article').filter({ has: page.getByText(payment.id, { exact: true }) });
  await expect(value(row, 'Status')).toHaveText(partialState[lang]);
  await page.goto(`/${lang}/shop/history`);
  await walletBalances(page, lang, separateBalance, coins - spent - partial);
}

test('player checkout refuses spent purchase coins and refunds an unspent fraction', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const { payment, player } = await purchaseWithSpend(page, lang);
  await page.goto(payment.url);
  const selector = actionForm('refund');
  const form = page.locator(selector);
  const quantity = form.locator('[name=coins]');
  await expect(quantity).toHaveAttribute('max', String(coins - spent));
  await quantity.fill(String(coins));
  expect(await quantity.evaluate(input => input.validity.rangeOverflow)).toBe(true);
  await form.getByRole('button').click();
  await expect(form.locator('[name=coins]:user-invalid')).toBeVisible();
  await expect(page).toHaveURL(payment.url);

  // Send the same form data directly so the server checks the over-limit amount.
  const target = new URL(await form.getAttribute('action') || page.url(), page.url());
  const fields = await form.evaluate(form => Object.fromEntries(new FormData(form)));
  await csrfRejected(page, target.href, fields);
  const refused = await page.request.post(target.href, {
    form: fields, headers: { origin: target.origin }, maxRedirects: 0,
  });
  expect(refused.status()).toBe(409);
  expect(await refused.text()).toBe(spentMessage[lang]);
  await expectRefused(payment.order, fields.refund_request);

  await page.goto(payment.url);
  const accepted = await form.locator('[name=refund_request]').inputValue();
  await submit(page, selector, { coins: String(partial) });
  await expectRefund(page, lang, player, payment, accepted);
});

test('staff refunds refuse spent coins and dispatch a partial refund after second-person approval', async ({ page, browser }, info) => {
  const lang = info.project.metadata.locale;
  const { payment, player } = await purchaseWithSpend(page, lang);
  const requester = await otherBrowser(browser, info);
  const reviewer = await otherBrowser(browser, info);
  try {
    const requestPage = await requester.newPage();
    const reviewPage = await reviewer.newPage();
    const actor = await seededStaff(requestPage, lang, 'platform_admin');
    const approver = await seededStaff(reviewPage, lang, 'platform_admin');
    const form = 'form[action="/admin/commerce/refund-coins"]';
    const request = () => requestPage.locator(form).locator('[name=request_id]').inputValue();
    const fields = { target: payment.id, reason };
    await requestPage.goto('/admin/commerce');
    const refused = await request();
    await submit(requestPage, form, { ...fields, amount: String(coins) });
    await expect(requestPage.getByRole('heading', { level: 1 })).toHaveText(spentMessage[lang]);
    await expectRefused(payment.order, refused);
    const operation = id => query(
      'SELECT actor_id,approved_by,target_id,review,result FROM commerce_operations WHERE id=$1', [id],
    );
    expect(await operation(refused)).toEqual([]);

    await requestPage.goto('/admin/commerce');
    const accepted = await request();
    await submit(requestPage, form, { ...fields, amount: String(partial) });
    const approval = `form[action="/admin/commerce/approvals/${accepted}"]`;
    await expect(requestPage.locator(approval).getByRole('button')).toHaveCount(0);
    const pending = {
      actor_id: actor, approved_by: null, target_id: payment.id,
      review: { coins: partial, amount, currency: 'PLN' }, result: null,
    };
    expect(await operation(accepted)).toEqual([pending]);
    expect(await refundJobs(payment.order)).toEqual([]);

    await reviewPage.goto('/admin/commerce');
    await expect(reviewPage.locator(approval)).toContainText('1.25 PLN');
    await reviewPage.locator(approval).locator('select[name=reason]').selectOption('refund_verified');
    await submit(reviewPage, approval);
    await expect(reviewPage.locator(approval)).toHaveCount(0);
    expect(await operation(accepted)).toEqual([{
      ...pending, approved_by: approver,
      result: { intent: payment.id, queued: true, coins: partial, amount, currency: 'PLN' },
    }]);
    await expectRefund(page, lang, player, payment, accepted);
  } finally {
    await requester.close();
    await reviewer.close();
  }
});
