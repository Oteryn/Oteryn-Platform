import { createHash, createHmac } from 'node:crypto';
import { expect } from '../fixtures.mjs';
import { login } from '../helpers.mjs';
import { seedAccount } from '../security/auth-fixtures.mjs';
import { query } from '../staff-rbac-helpers.mjs';
import { uuid7 } from '../staff-commerce-helpers.mjs';
import { coins, entry, ledgerEntry, minorUnits, sandboxPackage, value, walletBalances } from './helpers.mjs';
import { test } from './stripe-fixture.mjs';

const environment = 'stripe:testing';
const now = () => Math.floor(Date.now() / 1000);
const checkoutState = page => page.locator('[data-payment-state]');
const pending = { pl: 'Oczekuje na płatność', en: 'Awaiting payment' };
const paid = { pl: 'Opłacona', en: 'Paid' };
const returnPath = (order, lang) => `/native-account/coin-checkout/${order}?lang=${lang}&stripe_return=success`;

async function storedCheckout(stripe, player, { expiredKey = false } = {}) {
  const order = uuid7();
  const intent = uuid7();
  const suffix = order.replaceAll('-', '');
  const session = `cs_test_${suffix}`;
  const capture = `ch_${suffix}`;
  const paymentIntent = `pi_${suffix}`;
  const policy = {
    revision: 'v1:stripe-wallet-fixture', method_holds: {}, trust_age_days: 90,
    trust_purchases: 3, trusted_at_quote: false, trust_methods: [], stripe_merchant: stripe.merchant,
  };
  const checkout = new URL(`/native-account/coin-checkout/${order}`, stripe.origin).href;
  // Start at the persisted provider boundary. The fixture has a quote and a
  // checkout request, with or without a stored remote session response.
  expect(await query(
    `WITH quote AS (
       INSERT INTO coin_purchase_quotes
         (id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at,consumed_at,maturity_policy)
       VALUES(uuidv7(),$1,$2,$3,$4,'PLN',2,$5,now()+interval '2 minutes',now(),$6) RETURNING id
     ), purchase AS (
       INSERT INTO coin_purchase_orders
         (id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,exponent,
          environment,payment_intent_id,state,checkout_url,code,stripe_checkout_started_at)
       SELECT $7,$1,uuidv7(),id,$2,$3,$4,'PLN',2,$5,$8,'awaiting_payment',$9,'COIN_ORDER_AWAITING_PAYMENT',now()
         FROM quote RETURNING id
     ), binding AS (
       INSERT INTO stripe_checkouts(order_id,session_id,checkout_url)
       SELECT id,$10,CASE WHEN $10::text IS NOT NULL THEN 'https://checkout.stripe.com/c/pay/' || $10 END
         FROM purchase RETURNING order_id
     ), intent AS (
       INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
       SELECT $8,$1,'stripe',$10,$4,'PLN','pending' FROM binding WHERE $10::text IS NOT NULL
     )
     INSERT INTO stripe_checkout_requests
       (order_id,environment,merchant,request_key,minor_units,currency,request_body,status,created_at)
     SELECT order_id,$5,$11,$8,$4,'PLN',$12,
       CASE WHEN $10::text IS NULL THEN 'pending' ELSE 'bound' END,
       CASE WHEN $10::text IS NULL THEN now()-interval '23 hours 1 minute' ELSE now() END
       FROM binding RETURNING order_id`,
    [player.id, sandboxPackage, coins, minorUnits, environment, policy, order, intent, checkout,
      expiredKey ? null : session, stripe.merchant, new URLSearchParams({
        mode: 'payment', client_reference_id: order, 'line_items[0][price_data][unit_amount]': String(minorUnits),
      }).toString()],
  )).toEqual([{ order_id: order }]);
  return { order, intent, session, paymentIntent, capture };
}

function providerEvent(stripe, kind, object, created = now()) {
  const id = `evt_${uuid7().replaceAll('-', '')}`;
  const body = JSON.stringify({ id, type: kind, livemode: false, account: stripe.merchant, created, data: { object } });
  return { id, body };
}

async function deliver(page, stripe, event) {
  const timestamp = now();
  const signature = createHmac('sha256', stripe.secret).update(`${timestamp}.${event.body}`).digest('hex');
  const response = await page.request.post('/api/v1/payments/provider-webhook', {
    headers: { 'content-type': 'application/json', 'stripe-signature': `t=${timestamp},v1=${signature}` },
    data: event.body,
  });
  return response.json();
}

const outcome = event => query(
  'SELECT outcome FROM stripe_verified_events WHERE environment=$1 AND event_id=$2', [environment, event.id],
);
const sessionBinding = order => query(
  'SELECT session_id,payment_intent FROM stripe_checkouts WHERE order_id=$1', [order],
);

