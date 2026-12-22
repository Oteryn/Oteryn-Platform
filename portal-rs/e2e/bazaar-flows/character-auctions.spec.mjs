import {
  action, advanceClose, authorization, bid, card, copy, credit, deposit, depositLedger,
  destinationFor, expect, gameAsset, house, hours, listing, query, startPrice, test,
  value, waitForState, wallet,
} from './helpers.mjs';

const firstMaximum = 121;
const firstReserve = 13;

async function publish(seller, buyer) {
  const lot = await listing(seller, buyer, seller.lang, 'character');
  await expect(card(seller, lot).getByRole('heading', { level: 2 })).toHaveText('Fixture Hero');
  expect(await query(
    'SELECT owner, state, tibia_funding FROM bazaar_listings WHERE id=$1', [lot.id],
  )).toEqual([{ owner: seller.id, state: 'active', tibia_funding: true }]);
  return lot;
}

async function chargedListing(seller, buyer) {
  await publish(seller, buyer);
  await credit(seller, deposit);
  const lot = await publish(seller, buyer);
  await depositLedger(seller, lot, [-deposit]);
  return lot;
}

async function expectPrice(actor, lot, price) {
  await expect(card(actor, lot).locator(':scope > p').first()).toHaveText(
    new RegExp(` · ${price} ${copy[actor.lang].coins}$`),
  );
}

test('the first character listing is free and the second debits exactly 50 coins', async ({ market }) => {
  const { seller, bidder } = market;
  const buyer = await bidder();
  await credit(seller, deposit);
  const free = await publish(seller, buyer);
  await wallet(seller, deposit, 0);
  const paid = await publish(seller, buyer);
  expect(await query(
    `SELECT id, listing_deposit_tc::int AS amount, listing_deposit_waived AS waived
       FROM bazaar_listings WHERE id=ANY($1::uuid[]) ORDER BY id`,
    [[free.id, paid.id]],
  )).toEqual([
    { id: free.id, amount: 0, waived: true },
    { id: paid.id, amount: deposit, waived: false },
  ]);
  await depositLedger(seller, free, []);
  await depositLedger(seller, paid, [-deposit]);
  await wallet(seller, 0, 0);
});

test('browse, search by name, filter by price, and open the matching auction', async ({ market }) => {
  const { seller, bidder, lang } = market;
  const buyer = await bidder();
  const hero = await publish(seller, buyer);
  const item = await listing(seller, buyer, lang);
  const { page } = buyer;
  const result = lot => page.locator(`main article a[href="${lot.url}"]`);
  await page.goto(`/${lang}/bazaar`);
  await expect(result(hero)).toHaveText('Fixture Hero');
  await expect(result(item)).toBeVisible();
  await page.getByRole('link', { name: copy[lang].discovery, exact: true }).click();
  const form = page.locator('main form[method=get]');
  await form.locator('[name=sort]').selectOption('newest');
  await form.getByRole('button').click();
  await expect(result(hero)).toBeVisible();
  await expect(result(item)).toBeVisible();

  const search = form.locator('[name=text]');
  const maximum = form.locator('[name=price_max]');
  await search.fill('Fixture Hero');
  await form.getByRole('button').click();
  await expect(search).toHaveValue('Fixture Hero');
  await expect(result(hero)).toBeVisible();
  await expect(result(item)).toHaveCount(0);

  await maximum.fill(String(startPrice - 1));
  await form.getByRole('button').click();
  await expect(maximum).toHaveValue(String(startPrice - 1));
  await expect(result(hero)).toHaveCount(0);

  await maximum.fill(String(startPrice));
  await form.getByRole('button').click();
  await expect(result(hero)).toBeVisible();
  await result(hero).click();
  await expect(card(buyer, hero)).toHaveAttribute('data-state', 'active');
  await expectPrice(buyer, hero, startPrice);
});

test('proxy bidding raises the public price, then returns the displaced leader’s reserve', async ({ market }) => {
  const { seller, bidder, lang } = market;
  const buyer = await bidder();
  const challenger = await bidder();
  const lot = await publish(seller, buyer);
  const destination = await destinationFor(seller, challenger);
  await credit(buyer, 30);
  await credit(challenger, 30);

  await bid(buyer, lot, firstMaximum);
  await expectPrice(buyer, lot, startPrice);
  await wallet(buyer, 30 - firstReserve, firstReserve);

  // 110 loses to the hidden 121 maximum. The public price moves by one coin
  // beyond the challenger’s offer and the challenger keeps the full balance.
  await bid(challenger, lot, 110, destination);
  await expectPrice(challenger, lot, 111);
  await wallet(challenger, 30, 0);
  await wallet(buyer, 30 - firstReserve, firstReserve);

  // The increment is now two coins, so 150 wins for 121 + 2.
  await bid(challenger, lot, 150, destination);
  await expectPrice(challenger, lot, 123);
  expect(await query(
    'SELECT account, maximum::int, leader, price::int FROM bazaar_bids WHERE listing_id=$1 ORDER BY id', [lot.id],
  )).toEqual([
    { account: buyer.id, maximum: firstMaximum, leader: buyer.id, price: startPrice },
    { account: challenger.id, maximum: 110, leader: buyer.id, price: 111 },
    { account: challenger.id, maximum: 150, leader: challenger.id, price: 123 },
  ]);
  await wallet(buyer, 30, 0);
  await wallet(challenger, 15, 15);
  await expect.poll(() => query(
    `SELECT n.account_id, n.subject FROM bazaar_notification_outbox o
       JOIN notifications n ON n.id=o.id WHERE o.listing_id=$1 AND o.kind='outbid'`, [lot.id],
  ), { timeout: 30_000 }).toEqual([{ account_id: buyer.id, subject: copy[lang].outbid }]);
});

