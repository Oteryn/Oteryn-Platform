import { expect } from '../fixtures.mjs';
import { submit } from '../helpers.mjs';
import { query } from '../staff-rbac-helpers.mjs';

export const coins = 1234;
export const minorUnits = 250;
export const sandboxPackage = '019a0000-0000-7000-8000-000000003001';

export const value = (scope, label) =>
  scope.getByText(label, { exact: true }).and(scope.locator('dt')).locator('+ dd');

export const entry = (page, operation) => page.locator(`[data-wallet-operation="${operation}"]`);

export async function ledgerEntry(account, operation, kind, available, reserved = 0) {
  expect(await query(
    `SELECT o.kind,e.available_delta,e.reserved_delta
     FROM wallet_entries e JOIN wallet_operations o ON o.id=e.operation_id
     WHERE e.account_id=$1 AND e.operation_id=$2`, [account, operation],
  )).toEqual([{ kind, available_delta: String(available), reserved_delta: String(reserved) }]);
}

export const actionForm = action => `main form:has(input[name=action][value=${action}])`;

export async function sandboxOrder(page, lang, account) {
  const pl = lang === 'pl';
  await page.goto(`/${lang}/panel/payments`);
  // The player panel links the same page from its own navigation.
  await page.locator('main').getByRole('link', { name: pl ? 'Testowy zakup coinów' : 'Sandbox coin checkout' }).click();
  await expect(page.getByRole('heading', { level: 1 })).toHaveText(
    pl ? 'Testowy zakup coinów' : 'Sandbox coin checkout',
  );
  await expect(page.locator(actionForm('quote'))).toHaveCount(1);
  await expect(value(page.locator(actionForm('quote')), pl ? 'Coiny' : 'Coins')).toHaveText(String(coins));
  await submit(page, actionForm('quote'));
  const quote = page.locator('section').filter({
    has: page.getByRole('heading', { name: pl ? 'Sprawdź wycenę' : 'Review your quote' }),
  });
  await expect(value(quote, pl ? 'Coiny' : 'Coins')).toHaveText(String(coins));
  await expect(value(quote, pl ? 'Kwota' : 'Amount')).toHaveText('2.50 PLN');
  await submit(page, actionForm('order'));
  const state = page.locator('[data-payment-state]');
  await expect(state).toHaveText(pl ? 'Oczekuje na płatność' : 'Awaiting payment');
  const order = new URL(page.url()).pathname.split('/').at(-1);
  const payment = () => query(
    `SELECT o.state,o.coins,p.id,p.state AS payment_state,p.provider_reference,o.receipt_id
     FROM coin_purchase_orders o JOIN payment_intents p ON p.id=o.payment_intent_id
     WHERE o.id=$1 AND o.payer_account_id=$2 AND o.package_id=$3
       AND p.amount=$4 AND p.currency='PLN'`, [order, account, sandboxPackage, minorUnits],
  );
  const pending = await payment();
  expect(pending).toEqual([{
    state: 'awaiting_payment', coins: String(coins), id: expect.any(String),
    payment_state: 'pending', provider_reference: expect.any(String), receipt_id: null,
  }]);
  return { ...pending[0], order, url: page.url(), payment };
}

export async function sandboxTopUp(page, lang, account) {
  const { order, url, payment } = await sandboxOrder(page, lang, account);
  await submit(page, actionForm('pay'));
  const state = page.locator('[data-payment-state]');
  await expect(state).toHaveText(lang === 'pl' ? 'Opłacona' : 'Paid');
  await expect(page.locator(actionForm('pay'))).toHaveCount(0);
  const paid = await payment();
  expect(paid).toEqual([{
    state: 'paid', coins: String(coins), id: expect.any(String),
    payment_state: 'succeeded', provider_reference: expect.any(String), receipt_id: expect.any(String),
  }]);
  await ledgerEntry(account, paid[0].id, 'top_up', coins);
  return { ...paid[0], order, url };
}

const balances = {
  pl: ['Do przekazania', 'Oczekujące', 'Zarezerwowane coiny'],
  en: ['Transferable', 'Pending', 'Reserved coins'],
};

export async function walletBalances(page, lang, transferable, pending, reserved = 0) {
  await expect(page.locator('html')).toHaveAttribute('lang', lang);
  const amounts = [transferable, pending, reserved];
  for (const [index, label] of balances[lang].entries()) {
    await expect(value(page.locator('main'), label)).toHaveText(String(amounts[index]));
  }
}