function completion(stripe, purchase) {
  return providerEvent(stripe, 'checkout.session.completed', {
    id: purchase.session, client_reference_id: purchase.order, metadata: { purchase_id: purchase.order },
    amount_total: minorUnits, currency: 'pln', payment_status: 'paid', payment_intent: purchase.paymentIntent,
  });
}

async function deliverCapture(page, stripe, purchase, capturedAt) {
  const event = providerEvent(stripe, 'charge.succeeded', {
    id: purchase.capture, payment_intent: purchase.paymentIntent, amount: minorUnits, amount_captured: minorUnits,
    currency: 'pln', captured: true, status: 'succeeded',
    payment_method_details: { type: 'card', card: { country: 'PL', three_d_secure: { result: 'authenticated' } } },
  }, capturedAt);
  expect(await deliver(page, stripe, event)).toMatchObject({ event_id: event.id, outcome: 'applied', replay: false });
  expect(await outcome(event)).toEqual([{ outcome: 'applied' }]);
}

test('Stripe sandbox recovers a deferred checkout completion and credits the buyer once', async ({ page, stripe }, info) => {
  const lang = info.project.metadata.locale;
  const player = await seedAccount(lang);
  const purchase = await storedCheckout(stripe, player);
  await login(page, lang, player);
  await page.goto(returnPath(purchase.order, lang));
  await expect(checkoutState(page)).toHaveText(pending[lang]);

  const event = completion(stripe, purchase);
  await deliver(page, stripe, event);
  expect(await query(
    "SELECT outcome,encode(body_sha256,'hex') AS digest FROM stripe_verified_events WHERE event_id=$1",
    [event.id],
  )).toEqual([{ outcome: 'pending', digest: createHash('sha256').update(event.body).digest('hex') }]);
  expect(await sessionBinding(purchase.order)).toEqual([{
    session_id: purchase.session, payment_intent: purchase.paymentIntent,
  }]);
  expect(await query('SELECT operation_id FROM wallet_entries WHERE account_id=$1', [player.id])).toEqual([]);

  // Supply retained capture evidence at the provider boundary. Only the real
  // worker can process the queued event and create the receipt and wallet credit.
  await query(
    `INSERT INTO stripe_capture_evidence(order_id,environment,merchant,capture_id,payment_intent,
       captured_at,method,market,authentication,minor_units,currency)
     VALUES($1,$2,$3,$4,$5,clock_timestamp(),'card','PL','3ds_authenticated',$6,'PLN')`,
    [purchase.order, environment, stripe.merchant, purchase.capture, purchase.paymentIntent, minorUnits],
  );
  await expect.poll(() => outcome(event), { timeout: 40_000 }).toEqual([{ outcome: 'applied' }]);
  const receipts = await query(
    `SELECT receipt_id,i.state FROM coin_purchase_orders o JOIN payment_intents i ON i.id=o.payment_intent_id
     WHERE o.id=$1 AND o.state='paid'`, [purchase.order],
  );
  expect(receipts).toEqual([{ receipt_id: expect.any(String), state: 'succeeded' }]);
  await ledgerEntry(player.id, purchase.intent, 'top_up', coins);
  await page.reload();
  await expect(checkoutState(page)).toHaveText(paid[lang]);

  expect(await deliver(page, stripe, event)).toMatchObject({ event_id: event.id, outcome: 'applied', replay: true });
  await ledgerEntry(player.id, purchase.intent, 'top_up', coins);
});

test('Stripe checkout recovery sends an expired provider creation key to staff review without a charge', async ({ page, stripe }, info) => {
  const lang = info.project.metadata.locale;
  const player = await seedAccount(lang);
  const purchase = await storedCheckout(stripe, player, { expiredKey: true });
  await expect.poll(() => query(
    `SELECT r.status,s.session_id,o.state,o.review_required,o.checkout_url,EXISTS(SELECT FROM payment_intents WHERE id=r.request_key) AS intent_exists
     FROM stripe_checkout_requests r JOIN stripe_checkouts s USING(order_id)
     JOIN coin_purchase_orders o ON o.id=r.order_id WHERE r.order_id=$1`, [purchase.order],
  ), { timeout: 20_000 }).toEqual([{
    status: 'review', session_id: null, state: 'processing', review_required: true,
    checkout_url: null, intent_exists: false,
  }]);
  expect(await query(
    "SELECT after FROM audit_log WHERE action='stripe.payment_review' AND target=$1", [purchase.order],
  )).toEqual([{ after: { reason: 'provider_key_expiring' } }]);
  await login(page, lang, player);
  for (const path of [returnPath(purchase.order, lang), `/native-account/coin-checkout/${purchase.order}?lang=${lang}`]) {
    await page.goto(path);
    await expect(page).toHaveURL(path);
    await expect(checkoutState(page)).toHaveText(lang === 'pl' ? 'W trakcie przetwarzania' : 'Processing');
    await expect(page.locator('[data-payment-review]')).toHaveText(lang === 'pl'
      ? 'To zamówienie wymaga sprawdzenia przez zespół.' : 'This order requires staff review.');
    await expect(page.locator('main a, main form')).toHaveCount(0);
  }
  expect(await query('SELECT operation_id FROM wallet_entries WHERE account_id=$1', [player.id])).toEqual([]);
});

