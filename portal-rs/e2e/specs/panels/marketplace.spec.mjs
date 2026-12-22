import {createHash, randomBytes, randomUUID} from 'node:crypto';
import {expect, test} from '../../fixtures.mjs';
import {pool} from '../../helpers.mjs';
import {actor as gameActor, listing} from '../../game-sim-helpers.mjs';

const origin = process.env.PORTAL_E2E_ORIGIN || 'https://localhost:18443';
const labels = {
  pl: {title: 'Aktywność na Bazarze', matched: 'Dopasowano', leading: 'Prowadzisz w licytacji', outbid: 'W licytacji prowadzi inny gracz', settling: 'Licytacja zamknięta, trwa rozliczenie', unavailable: /Operacje gry.*są niedostępne/},
  en: {title: 'Bazaar activity', matched: 'Matched', leading: 'You are the highest bidder', outbid: 'Another player leads the auction', settling: 'The auction is closed and being settled', unavailable: /Live Game custody.*unavailable/},
};

async function actor(db, context, locale) {
  const {rows: [{id}]} = await db.query(
    `INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
     VALUES ($1,'marketplace-test-only','active',now(),$2) RETURNING id`,
    [`${randomUUID()}@example.test`, locale],
  );
  const session = randomBytes(32).toString('hex');
  const csrf = randomBytes(32).toString('hex');
  await db.query(
    `INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token,authorization_generation)
     SELECT $1,id,now()+interval '15 minutes',now()+interval '1 hour','marketplace test',$3,native_security_generation
     FROM accounts WHERE id=$2`,
    [createHash('sha256').update(session).digest(), id, csrf],
  );
  return {id, csrf, signIn: () => context.addCookies([{
    name: '__Host-oteryn_session', value: session, url: origin, secure: true, httpOnly: true,
  }])};
}

test('players see only their Bazaar listing, bid and settlement records', async ({page}, info) => {
  const lang = info.project.metadata.locale;
  const label = labels[lang];
  const route = `/${lang}/account/bazaar/activity`;
  const db = pool();
  const item = randomUUID();
  const character = randomUUID();
  let seller, buyer, stranger;
  try {
    seller = await actor(db, page.context(), lang);
    buyer = await actor(db, page.context(), lang);
    stranger = await actor(db, page.context(), lang);
    await db.query(
      `INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,ends_at)
       VALUES ($1,$3,'item','auction','coins',113,false,now()),
              ($2,$3,'character','auction','coins',117,false,now())`,
      [item, character, seller.id],
    );
    await db.query(
      `INSERT INTO bazaar_bids(id,listing_id,account,maximum,idempotency_key,leader,price,ends_at)
       VALUES ($1,$2,$3,347,'panel-fixture',$3,117,now())`,
      [randomUUID(), character, buyer.id],
    );
    await db.query(
      `INSERT INTO bazaar_settlements(id,listing_id,buyer,seller,currency,amount,commission,seller_net,reservation,idempotency_key)
       VALUES ($1,$2,$3,$4,'coins',117,11,106,$5,'panel-fixture')`,
      [randomUUID(), character, buyer.id, seller.id, randomUUID()],
    );
    await db.query(
      `INSERT INTO bazaar_item_sales(id,listing_id,buyer,seller,gross_amount,fee_amount)
       VALUES ($1,$2,$3,$4,113,11)`,
      [randomUUID(), item, buyer.id, seller.id],
    );
  } finally {
    await db.end();
  }

  expect((await page.request.get(route, {maxRedirects: 0})).status()).toBe(303);
  await seller.signIn();
  expect((await page.goto(`/account?lang=${lang}`)).status()).toBe(200);
  const link = page.locator('nav[data-panel="player"]').getByRole('link', {name: label.title});
  await expect(link).toHaveAttribute('href', route);
  await link.click();
  await expect(page.getByRole('heading', {name: label.title})).toBeVisible();
  const records = (section, listing) => page.locator(`[data-activity="${section}"] [data-listing="${listing}"]`);
  await expect(records('listings', item)).toContainText('113');
  await expect(records('listings', character)).toContainText('117');
  await expect(records('settlements', character)).toContainText('117');
  await expect(records('settlements', item)).toContainText(label.matched);
  await expect(records('bids', character)).toHaveCount(0);
  await expect(page.locator('main [role=status]')).toHaveText(label.unavailable);
  await expect(page.locator('main form')).toHaveCount(0);
  await expect(page.locator('main time').first()).toHaveAttribute('datetime', /Z$/);
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(info.project.use.viewport.width);

  await buyer.signIn();
  expect((await page.goto(route)).status()).toBe(200);
  await expect(records('bids', character)).toContainText('347');
  await expect(records('settlements', character)).toBeVisible();
  await expect(records('listings', character)).toHaveCount(0);
  await records('bids', character).getByRole('link').click();
  await expect(page).toHaveURL(`${origin}${route}?listing=${character}`);
  expect((await page.request.get(`${route}?listing=invalid`)).status()).toBe(400);
  expect((await page.request.get(`${route}?account=${seller.id}`)).status()).toBe(400);
  expect((await page.request.post(route, {form: {}})).status()).toBe(403);
  expect((await page.request.post(route, {form: {_csrf: buyer.csrf}})).status()).toBe(405);

  await stranger.signIn();
  expect((await page.request.get(`${route}?listing=${character}`)).status()).toBe(404);
  expect((await page.goto(route)).status()).toBe(200);
  await expect(page.locator('main [data-listing]')).toHaveCount(0);
});

