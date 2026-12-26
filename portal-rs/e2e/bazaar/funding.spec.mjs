// Use the local browser launcher documented in e2e/README.md. Start it with
// OTERYN_BAZAAR_TIBIA_FUNDING=true because local.mjs supplies the fixture Game.
// node run.mjs /absolute/scratch/env.json test --config=bazaar/funding.config.mjs
import { test, expect } from '../fixtures.mjs';
import { listing, uuid7 } from '../game-sim-helpers.mjs';
import { login, submit } from '../helpers.mjs';
import { otherBrowser, seedAccount, seedEntity } from '../security/auth-fixtures.mjs';
import { action, loginWithRecoveryCode, query, sudoFields } from '../staff-rbac-helpers.mjs';

const startPrice = 100; // The starting price submitted by the shared listing fixture.
const maximum = 121;
const reserve = 13; // Round 10% of 121 up.
const paymentWindowHours = 72;
const deposit = 50;
const house = '00000000-0000-0000-0000-000000000000';
const copy = {
  en: {
    available: 'Available coins',
    reserved: 'Reserved coins',
    due: 'Amount due',
    lost: 'Reserve lost',
    coins: 'Coins',
    deadline: 'Payment deadline (UTC)',
    awaiting: 'Awaiting payment',
    annulled: 'Annulled for nonpayment',
    completed: 'Sale completed. The buyer received the asset and the seller was credited.',
    denied: 'This request was refused. Check your account and the asset details.',
  },
  pl: {
    available: 'Dostępne coiny',
    reserved: 'Zarezerwowane coiny',
    due: 'Kwota do zapłaty',
    lost: 'Utracona rezerwa',
    coins: 'Coiny',
    deadline: 'Termin płatności (UTC)',
    awaiting: 'Oczekuje na płatność',
    annulled: 'Unieważniona z powodu braku płatności',
    completed: 'Sprzedaż zakończona. Kupujący otrzymał obiekt, a sprzedający otrzymał środki.',
    denied: 'Prośba została odrzucona. Sprawdź konto i dane obiektu.',
  },
};

async function player(page, lang, mfa = false) {
  const account = await seedAccount(lang);
  if (mfa) {
    const { recoveryCodes: [code], totpSecret } = await seedEntity('account-mfa', {
      accountId: account.id, password: account.password,
    });
    account.totpSecret = totpSecret;
    await loginWithRecoveryCode(page, lang, account, code);
  } else {
    await login(page, lang, account);
  }
  await expect(page).toHaveURL(new RegExp(`/${lang}/$`));
  return { ...account, page };
}

async function stepUp(player, lang) {
  expect((await player.page.goto(`/${lang}/account/sudo`)).status()).toBe(200);
  await submit(player.page, 'main form', await sudoFields(player));
  await expect(player.page).toHaveURL(new RegExp(`/${lang}/password/change$`));
}

const fundingTest = test.extend({
  auction: async ({ browser, page }, use, info) => {
    expect(process.env.OTERYN_BAZAAR_TIBIA_FUNDING, 'enable funding on the portal and worker').toBe('true');
    const lang = info.project.metadata.locale;
    const buyerContext = await otherBrowser(browser, info);
    try {
      const seller = await player(page, lang, true);
      await stepUp(seller, lang);
      const buyer = await player(await buyerContext.newPage(), lang, true);
      const lot = await listing(seller, buyer, lang, 'character');
      expect(await query('SELECT tibia_funding FROM bazaar_listings WHERE id=$1', [lot.id]))
        .toEqual([{ tibia_funding: true }]);
      await use({ seller, buyer, lot, lang });
    } finally {
      await buyerContext.close();
    }
  },
});

async function credit(actor, amount) {
  const operationId = uuid7();
  expect(await seedEntity('coin-credit', { accountId: actor.id, amount, operationId }))
    .toMatchObject({ accountId: actor.id, amount, operationId });
}

async function bid(actor, lot, limit = maximum) {
  const { page } = actor;
  expect((await page.goto(lot.url)).status()).toBe(200);
  const path = lot.url.replace('/bazaar/', '/account/bazaar/') + '/bids';
  const response = page.waitForResponse(r => new URL(r.url()).pathname === path && r.request().method() === 'POST');
  await submit(page, `main form[action="${path}"]`, {
    buyer_character_id: lot.destination,
    maximum: String(limit),
  });
  expect((await response).status(), 'browser bid accepted').toBe(303);
}

const value = (scope, label) => scope.locator('dt').filter({ hasText: label }).locator('+ dd');

async function wallet(actor, lang, available, reserved) {
  expect((await actor.page.goto(`/${lang}/shop/history`)).status()).toBe(200);
  const main = actor.page.locator('main');
  await expect(value(main, copy[lang].available)).toHaveText(String(available));
  await expect(value(main, copy[lang].reserved)).toHaveText(String(reserved));
}

