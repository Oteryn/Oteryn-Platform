import { createHash, createHmac, randomUUID } from 'node:crypto';
import { test, expect } from '../fixtures.mjs';
import { login, mailLink, password, seedPasswordRange, submit } from '../helpers.mjs';
import { otherBrowser, seedAccount, seedEntity } from '../security/auth-fixtures.mjs';
import { listing } from '../game-sim-helpers.mjs';
import { seedCoins } from '../admin-wallet/seed.mjs';
import { loginWithRecoveryCode, query } from '../staff-rbac-helpers.mjs';
import { coins, entry, ledgerEntry, minorUnits, sandboxTopUp, value } from './helpers.mjs';

const copy = {
  en: {
    transferable: 'Transferable', pending: 'Pending', reserved: 'Reserved coins', next: 'Next maturity',
    change: 'Available / reserved change', status: 'Status', paid: 'Paid', refunded: 'Refunded',
    transfer: 'Coin transfer', inbox: 'Enter the code sent to your verified email address',
    held: 'Outgoing coins are on hold until', maturity: 'You have \u206855\u2069 transferable now.',
  },
  pl: {
    transferable: 'Do przekazania', pending: 'Oczekujące', reserved: 'Zarezerwowane coiny',
    next: 'Najbliższe odblokowanie', change: 'Zmiana dostępnych / zarezerwowanych',
    status: 'Status', paid: 'Opłacona', refunded: 'Zwrócona', transfer: 'Przelew coinów',
    inbox: 'Wpisz kod wysłany na zweryfikowany adres e-mail',
    held: 'Wysyłanie monet jest wstrzymane do', maturity: 'Obecnie możesz przekazać \u206855\u2069.',
  },
};

function maturityDate(date, lang) {
  const options = { timeZone: 'UTC', year: 'numeric', month: 'short', day: 'numeric' };
  const calendar = lang === 'pl'
    ? date.toISOString().slice(0, 10).split('-').reverse().join('.')
    : new Intl.DateTimeFormat('en-US', options).format(date);
  return `${calendar}, ${date.toISOString().slice(11, 19)} UTC`;
}

async function wallet(page, lang, transferable, pending, reserved = 0) {
  await expect(page.locator('html')).toHaveAttribute('lang', lang);
  for (const [key, amount] of Object.entries({ transferable, pending, reserved })) {
    await expect(value(page.locator('main'), copy[lang][key])).toHaveText(String(amount));
  }
}

async function transfer(page, lang, recipient, amount) {
  const target = `/${lang}/shop/transfer`;
  await page.goto(target);
  const selector = `main form[action="${target}"]`;
  const operation = await page.locator(selector).locator('[name=operation]').inputValue();
  await submit(page, selector, { recipient, amount: String(amount) });
  return operation;
}

async function confirmByEmail(page, lang, email) {
  await expect(page.getByLabel(copy[lang].inbox)).toBeVisible();
  const message = await mailLink(page, email, /Code: [0-9a-f-]{36}/, 75_000);
  await submit(page, 'main form', { proof: message.slice('Code: '.length) });
}

