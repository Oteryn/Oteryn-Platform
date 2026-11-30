import {
  bid, card, copy, expect, listing, query, startPrice, submit, test,
} from './helpers.mjs';

function maturityDate(date, lang) {
  const options = { timeZone: 'UTC', year: 'numeric', month: 'short', day: 'numeric' };
  const calendar = lang === 'pl'
    ? date.toISOString().slice(0, 10).split('-').reverse().join('.')
    : new Intl.DateTimeFormat('en-US', options).format(date);
  return `${calendar}, ${date.toISOString().slice(11, 19)} UTC`;
}

test('an item bid funded only by pending coins is refused atomically', async ({ market }) => {
  const { seller, bidder, lang } = market;
  const buyer = await bidder();
  const lot = await listing(seller, buyer, lang, 'item');
  expect(await query(
    'SELECT mature_coin_funding FROM bazaar_listings WHERE id=$1', [lot.id],
  )).toEqual([{ mature_coin_funding: true }]);

  const { page } = buyer;
  await page.goto(`/${lang}/panel/payments/coin-checkout`);
  await submit(page, 'main form:has(input[name=action][value=quote])');
  await submit(page, 'main form:has(input[name=action][value=order])');
  await expect(page).toHaveURL(new RegExp(`/native-account/coin-checkout/[a-f0-9-]+\\?lang=${lang}$`));
  const purchase = new URL(page.url()).pathname.split('/').at(-1);
  await submit(page, 'main form:has(input[name=action][value=pay])');
  await expect(page.locator('[data-payment-state]')).toHaveText(copy[lang].paid);

  const pending = () => query(
    `SELECT purchase_id, remaining::int, matures_at FROM wallet_purchase_lots
      WHERE account_id=$1 AND matures_at>clock_timestamp()`, [buyer.id],
  );
  const lots = await pending();
  expect(lots).toEqual([{ purchase_id: purchase, remaining: 1234, matures_at: expect.any(Date) }]);

  const request = await bid(buyer, lot, startPrice);
  await expect(page.getByRole('status')).toHaveText(copy[lang].immature(maturityDate(lots[0].matures_at, lang)));
  expect(await query(
    'SELECT state, leader, price::int FROM bazaar_listings WHERE id=$1', [lot.id],
  )).toEqual([{ state: 'active', leader: null, price: startPrice }]);
  expect(await query('SELECT id FROM bazaar_bids WHERE listing_id=$1', [lot.id])).toEqual([]);
  expect(await query(
    'SELECT id FROM bazaar_coin_holds WHERE id=$1 AND account_id=$2', [lot.id, buyer.id],
  )).toEqual([]);
  expect(await query(
    'SELECT consumed_at FROM wallet_op_authorizations WHERE operation_id=$1', [request],
  )).toEqual([{ consumed_at: null }]);
  expect(await pending()).toEqual(lots);
  await page.goto(lot.url);
  await expect(card(buyer, lot)).toHaveAttribute('data-state', 'active');
});