async function advanceClose(lot, secondsAgo = 1) {
  // Shift this fixture's auction close after the real bid. The worker still
  // creates the immutable payment window and runs all close/expiry mutations.
  const [row] = await query(
    "UPDATE bazaar_listings SET ends_at=clock_timestamp()-$2::int*interval '1 second' " +
    "WHERE id=$1 AND state='active' AND leader IS NOT NULL RETURNING ends_at",
    [lot.id, secondsAgo],
  );
  expect(row?.ends_at).toBeInstanceOf(Date);
  return new Date(row.ends_at.getTime() + paymentWindowHours * 3_600_000);
}

async function listingState(actor, lot, expected) {
  const card = actor.page.locator(`[data-listing="${lot.id}"]`);
  await expect.poll(async () => {
    const response = await actor.page.goto(lot.url);
    expect(response.status()).toBe(200);
    return (await card.count()) === 1 ? card.getAttribute('data-state') : null;
  }, { timeout: 45_000, message: `listing reaches ${expected}` }).toBe(expected);
  return card;
}

async function gameAsset(actor, lot) {
  const response = await actor.page.request.get(`/__bazaar_game/state?asset=${lot.asset}`);
  expect(response.status()).toBe(200);
  return (await response.json()).asset;
}

async function completed({ buyer, seller, lot, lang }, available) {
  const card = await listingState(buyer, lot, 'completed');
  await expect(card.getByRole('status')).toHaveText(copy[lang].completed);
  expect(await gameAsset(buyer, lot)).toMatchObject({ owner: buyer.id, locked: false });
  expect(await query(
    'SELECT buyer, seller, amount::int, commission::int, seller_net::int FROM bazaar_settlements ' +
    'WHERE listing_id=$1 AND completed_at IS NOT NULL', [lot.id],
  )).toEqual([{ buyer: buyer.id, seller: seller.id, amount: 100, commission: 10, seller_net: 90 }]);
  await wallet(buyer, lang, available, 0);
  await wallet(seller, lang, 90, 0);
}

fundingTest('a character bid reserves 10% rounded up in the buyer Wallet', async ({ auction }) => {
  const { buyer, lot, lang } = auction;
  await credit(buyer, 30);
  await wallet(buyer, lang, 30, 0);
  await bid(buyer, lot);
  await wallet(buyer, lang, 30 - reserve, reserve);
});

fundingTest('an outbid character bidder gets the entire reserve back', async ({ auction, browser }, info) => {
  const { buyer, seller, lot, lang } = auction;
  const challengerContext = await otherBrowser(browser, info);
  try {
    const challenger = await player(await challengerContext.newPage(), lang);
    // Seed the second bidder's character via the same Game fixture control.
    // This extra asset never enters the Bazaar.
    const character = uuid7();
    const destination = uuid7();
    const seeded = await seller.page.request.post('/__bazaar_game/seed', { data: {
      seller: seller.id, buyer: challenger.id, kind: 'character', asset_id: character,
      seller_character_id: character, buyer_character_id: destination,
    } });
    expect(seeded.status()).toBe(201);

    await credit(buyer, 30);
    await credit(challenger, 30);
    await bid(buyer, lot);
    await wallet(buyer, lang, 30 - reserve, reserve);
    await bid(challenger, { ...lot, destination }, 150);

    expect(await query('SELECT leader FROM bazaar_listings WHERE id=$1', [lot.id]))
      .toEqual([{ leader: challenger.id }]);
    await wallet(buyer, lang, 30, 0);
    await wallet(challenger, lang, 15, 15);
  } finally {
    await challengerContext.close();
  }
});

fundingTest('a funded winner auto-pays and receives the character with 10% commission', async ({ auction }) => {
  const { buyer, lot } = auction;
  await credit(buyer, 150);
  await bid(buyer, lot);
  await advanceClose(lot);
  await completed(auction, 50);
});

fundingTest('an unfunded winner sees the remainder and deadline and pays from the Wallet', async ({ auction }) => {
  const { buyer, seller, lot, lang } = auction;
  await credit(buyer, reserve);
  await bid(buyer, lot);
  const deadline = await advanceClose(lot);

  const card = await listingState(buyer, lot, 'awaiting_payment');
  await expect(card.getByRole('status')).toHaveText(copy[lang].awaiting);
  await expect(value(card, copy[lang].due)).toHaveText(`${startPrice - reserve} ${copy[lang].coins}`);
  await expect(card.locator(`a[href="/${lang}/shop/coins"]`)).toHaveAttribute('target', '_blank');
  const time = value(card, copy[lang].deadline).locator('time');
  await expect(time).toBeVisible();
  const rendered = await time.getAttribute('datetime');
  expect(new Date(rendered)).toEqual(deadline);
  await expect(time).toHaveText(rendered);
  const asset = await gameAsset(buyer, lot);
  expect(asset).toMatchObject({ locked: true });
  expect(asset.owner).not.toBe(buyer.id);
  expect((await seller.page.goto(lot.url)).status()).toBe(200);
  await expect(seller.page.locator('main button[value=pay]')).toHaveCount(0);

  // Provision test coins through the CLI as confirmed funds, then recheck
  // that the winner still needs to authorize and submit payment.
  await credit(buyer, startPrice - reserve);
  await wallet(buyer, lang, startPrice - reserve, reserve);
  await stepUp(buyer, lang);
  await listingState(buyer, lot, 'awaiting_payment');
  await action(buyer.page, 'main form:has(button[value=pay])', {}, 'pay');
  await completed(auction, 0);
});

