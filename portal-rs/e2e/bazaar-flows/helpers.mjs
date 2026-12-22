import { test as base, expect } from '../fixtures.mjs';
import { listing, uuid7 } from '../game-sim-helpers.mjs';
import { login, mailLink, submit } from '../helpers.mjs';
import { otherBrowser, seedAccount, seedEntity } from '../security/auth-fixtures.mjs';
import { action, loginWithRecoveryCode, query, sudoFields } from '../staff-rbac-helpers.mjs';

export { action, expect, listing, query, submit };
export const startPrice = 100; // game-sim-helpers listing form
export const deposit = 50;
export const hours = 72;
export const house = '00000000-0000-0000-0000-000000000000';

export const copy = {
  en: {
    coins: 'Coins',
    mail: { operation: 'Operation', code: 'Code' },
    available: 'Available coins',
    reserved: 'Reserved coins',
    discovery: 'Find auctions',
    awaiting: 'Awaiting payment',
    applied: 'Bid reserve applied',
    due: 'Amount due',
    deadline: 'Payment deadline (UTC)',
    cancelled: 'Cancelled after verified safe return',
    annulled: 'Annulled for nonpayment',
    completed: 'Sale completed. The buyer received the asset and the seller was credited.',
    commission: /Commission\s*:?\s*10 Coins/i,
    proceeds: 'Net proceeds',
    outbid: 'Your bid has been outbid',
    paid: 'Paid',
    immature: date => `You have \u20680\u2069 transferable now. The requested amount will be transferable on \u2068${date}\u2069 if your balance and holds stay the same.`,
  },
  pl: {
    coins: 'Coiny',
    mail: { operation: 'Operacja', code: 'Kod' },
    available: 'Dostępne coiny',
    reserved: 'Zarezerwowane coiny',
    discovery: 'Znajdź aukcje',
    awaiting: 'Oczekuje na płatność',
    applied: 'Wykorzystana rezerwa licytacji',
    due: 'Kwota do zapłaty',
    deadline: 'Termin płatności (UTC)',
    cancelled: 'Anulowano po potwierdzonym bezpiecznym zwrocie',
    annulled: 'Unieważniona z powodu braku płatności',
    completed: 'Sprzedaż zakończona. Kupujący otrzymał obiekt, a sprzedający otrzymał środki.',
    commission: /Prowizja\s*:?\s*10 Coiny/i,
    proceeds: 'Wpływy netto',
    outbid: 'Twoja oferta została przebita',
    paid: 'Opłacona',
    immature: date => `Obecnie możesz przekazać \u20680\u2069. Jeśli saldo i rezerwacje się nie zmienią, żądaną kwotę będzie można przekazać od \u2068${date}\u2069.`,
  },
};

export const test = base.extend({
  market: async ({ browser, page }, use, info) => {
    const lang = info.project.metadata.locale;
    const contexts = [];
    const signIn = async (screen, account) => {
      if (screen === page) {
        const { recoveryCodes: [code], totpSecret } = await seedEntity('account-mfa', {
          accountId: account.id, password: account.password,
        });
        await loginWithRecoveryCode(screen, lang, account, code);
        await expect(screen).toHaveURL(`/${lang}/`);
        await screen.goto(`/${lang}/account/sudo`);
        await submit(screen, 'main form', await sudoFields({ ...account, totpSecret }));
        await expect(screen).toHaveURL(`/${lang}/password/change`);
      } else {
        await login(screen, lang, account);
        await expect(screen).toHaveURL(`/${lang}/`);
      }
      return { ...account, page: screen, lang };
    };
    try {
      const seller = await signIn(page, await seedAccount(lang));
      const bidder = async (account) => {
        const context = await otherBrowser(browser, info);
        contexts.push(context);
        return signIn(await context.newPage(), account ?? await seedAccount(lang));
      };
      await use({ seller, bidder, lang });
    } finally {
      await Promise.all(contexts.map(context => context.close()));
    }
  },
});

export const card = (actor, lot) => actor.page.locator(`article[data-listing="${lot.id}"]`);
export const value = (scope, label) => scope.getByText(label, { exact: true }).and(scope.locator('dt')).locator('+ dd');

export async function credit(actor, amount) {
  const operationId = uuid7();
  expect(await seedEntity('coin-credit', { accountId: actor.id, amount, operationId }))
    .toMatchObject({ accountId: actor.id, amount, operationId });
}