test('cumulative Stripe partial reversals debit only each increment and retain the matured purchase', async ({ page, stripe }, info) => {
  const lang = info.project.metadata.locale;
  const player = await seedAccount(lang);
  const fresh = await storedCheckout(stripe, player);
  const matured = await storedCheckout(stripe, player);
  await login(page, lang, player);
  const capturedAt = now();
  for (const [purchase, at] of [[fresh, capturedAt], [matured, capturedAt - 31 * 86400]]) {
    const observed = completion(stripe, purchase);
    await deliver(page, stripe, observed);
    expect(await sessionBinding(purchase.order)).toEqual([{
      session_id: purchase.session, payment_intent: purchase.paymentIntent,
    }]);
    await deliverCapture(page, stripe, purchase, at);
    await ledgerEntry(player.id, purchase.intent, 'top_up', coins);
  }
  expect(await query(
    `SELECT purchase_id,hold_days,matures_at>clock_timestamp() AS pending,remaining
     FROM wallet_purchase_lots WHERE purchase_id IN ($1,$2)`, [fresh.order, matured.order],
  )).toEqual(expect.arrayContaining([
    { purchase_id: fresh.order, hold_days: 30, pending: true, remaining: String(coins) },
    { purchase_id: matured.order, hold_days: 30, pending: false, remaining: String(coins) },
  ]));
  await page.goto(`/${lang}/shop/history`);
  await walletBalances(page, lang, coins, coins);
  await expect(value(page.locator('main'), lang === 'pl' ? 'Najbliższe odblokowanie' : 'Next maturity')).toBeVisible();

  const refund = total => providerEvent(stripe, 'charge.refunded', {
    id: fresh.capture, payment_intent: fresh.paymentIntent, amount: minorUnits, amount_refunded: total, currency: 'pln',
  });
  const first = refund(50);
  const second = refund(125);
  for (const event of [first, second]) {
    expect(await deliver(page, stripe, event)).toMatchObject({ event_id: event.id, outcome: 'applied', replay: false });
    expect(await outcome(event)).toEqual([{ outcome: 'applied' }]);
  }
  expect(await deliver(page, stripe, second)).toMatchObject({ event_id: second.id, outcome: 'applied', replay: true });
  const stale = refund(50);
  expect(await deliver(page, stripe, stale)).toMatchObject({ event_id: stale.id, outcome: 'ignored', replay: false });
  expect(await outcome(stale)).toEqual([{ outcome: 'ignored' }]);

  const reversals = await query(
    `SELECT id,phase,minor_units,coins,debited FROM coin_capture_reversals
     WHERE order_id=$1 AND payer=$2 ORDER BY minor_units`, [fresh.order, player.id],
  );
  expect(reversals).toEqual([
    { id: expect.any(String), phase: 'refund', minor_units: '50', coins: '246', debited: '246' },
    { id: expect.any(String), phase: 'refund', minor_units: '125', coins: '371', debited: '371' },
  ]);
  for (const reversal of reversals) {
    await ledgerEntry(player.id, reversal.id, 'adjustment', -Number(reversal.debited));
  }
  expect(await query(
    `SELECT o.state,i.state AS intent_state,l.remaining FROM coin_purchase_orders o
     JOIN payment_intents i ON i.id=o.payment_intent_id
     JOIN wallet_purchase_lots l ON l.purchase_id=o.id WHERE o.id=$1`, [fresh.order],
  )).toEqual([{ state: 'paid', intent_state: 'succeeded', remaining: '617' }]);
  await page.goto(returnPath(fresh.order, lang));
  await expect(checkoutState(page)).toHaveText(paid[lang]);
  await page.goto(`/${lang}/shop/history`);
  await walletBalances(page, lang, coins, 617);
  for (const reversal of reversals) {
    await expect(entry(page, reversal.id)).toContainText(`-${reversal.debited} / 0`);
  }
});