test('sandbox credit splits pending and eligible funds and only eligible coins can transfer', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const player = await seedAccount(lang);
  const recipient = await seedAccount(lang);
  await seedCoins(player, 80);
  await login(page, lang, player);
  const payment = await sandboxTopUp(page, lang, player.id);
  const lots = await query(
    `SELECT matures_at,hold_days,sandbox,remaining,credit_operation_id
     FROM wallet_purchase_lots WHERE account_id=$1 AND purchase_id=$2 AND matures_at>now()`,
    [player.id, payment.order],
  );
  expect(lots).toEqual([{
    matures_at: expect.any(Date), hold_days: 30, sandbox: true, remaining: String(coins),
    credit_operation_id: payment.id,
  }]);
  const deadline = maturityDate(lots[0].matures_at, lang);

  await page.goto(`/${lang}/shop/coins`);
  await wallet(page, lang, 80, coins);
  await page.locator(`nav a[href="/${lang}/shop/history"]`).click();
  await wallet(page, lang, 80, coins);
  await expect(value(page.locator('main'), copy[lang].next)).toHaveText(deadline);
  await expect(value(page.locator('main'), deadline)).toHaveText(String(coins));
  await expect(entry(page, payment.id)).toContainText(`${copy[lang].change}: ${coins} / 0`);

  const operation = await transfer(page, lang, recipient.id, 25);
  await confirmByEmail(page, lang, player.email);
  await expect(page).toHaveURL(`/${lang}/shop/history`);
  await wallet(page, lang, 55, coins);
  await expect(entry(page, operation).getByRole('heading')).toHaveText(copy[lang].transfer);
  await expect(entry(page, operation)).toContainText(`${copy[lang].change}: -25 / 0`);
  await ledgerEntry(player.id, operation, 'transfer', -25);
  await ledgerEntry(recipient.id, operation, 'transfer', 25);

  const refused = await transfer(page, lang, recipient.id, 60);
  await expect(page.getByRole('status')).toContainText(copy[lang].maturity);
  await expect(page.getByRole('status')).toContainText(deadline);
  expect(await query('SELECT id FROM wallet_operations WHERE id=$1', [refused])).toEqual([]);
  await page.goto(`/${lang}/shop/history`);
  await wallet(page, lang, 55, coins);
  await expect(entry(page, refused)).toHaveCount(0);
});

test('a password reset holds otherwise eligible outgoing coins', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const player = await seedAccount(lang);
  const recipient = await seedAccount(lang);
  await seedCoins(player, 80);

  await page.goto(`/${lang}/forgot-password`);
  await submit(page, 'main form', { email: player.email });
  const link = await mailLink(page, player.email, /https:\/\/localhost:18443\/(?:pl|en)\/reset-password\/[a-f0-9]+/);
  const next = password();
  await seedPasswordRange(next);
  await page.goto(link);
  await submit(page, 'main form', { email: player.email, password: next, password_confirmation: next });
  await expect(page).toHaveURL(`/${lang}/login`);
  await login(page, lang, { ...player, password: next });

  const holds = await query(
    `SELECT (changed_at + interval '24 hours')::date::text AS deadline
     FROM wallet_credential_changes WHERE account_id=$1
       AND changed_at + interval '24 hours' > clock_timestamp()`, [player.id],
  );
  expect(holds).toEqual([{ deadline: expect.stringMatching(/^\d{4}-\d{2}-\d{2}$/) }]);
  await page.goto(`/${lang}/shop/history`);
  await wallet(page, lang, 80, 0);

  const operation = await transfer(page, lang, recipient.id, 25);
  await expect(page.getByRole('status')).toContainText(copy[lang].held);
  await expect(page.getByRole('status')).toContainText(holds[0].deadline);
  expect(await query('SELECT id FROM wallet_operations WHERE id=$1', [operation])).toEqual([]);
  await page.goto(`/${lang}/shop/history`);
  await wallet(page, lang, 80, 0);
});

test('a Bazaar bid moves eligible coins into the wallet reserve', async ({ page, browser }, info) => {
  const lang = info.project.metadata.locale;
  const bidder = await seedAccount(lang);
  const seller = await seedAccount(lang);
  const { recoveryCodes: [code] } = await seedEntity('account-mfa', {
    accountId: seller.id, password: seller.password,
  });
  await seedCoins(bidder, 300);
  await login(page, lang, bidder);
  const sellerContext = await otherBrowser(browser, info);
  try {
    const sellerPage = await sellerContext.newPage();
    await loginWithRecoveryCode(sellerPage, lang, seller, code);
    await sellerPage.goto(`/${lang}/account/sudo`);
    await submit(sellerPage, 'main form', { current_password: seller.password });
    const lot = await listing({ id: seller.id, page: sellerPage }, { id: bidder.id }, lang);

    await page.goto(lot.url);
    const bid = `main form[action="/${lang}/shop/authorize-auction/${lot.id}"]`;
    await submit(page, bid, { buyer_character_id: lot.destination, maximum: '200' });
    await confirmByEmail(page, lang, bidder.email);
    await submit(page, `main form[action="/${lang}/account/bazaar/${lot.id}/bids"]`);
    const holds = await query(
      'SELECT amount,completed FROM bazaar_coin_holds WHERE id=$1 AND account_id=$2', [lot.id, bidder.id],
    );
    expect(holds).toEqual([{ amount: '200', completed: false }]);
    const reserves = await query(
      "SELECT id FROM wallet_operations WHERE account_id=$1 AND reference_id=$2 AND kind='reserve'",
      [bidder.id, lot.id],
    );
    expect(reserves).toEqual([{ id: expect.any(String) }]);
    await ledgerEntry(bidder.id, reserves[0].id, 'reserve', -200, 200);

    await page.goto(`/${lang}/shop/history`);
    await wallet(page, lang, 100, 0, 200);
    const row = entry(page, reserves[0].id);
    await expect(row.getByRole('heading')).toHaveText(lang === 'pl' ? 'Rezerwacja coinów' : 'Coins reserved');
    await expect(row).toContainText(`${copy[lang].change}: -200 / 200`);
  } finally {
    await sellerContext.close();
  }
});