test('a bidder sees their place in item and character auctions @i18n @layout', async ({page}, info) => {
  const lang = info.project.metadata.locale;
  const label = labels[lang];
  const route = `/${lang}/account/bazaar/activity`;
  const db = pool();
  const [item, character] = [randomUUID(), randomUUID()];
  // Longer than any digit run in an identifier or a timestamp.
  const leaderMaximum = '913913913913913';
  try {
    const seller = await actor(db, page.context(), lang);
    const bidder = await actor(db, page.context(), lang);
    const rival = await actor(db, page.context(), lang);
    for (const [id, kind, currency, leader] of [
      [item, 'item', 'gold', bidder.id], [character, 'character', 'coins', rival.id],
    ]) {
      await db.query(
        `INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,ends_at,state,leader,leader_max,reservation)
         VALUES ($1,$2,$3,'auction',$4,117,false,now()+interval '1 day','active',$5,$6,$1)`,
        [id, seller.id, kind, currency, leader, leaderMaximum],
      );
      await db.query(
        `INSERT INTO bazaar_bids(id,listing_id,account,maximum,idempotency_key,leader,price,ends_at)
         VALUES ($1,$2,$3,347,'standing-fixture',$3,117,now())`,
        [randomUUID(), id, bidder.id],
      );
    }
    await bidder.signIn();
    expect((await page.goto(route)).status()).toBe(200);
    await expect(page.locator('html')).toHaveAttribute('lang', lang);
    const bid = listing => page.locator(`[data-activity="bids"] [data-listing="${listing}"]`);
    await expect(bid(item)).toContainText(label.leading);
    await expect(bid(character)).toContainText(label.outbid);
    await expect(page.locator('main')).not.toContainText(leaderMaximum);
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(info.project.use.viewport.width);

    // Bidding is over, but the listing stays active until it is settled.
    await db.query("UPDATE bazaar_listings SET ends_at=now()-interval '1 minute' WHERE id = ANY($1)", [[item, character]]);
    expect((await page.goto(route)).status()).toBe(200);
    for (const listing of [item, character]) {
      await expect(bid(listing)).toContainText(label.settling);
      await expect(bid(listing)).not.toContainText(label.leading);
      await expect(bid(listing)).not.toContainText(label.outbid);
    }

    await seller.signIn();
    expect((await page.goto(route)).status()).toBe(200);
    await expect(page.locator('[data-activity="listings"] li')).toHaveCount(2);
    await expect(page.locator('main [data-standing]')).toHaveCount(0);
  } finally {
    await db.query("UPDATE bazaar_listings SET state='cancelled' WHERE id = ANY($1)", [[item, character]]);
    await db.end();
  }
});

