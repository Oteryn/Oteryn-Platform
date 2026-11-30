import {
  card, credit, expect, listing, prepareAuthorization, query, startPrice, submit, test, wallet,
} from './helpers.mjs';

test('BAZAAR-44 scopes same-account bid authorizations to their browser sessions', async ({ market }) => {
  const { seller, bidder, lang } = market;
  const buyer = await bidder();
  const other = await bidder(buyer);
  const lot = await listing(seller, buyer, lang, 'character');
  const maximum = 121;
  const reserve = 13;
  await credit(buyer, reserve);

  const fields = { maximum: String(maximum), buyer_character_id: lot.destination };
  await buyer.page.goto(lot.url);
  const first = await prepareAuthorization(buyer, lot, 'bid', fields);
  await other.page.goto(lot.url);
  const second = await prepareAuthorization(other, lot, 'bid', fields);
  const firstCsrf = await buyer.page.locator(first.form).locator('[name=_csrf]').inputValue();
  const secondCsrf = await other.page.locator(second.form).locator('[name=_csrf]').inputValue();
  const proofs = () => query(
    `SELECT p.operation_id, p.effect, p.sender_id, p.recipient_id, p.amount::int, p.context,
            s.csrf_token=$3 AS first_session, s.csrf_token=$4 AS second_session,
            p.verified_at IS NOT NULL AS verified, p.consumed_at IS NOT NULL AS consumed
       FROM wallet_op_authorizations p
       JOIN web_sessions s ON s.id_hash=p.session_hash AND s.account_id=p.sender_id
      WHERE p.operation_id IN ($1, $2)
      ORDER BY p.operation_id=$2`, [first.request, second.request, firstCsrf, secondCsrf],
  );
  const scope = {
    effect: 'bazaar_bid', sender_id: buyer.id, recipient_id: seller.id, amount: maximum,
    context: `${lot.id}:${lot.destination}`, verified: true, consumed: false,
  };
  const firstProof = { ...scope, operation_id: first.request, first_session: true, second_session: false };
  const secondProof = { ...scope, operation_id: second.request, first_session: false, second_session: true };
  expect(await proofs()).toEqual([firstProof, secondProof]);

  await wallet(other, reserve, 0);
  expect(await query('SELECT id FROM bazaar_bids WHERE listing_id=$1', [lot.id])).toEqual([]);

  await submit(buyer.page, first.form);
  await expect(buyer.page).toHaveURL(lot.url);
  await expect(card(buyer, lot)).toHaveAttribute('data-state', 'active');
  expect(await proofs()).toEqual([{ ...firstProof, consumed: true }, secondProof]);
  expect(await query(
    `SELECT b.account, b.maximum::int, b.leader, b.price::int,
            r.character_id, r.funding_authorization, h.amount::int AS reserve
       FROM bazaar_bids b JOIN bazaar_listings l ON l.id=b.listing_id
       JOIN bazaar_authority_bid_requests r ON r.request_id::text=b.idempotency_key AND r.listing_id=b.listing_id
       JOIN bazaar_coin_holds h ON h.id=l.reservation AND h.account_id=b.account AND NOT h.completed
      WHERE b.listing_id=$1`, [lot.id],
  )).toEqual([{
    account: buyer.id, maximum, leader: buyer.id, price: startPrice, character_id: lot.destination,
    funding_authorization: first.request, reserve,
  }]);
  await wallet(buyer, 0, reserve);
});