test('the winner pays within 72 hours and the seller sees the charged commission', async ({ market }) => {
  const { seller, bidder, lang } = market;
  const buyer = await bidder();
  const lot = await chargedListing(seller, buyer);
  await credit(buyer, firstReserve);
  await bid(buyer, lot, firstMaximum);
  await expectPrice(buyer, lot, startPrice);
  const deadline = await advanceClose(lot);
  const pending = await waitForState(buyer, lot, 'awaiting_payment');
  const due = startPrice - firstReserve;
  await expect(pending.getByRole('status')).toHaveText(copy[lang].awaiting);
  await expect(value(pending, copy[lang].applied)).toHaveText(`${firstReserve} ${copy[lang].coins}`);
  await expect(value(pending, copy[lang].due)).toHaveText(`${due} ${copy[lang].coins}`);
  const time = value(pending, copy[lang].deadline).locator('time');
  await expect(time).toBeVisible();
  expect(new Date(await time.getAttribute('datetime'))).toEqual(deadline);
  expect(await query(
    `SELECT w.buyer, w.deadline, extract(epoch FROM w.deadline - l.ends_at)::int AS seconds
       FROM bazaar_auction_payment_windows w JOIN bazaar_listings l ON l.id=w.listing_id
      WHERE l.id=$1`, [lot.id],
  )).toEqual([{ buyer: buyer.id, deadline, seconds: hours * 3600 }]);
  expect(await gameAsset(buyer, lot)).toMatchObject({ locked: true });
  expect(await query('SELECT listing_id FROM bazaar_settlements WHERE listing_id=$1', [lot.id])).toEqual([]);
  await seller.page.goto(lot.url);
  await expect(card(seller, lot)).toHaveAttribute('data-state', 'awaiting_payment');
  await expect(card(seller, lot).locator('button[value=pay]')).toHaveCount(0);

  await credit(buyer, due);
  const payment = await authorization(buyer, lot, 'pay');
  expect(await query(
    `SELECT r.actor, r.action, p.amount::int, p.consumed_at < r.payment_deadline AS before_deadline
       FROM bazaar_authority_browser_requests r JOIN wallet_op_authorizations p ON p.operation_id=r.request_id
      WHERE r.request_id=$1 AND r.listing_id=$2`, [payment, lot.id],
  )).toEqual([{ actor: buyer.id, action: 'pay', amount: due, before_deadline: true }]);
  const complete = await waitForState(buyer, lot, 'completed');
  await expect(complete.getByRole('status')).toHaveText(copy[lang].completed);
  expect(await gameAsset(buyer, lot)).toMatchObject({ owner: buyer.id, locked: false });
  expect(await query(
    `SELECT s.buyer, s.seller, s.amount::int, s.commission::int, s.seller_net::int,
            s.created_at < w.deadline AS within_window
       FROM bazaar_settlements s JOIN bazaar_auction_payment_windows w USING (listing_id)
      WHERE s.listing_id=$1 AND s.completed_at IS NOT NULL`, [lot.id],
  )).toEqual([{ buyer: buyer.id, seller: seller.id, amount: 100, commission: 10, seller_net: 90, within_window: true }]);
  await wallet(buyer, 0, 0);
  await wallet(seller, 90 + deposit, 0);
  await depositLedger(seller, lot, [-deposit, deposit]);
  await seller.page.goto(lot.url);
  await expect(card(seller, lot).getByText(copy[lang].commission)).toBeVisible();
  await expect(card(seller, lot).getByText(`${copy[lang].proceeds}: 90 ${copy[lang].coins}`)).toBeVisible();
});

test('cancelling before any bid returns the character and retains the charged deposit', async ({ market }) => {
  const { seller, bidder, lang } = market;
  const buyer = await bidder();
  const lot = await chargedListing(seller, buyer);
  await action(seller.page, `main form[action="/${lang}/account/bazaar/${lot.id}/control"]`, {}, 'cancel');
  const cancelled = await waitForState(seller, lot, 'cancelled');
  await expect(cancelled.getByRole('status')).toHaveText(copy[lang].cancelled);
  await expect.poll(() => gameAsset(seller, lot), { timeout: 45_000 })
    .toMatchObject({ owner: seller.id, locked: false });
  await buyer.page.goto(`/${lang}/bazaar`);
  await expect(card(buyer, lot)).toHaveCount(0);
  // docs/contracts/OTERYN_V2_COIN_MATURITY_AMENDMENT_2026-11-29.md:52 refunds the deposit on sale or unpaid-auction annulment.
  await depositLedger(seller, lot, [-deposit]);
  await wallet(seller, 0, 0);
});