test('activity reports recorded delivery refusal and the latest cancellation request', async ({page, browser}, info) => {
  const lang = info.project.metadata.locale;
  const route = `/${lang}/account/bazaar/activity`;
  const db = pool();
  const coins = randomUUID();
  let gold, cancelled;
  const refusal = 'CHAR_CMD_BAZAAR_DESTINATION_UNAVAILABLE';
  let seller, buyer, requestedAt;
  try {
    buyer = await actor(db, page.context(), lang);
    const gameSeller = await gameActor(browser, info, {mfa: true});
    let other;
    try {
      // Activate through the fake Game so every item has verified escrow
      // evidence even when the global moderation policy contains rules.
      ({id: gold} = await listing(gameSeller, buyer, lang));
      ({id: cancelled} = await listing(gameSeller, buyer, lang));
      ({id: other} = await listing(gameSeller, buyer, lang));
      const cookies = await gameSeller.context.cookies(origin);
      seller = {id: gameSeller.id, signIn: () => page.context().addCookies(cookies)};
    } finally {
      await gameSeller.context.close();
    }
    await db.query(
      `INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,ends_at,state,created_at,updated_at)
       VALUES ($1,$2,'character','auction','coins',100,false,now(),'awaiting_delivery','2026-01-01','2026-01-01')`,
      [coins, seller.id],
    );
    await db.query(
      `UPDATE bazaar_listings SET currency='gold', state='awaiting_delivery',
          created_at='2026-01-01', updated_at='2026-01-01' WHERE id=$1`, [gold],
    );
    await db.query(
      `UPDATE bazaar_listings SET created_at='2026-01-01', updated_at='2026-01-01' WHERE id=$1`, [cancelled],
    );
    await db.query(
      `UPDATE bazaar_listings SET created_at='2026-02-02', updated_at='2026-02-02' WHERE id=$1`, [other],
    );
    await db.query(
      `INSERT INTO bazaar_authority_assets
        (listing_id,request_id,world_id,seller_character_id,asset_id,expected_revision,
         session_hash,quantity,publication_consent,input_binding,refusal_code)
       VALUES ($1,$1,$1,$1,$1,1,decode(repeat('00',32),'hex'),1,true,'activity-fixture',$2)`,
      [coins, refusal],
    );
    await db.query('UPDATE bazaar_authority_assets SET refusal_code=$2 WHERE listing_id=$1', [gold, refusal]);
    // Hold this listing before setting the flag so reconciliation cannot complete the cancellation.
    // Keep the hold older than the request so the panel must use the cancellation timestamp.
    await db.query(
      `INSERT INTO bazaar_moderation_holds(listing_id,revision,actor,reason,created_at,updated_at)
       VALUES ($1,1,$2,'Fixture moderation hold','2026-01-01','2026-01-01')`,
      [cancelled, seller.id],
    );
    await db.query('UPDATE bazaar_authority_assets SET cancel_requested=true WHERE listing_id=$1', [cancelled]);
    await db.query(
      `INSERT INTO bazaar_settlements(id,listing_id,buyer,seller,currency,amount,commission,seller_net,reservation,idempotency_key)
       VALUES ($1,$1,$2,$3,'coins',100,10,90,$1,'refused-sale')`,
      [coins, buyer.id, seller.id],
    );
    await db.query(
      `INSERT INTO bazaar_authority_gold_sales(id,listing_id,buyer,seller,gross_amount,fee_amount,seller_amount,hold_id,hold_revision)
       VALUES ($1,$1,$2,$3,100,3,97,$1,1)`,
      [gold, buyer.id, seller.id],
    );
    // Escrow activation records a real audit timestamp. Put the historical
    // cancellation after it and the unrelated resume after the cancellation.
    const {rows: [{requested_at}]} = await db.query(
      "SELECT date_trunc('second', clock_timestamp()) + interval '1 second' AS requested_at",
    );
    requestedAt = requested_at.toISOString().replace('.000Z', 'Z');
    await db.query(
      `INSERT INTO bazaar_authority_browser_requests(request_id,listing_id,actor,action,created_at)
       VALUES ($1,$3,$4,'cancel',$5),($2,$3,$4,'resume',$5::timestamptz + interval '1 day')`,
      [randomUUID(), randomUUID(), cancelled, seller.id, requestedAt],
    );
  } finally {
    await db.end();
  }

  await buyer.signIn();
  for (const listing of [coins, gold]) {
    expect((await page.goto(`${route}?listing=${listing}`)).status()).toBe(200);
    await expect(page.locator('[data-activity="settlements"] li')).toContainText(
      lang === 'pl' ? 'Dostawa odrzucona' : 'Delivery refused',
    );
    await expect(page.locator('[data-activity="settlements"] li')).not.toContainText(
      lang === 'pl' ? 'Oczekuje na rozliczenie' : 'Settlement pending',
    );
    await expect(page.locator('main')).not.toContainText(refusal);
  }
  expect((await page.request.get(`${route}?listing=${cancelled}`)).status()).toBe(404);

  await seller.signIn();
  expect((await page.goto(route)).status()).toBe(200);
  const newest = page.locator('[data-activity="listings"] li').first();
  await expect(newest).toHaveAttribute('data-listing', cancelled);
  await expect(newest).toContainText(lang === 'pl' ? 'Zlecono anulowanie' : 'Cancellation requested');
  await expect(newest.locator('time')).toHaveAttribute('datetime', requestedAt);
});