test('provider refund appears in payment history and reconciles the wallet', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const player = await seedAccount(lang);
  await login(page, lang, player);
  const payment = await sandboxTopUp(page, lang, player.id);
  await page.goto(`/${lang}/panel/payments`);
  const row = page.locator('main article').filter({ has: page.getByText(payment.id, { exact: true }) });
  await expect(value(row, copy[lang].status)).toHaveText(copy[lang].paid);

  const secret = process.env.PORTAL_PAYMENTS_PROVIDER_WEBHOOK_SECRET;
  expect(secret?.length, 'set a disposable provider secret on local.mjs').toBeGreaterThanOrEqual(32);
  const event = randomUUID();
  const body = JSON.stringify({
    version: 1, event_id: event, type: 'refund', order_reference: payment.provider_reference,
    amount: { minor_units: minorUnits, currency: 'PLN' },
  });
  const timestamp = String(Math.floor(Date.now() / 1000));
  const signature = createHmac('sha256', secret).update(`${timestamp}.${body}`).digest('hex');
  const response = await page.request.post('/api/v1/payments/provider-webhook', {
    data: body,
    headers: {
      'content-type': 'application/json',
      'oteryn-webhook-timestamp': timestamp,
      'oteryn-webhook-signature': `v1=${signature}`,
    },
  });
  expect(await response.json()).toMatchObject({ outcome: 'applied', replay: false });
  expect(await query(
    'SELECT outcome,event_type FROM payment_provider_webhook_events WHERE event_id=$1', [event],
  )).toEqual([{ outcome: 'applied', event_type: 'refund' }]);
  const providerEvent = `provider-webhook:${createHash('sha256').update(event).digest('hex')}`;
  const reversals = await query(
    `SELECT r.id,r.kind,r.outcome,r.debited,l.remaining,p.state
     FROM coin_purchase_reversals r JOIN wallet_purchase_lots l ON l.purchase_id=r.order_id
     JOIN payment_intents p ON p.id=l.credit_operation_id
     WHERE r.order_id=$1 AND r.payer_account_id=$2 AND r.provider_event_id=$3`,
    [payment.order, player.id, providerEvent],
  );
  expect(reversals).toEqual([{
    id: expect.any(String), kind: 'refund', outcome: 'debited', debited: String(coins),
    remaining: '0', state: 'refunded',
  }]);
  await ledgerEntry(player.id, reversals[0].id, 'adjustment', -coins);

  await page.reload();
  await expect(value(row, copy[lang].status)).toHaveText(copy[lang].refunded);
  await expect(row.locator(`a[href="/${lang}/panel/payments/receipts/${payment.receipt_id}"]`)).toBeVisible();
  await page.goto(`/${lang}/shop/history`);
  await wallet(page, lang, 0, 0);
  await expect(value(page.locator('main'), copy[lang].next)).toHaveCount(0);
  await expect(entry(page, reversals[0].id)).toContainText(`${copy[lang].change}: -${coins} / 0`);
});