test('expiry of the payment window forfeits the reserve and refunds the seller deposit once', async ({ market }) => {
  const { seller, bidder, lang } = market;
  const buyer = await bidder();
  const lot = await chargedListing(seller, buyer);
  await credit(buyer, firstReserve);
  await bid(buyer, lot, firstMaximum);
  await expectPrice(buyer, lot, startPrice);
  // Leave enough time to observe the actual payment window before it expires.
  const deadline = await advanceClose(lot, hours * 3600 - 25);
  const awaiting = await waitForState(buyer, lot, 'awaiting_payment');
  await expect(awaiting.locator('button[value=pay]')).toBeVisible();
  const annulled = await waitForState(buyer, lot, 'annulled');
  await expect(annulled.getByRole('status')).toHaveText(copy[lang].annulled);
  await expect(annulled.locator('button[value=pay]')).toHaveCount(0);
  const disposition = await query(
    `SELECT w.buyer, w.deadline, a.disposition, a.forfeited::int, a.forfeit_operation
       FROM bazaar_auction_annulments a JOIN bazaar_auction_payment_windows w USING (listing_id)
      WHERE a.listing_id=$1`, [lot.id],
  );
  expect(disposition).toEqual([{
    buyer: buyer.id, deadline, disposition: 'ANNULLED', forfeited: firstReserve,
    forfeit_operation: expect.any(String),
  }]);
  expect(await query(
    `SELECT account_id, available_delta::int, reserved_delta::int
       FROM wallet_entries WHERE operation_id=$1 ORDER BY account_id`, [disposition[0].forfeit_operation],
  )).toEqual([
    { account_id: house, available_delta: firstReserve, reserved_delta: 0 },
    { account_id: buyer.id, available_delta: 0, reserved_delta: -firstReserve },
  ]);
  expect(await query('SELECT listing_id FROM bazaar_settlements WHERE listing_id=$1', [lot.id])).toEqual([]);
  await expect.poll(() => gameAsset(seller, lot), { timeout: 45_000 })
    .toMatchObject({ owner: seller.id, locked: false });
  await depositLedger(seller, lot, [-deposit, deposit]);
  await wallet(seller, deposit, 0);
  await wallet(buyer, 0, 0);
});

test('automatic payment shows the seller the 10% commission on a 150-coin sale', async ({ market }) => {
  const { seller, bidder, lang } = market;
  const firstBidder = await bidder();
  const winner = await bidder();
  const lot = await publish(seller, firstBidder);
  const destination = await destinationFor(seller, winner);
  await credit(firstBidder, 15);
  await credit(winner, 150);

  // At a public price of 100, the increment is one coin above the losing maximum.
  await bid(firstBidder, lot, 149);
  await bid(winner, lot, 180, destination);
  await expectPrice(winner, lot, 150);
  await wallet(firstBidder, 15, 0);
  await wallet(winner, 132, 18);

  const deadline = await advanceClose(lot);
  await waitForState(winner, lot, 'completed');
  expect(await gameAsset(winner, lot)).toMatchObject({ owner: winner.id, locked: false });
  expect(await query(
    `SELECT s.buyer, s.seller, s.amount::int, s.commission::int, s.seller_net::int,
            w.deadline, w.original_reserve::int,
            EXISTS (SELECT FROM bazaar_authority_browser_requests r
                     WHERE r.listing_id=s.listing_id AND r.action='pay') AS paid_manually
       FROM bazaar_settlements s JOIN bazaar_auction_payment_windows w USING (listing_id)
      WHERE s.listing_id=$1 AND s.completed_at IS NOT NULL`, [lot.id],
  )).toEqual([{
    buyer: winner.id, seller: seller.id, amount: 150, commission: 15, seller_net: 135,
    deadline, original_reserve: 18, paid_manually: false,
  }]);
  await wallet(winner, 0, 0);
  await wallet(seller, 135, 0);
  await depositLedger(seller, lot, []);

  await seller.page.goto(lot.url);
  const sold = card(seller, lot);
  const commission = lang === 'pl' ? 'Prowizja' : 'Commission';
  await expect(sold.getByText(new RegExp(`${commission}.*15 ${copy[lang].coins}`))).toBeVisible();
  await expect(sold.getByText(`${copy[lang].proceeds}: 135 ${copy[lang].coins}`)).toBeVisible();
  await expect(sold.getByText(new RegExp(`${commission}.*10\\s*%`)),
    'the seller can see the commission rate alongside the charge',
  ).toBeVisible();
});