fundingTest('nonpayment annuls the auction, forfeits the reserve and refunds the deposit', async ({ auction }) => {
  const { buyer, seller, lot, lang } = auction;
  expect(await query('SELECT listing_deposit_tc::int FROM bazaar_listings WHERE id=$1', [lot.id]))
    .toEqual([{ listing_deposit_tc: 0 }]);
  await credit(seller, deposit);
  const chargedLot = await listing(seller, buyer, lang, 'character');
  expect(await query('SELECT listing_deposit_tc::int FROM bazaar_listings WHERE id=$1', [chargedLot.id]))
    .toEqual([{ listing_deposit_tc: deposit }]);
  await wallet(seller, lang, 0, 0);

  await credit(buyer, reserve);
  await bid(buyer, chargedLot);
  await wallet(buyer, lang, 0, reserve);
  // Only a window that opened can expire with a forfeit, so leave enough time
  // to observe it. A window past its deadline at the close takes the safe return.
  const deadline = await advanceClose(chargedLot, paymentWindowHours * 3600 - 25);
  await listingState(buyer, chargedLot, 'awaiting_payment');
  const card = await listingState(buyer, chargedLot, 'annulled');
  await expect(card.getByRole('status')).toHaveText(copy[lang].annulled);
  await expect(value(card, copy[lang].lost)).toHaveText(`${reserve} ${copy[lang].coins}`);
  expect((await seller.page.goto(chargedLot.url)).status()).toBe(200);
  await expect(value(seller.page, copy[lang].lost)).toHaveCount(0);
  await expect(card.locator('button[value=pay]')).toHaveCount(0);

  const rows = await query(
    'SELECT p.buyer, p.deadline, a.disposition, a.forfeited::int, a.forfeit_operation, a.refund_operation ' +
    'FROM bazaar_auction_annulments a JOIN bazaar_auction_payment_windows p USING(listing_id) WHERE a.listing_id=$1',
    [chargedLot.id],
  );
  expect(rows).toHaveLength(1);
  const [annulment] = rows;
  expect(annulment).toMatchObject({
    buyer: buyer.id, deadline, disposition: 'ANNULLED', forfeited: reserve,
  });
  expect(await query(
    'SELECT account_id, available_delta::int, reserved_delta::int FROM wallet_entries ' +
    'WHERE operation_id=$1 ORDER BY account_id', [annulment.forfeit_operation],
  )).toEqual([
    { account_id: house, available_delta: reserve, reserved_delta: 0 },
    { account_id: buyer.id, available_delta: 0, reserved_delta: -reserve },
  ]);
  expect(await query(
    'SELECT account_id, available_delta::int, reserved_delta::int FROM wallet_entries WHERE operation_id=$1',
    [annulment.refund_operation],
  )).toEqual([{ account_id: seller.id, available_delta: deposit, reserved_delta: 0 }]);
  expect(await query('SELECT id FROM bazaar_settlements WHERE listing_id=$1', [chargedLot.id])).toEqual([]);
  await expect.poll(() => gameAsset(seller, chargedLot), { timeout: 45_000 })
    .toMatchObject({ owner: seller.id, locked: false });
  await wallet(buyer, lang, 0, 0);
  await wallet(seller, lang, deposit, 0);
});

fundingTest('a seller cannot cancel after the first accepted bid', async ({ auction }) => {
  const { buyer, seller, lot, lang } = auction;
  await credit(buyer, reserve);
  const { page } = seller;
  // Open the cancel form before the bid. The page hides it afterwards, and the
  // server must still refuse the form that the seller already has.
  expect((await page.goto(lot.url)).status()).toBe(200);
  const path = lot.url.replace('/bazaar/', '/account/bazaar/') + '/control';
  await expect(page.locator(`main form[action="${path}"] button[value=cancel]`)).toBeVisible();
  await bid(buyer, lot);
  const response = page.waitForResponse(r => new URL(r.url()).pathname === path && r.request().method() === 'POST');
  await action(page, `main form[action="${path}"]`, {}, 'cancel');
  expect((await response).status()).toBe(403);
  await expect(page.getByRole('status')).toHaveText(copy[lang].denied);
  expect((await page.goto(lot.url)).status()).toBe(200);
  await expect(page.locator(`[data-listing="${lot.id}"]`)).toHaveAttribute('data-state', 'active');
  await expect(page.locator(`main form[action="${path}"]`)).toHaveCount(0);
  expect(await query(
    'SELECT l.state, l.leader, a.cancel_requested FROM bazaar_listings l ' +
    'JOIN bazaar_authority_assets a ON a.listing_id=l.id WHERE l.id=$1', [lot.id],
  )).toEqual([{ state: 'active', leader: buyer.id, cancel_requested: false }]);
  await wallet(buyer, lang, 0, reserve);
});