export async function wallet(actor, available, reserved) {
  await actor.page.goto(`/${actor.lang}/shop/history`);
  const main = actor.page.locator('main');
  await expect(value(main, copy[actor.lang].available)).toHaveText(String(available));
  await expect(value(main, copy[actor.lang].reserved)).toHaveText(String(reserved));
}

export async function destinationFor(seller, buyer) {
  const character = uuid7();
  const destination = uuid7();
  const response = await seller.page.request.post('/__bazaar_game/seed', { data: {
    seller: seller.id, buyer: buyer.id, kind: 'character', asset_id: character,
    seller_character_id: character, buyer_character_id: destination,
  } });
  expect(response.status(), 'Game publishes the challenger destination').toBe(201);
  return destination;
}

export async function prepareAuthorization(actor, lot, operation, fields = {}) {
  const { page, lang, email } = actor;
  const endpoint = `/${lang}/shop/authorize-auction/${lot.id}`;
  const form = `main form[action="${endpoint}"]`;
  const request = await page.locator(form).locator('[name=request_id]').inputValue();
  await action(page, form, fields, operation);
  await expect(page).toHaveURL(endpoint);
  await expect(page.locator('main input[name=proof]')).toBeVisible();

  // Correlate the delivered one-time code with this exact form submission.
  const { mail } = copy[lang];
  const message = await mailLink(page, email, new RegExp(
    `${mail.operation}: ${request}[\\s\\S]*?${mail.code}: [0-9a-f-]{36}`,
  ));
  const proof = message.slice(-36);
  await submit(page, form, { proof });
  const control = operation === 'bid' ? 'bids' : 'control';
  const next = `main form[action="/${lang}/account/bazaar/${lot.id}/${control}"]`;
  await expect(page.locator(next).locator('[name=request_id]')).toHaveValue(request);
  return { request, form: next };
}

export async function authorization(actor, lot, operation, fields = {}) {
  const { request, form } = await prepareAuthorization(actor, lot, operation, fields);
  await submit(actor.page, form);
  return request;
}

export async function bid(buyer, lot, maximum, destination = lot.destination) {
  await buyer.page.goto(lot.url);
  await expect(card(buyer, lot)).toHaveAttribute('data-state', 'active');
  return authorization(buyer, lot, 'bid', { buyer_character_id: destination, maximum: String(maximum) });
}

export async function waitForState(actor, lot, state) {
  const article = card(actor, lot);
  await expect.poll(async () => {
    await actor.page.goto(lot.url);
    return article.getAttribute('data-state', { timeout: 3000 });
  }, { timeout: 45_000, message: `listing ${lot.id} reaches ${state}` }).toBe(state);
  return article;
}

export async function gameAsset(actor, lot) {
  const response = await actor.page.request.get(`/__bazaar_game/state?asset=${lot.asset}`);
  return (await response.json()).asset;
}

export async function advanceClose(lot, secondsAgo = 1) {
  // Change only the disposable listing clock. The worker creates and enforces
  // the payment window and records all settlement or expiry side effects.
  const rows = await query(
    "UPDATE bazaar_listings SET ends_at=clock_timestamp()-$2::int*interval '1 second' " +
    "WHERE id=$1 AND state='active' AND leader IS NOT NULL RETURNING ends_at",
    [lot.id, secondsAgo],
  );
  expect(rows).toHaveLength(1);
  return new Date(rows[0].ends_at.getTime() + hours * 3_600_000);
}

export async function depositLedger(seller, lot, debitsAndCredits) {
  const entries = await query(
    `SELECT o.reason, e.available_delta::int AS amount, e.reserved_delta::int AS reserved
       FROM wallet_operations o JOIN wallet_entries e ON e.operation_id=o.id
      WHERE o.reference_id=$1 AND e.account_id=$2
        AND o.reason IN ('bazaar-listing-deposit', 'bazaar-listing-deposit-refund')
      ORDER BY e.available_delta`,
    [lot.id, seller.id],
  );
  expect(entries).toEqual(debitsAndCredits.map(amount => ({
    reason: amount < 0 ? 'bazaar-listing-deposit' : 'bazaar-listing-deposit-refund',
    amount, reserved: 0,
  })));
}
