import {createHash} from 'node:crypto';
import {expect, test} from '../fixtures.mjs';
import {csrfRejected, pool} from '../helpers.mjs';
import {catalogCommand, importGameCatalog, uuid7} from '../staff-commerce-helpers.mjs';
import {player, query, seededStaff, unique} from '../staff-rbac-helpers.mjs';

async function fitsViewport(page) {
  expect(await page.evaluate(() => document.documentElement.scrollWidth))
    .toBeLessThanOrEqual(page.viewportSize().width);
}

async function ledgerEntry(db, account, kind, available, reserved, reference = null) {
  const operation = uuid7();
  const amount = ['transfer', 'reserve', 'release'].includes(kind) ? Math.abs(available) : available;
  await db.query('INSERT INTO wallet_operations(id, kind, account_id, amount, reference_id) VALUES ($1,$2,$3,$4,$5)', [
    operation, kind, account, amount, reference,
  ]);
  await db.query(
    'INSERT INTO wallet_entries(id, operation_id, account_id, available_delta, reserved_delta) VALUES ($1,$2,$3,$4,$5)',
    [uuid7(), operation, account, available, reserved],
  );
  return {operation, available, reserved};
}

// Project committed Platform records without invoking a Game purchase or delivery.
async function orderFixture(db, buyer) {
  const revision = createHash('sha256').update(buyer).digest('hex');
  const offer = 'commerce.panel.fixture';
  await db.query("INSERT INTO store_price_list_imports(catalog_revision,canonical_bytes,imported_by) VALUES ($1,'{}',$2)", [revision, buyer]);
  await db.query("INSERT INTO store_offers(catalog_revision,offer_key,currency,unit_price,max_quantity,purchasable,canonical_bytes) VALUES ($1,$2,'COINS',17,1,true,'{}')", [revision, offer]);

  const orders = [];
  for (let age = 0; age < 26; age++) {
    const order = uuid7(), request = uuid7(), line = uuid7();
    const debit = await ledgerEntry(db, buyer, 'store_purchase', -17, 0);
    await db.query("INSERT INTO store_purchase_requests(purchase_request_id,account_id,request_bytes,request_digest,result,answer_bytes) VALUES ($1,$2,'{}',$3,'ACCEPTED','{}')", [request, buyer, revision]);
    await db.query(`INSERT INTO store_orders(order_id,purchase_request_id,account_id,character_id,world_id,wallet_operation_id,wallet_idempotency_key,currency,total_price,created_at)
      VALUES ($1,$2,$3,$4,$5,$6,$7,'COINS',17,now()-$8::int*interval '1 day')`, [order, request, buyer, uuid7(), uuid7(), debit.operation, order, age]);
    await db.query('INSERT INTO store_order_lines(line_id,order_id,catalog_revision,offer_key,quantity,unit_price) VALUES ($1,$2,$3,$4,1,17)', [line, order, revision, offer]);
    await db.query(`INSERT INTO store_fulfilment_units(entitlement_id,line_id,unit_index,account_id,product_id,product_version,unit_kind,grant_key,grant_revision,quantity,state)
      VALUES ($1,$2,0,$3,'premium.first','1','PREMIUM_TIME','test','1',1,'DELIVERY_PENDING')`, [uuid7(), line, buyer]);
    if (age === 0) {
      await db.query(`INSERT INTO store_fulfilment_units(entitlement_id,line_id,unit_index,account_id,product_id,product_version,unit_kind,grant_key,grant_revision,quantity,state)
        VALUES ($1,$2,1,$3,'premium.second','1','PREMIUM_TIME','test','1',1,'CLAIMED')`, [uuid7(), line, buyer]);
    }
    orders.push({order, debit});
  }
  return {offer, orders};
}

test('buyers see paged order statuses and their own wallet movements', async ({page, browser}, info) => {
  const lang = info.project.metadata.locale;
  const buyer = await player(page, lang);
  const otherContext = await browser.newContext({
    baseURL: new URL(page.url()).origin, locale: lang, viewport: info.project.use.viewport,
  });
  const db = pool();
  try {
    const other = await otherContext.newPage();
    await player(other, lang);
    const conn = await db.connect();
    let fixture, movements;
    try {
      await conn.query('BEGIN');
      await conn.query('INSERT INTO wallet_accounts(account_id) VALUES ($1)', [buyer.id]);
      const credit = await ledgerEntry(conn, buyer.id, 'top_up', 500, 0);
      fixture = await orderFixture(conn, buyer.id);
      const hold = uuid7();
      movements = [
        fixture.orders[0].debit,
        credit,
        await ledgerEntry(conn, buyer.id, 'transfer', -7, 0),
        await ledgerEntry(conn, buyer.id, 'reserve', -12, 12, hold),
        await ledgerEntry(conn, buyer.id, 'release', 12, -12, hold),
        await ledgerEntry(conn, buyer.id, 'adjustment', -3, 0),
      ];
      await conn.query('COMMIT');
    } catch (error) {
      await conn.query('ROLLBACK');
      throw error;
    } finally {
      conn.release();
    }

    const list = `/${lang}/account/store-orders`;
    const newest = `${list}/${fixture.orders[0].order}`;
    const oldest = `${list}/${fixture.orders.at(-1).order}`;
    const mixed = lang === 'pl' ? 'Status zamówienia: Różne stany dostawy' : 'Order status: Mixed delivery states';
    expect((await page.goto(list)).status()).toBe(200);
    await expect(page.getByRole('link', {name: fixture.offer})).toHaveCount(25);
    await expect(page.locator('main article').filter({has: page.locator(`a[href="${newest}"]`)})).toContainText(mixed);
    await fitsViewport(page);
    await page.locator('main a[href^="?before="]').click();
    await expect(page.getByRole('link', {name: fixture.offer})).toHaveCount(1);
    await expect(page.locator(`a[href="${oldest}"]`)).toBeVisible();
    await expect(page.locator(`a[href="${newest}"]`)).toHaveCount(0);
    expect((await page.goto(newest)).status()).toBe(200);
    await expect(page.locator('main')).toContainText(mixed);
    await expect(page.locator('article').filter({hasText: 'premium.first'}))
      .toContainText(lang === 'pl' ? 'Oczekuje na dostawę' : 'Awaiting delivery');
    await expect(page.locator('article').filter({hasText: 'premium.second'}))
      .toContainText(lang === 'pl' ? 'Odebrano' : 'Claimed');
    await fitsViewport(page);
    expect((await other.goto(list)).status()).toBe(200);
    await expect(other.getByRole('link', {name: fixture.offer})).toHaveCount(0);
    expect((await other.goto(newest)).status()).toBe(404);

    const history = `/${lang}/shop/history`;
    expect((await page.goto(history)).status()).toBe(200);
    expect((await other.goto(history)).status()).toBe(200);
    const observed = new Set();
    for (let index = 0; index < 2; index++) {
      for (const {operation, available, reserved} of movements) {
        const selector = `[data-wallet-operation="${operation}"]`;
        const entry = page.locator(selector);
        if (await entry.count()) {
          await expect(entry).toContainText(`${available} / ${reserved}`);
          observed.add(operation);
        }
        await expect(other.locator(selector)).toHaveCount(0);
      }
      if (observed.size === movements.length) break;
      const older = page.locator('a[href*="/shop/history?before="]');
      if (!(await older.count())) break;
      await older.click();
    }
    expect(observed.size).toBe(movements.length);
  } finally {
    await otherContext.close();
    await db.end();
  }
});

test('staff stage a new offer with existing grants and a recorded reason', async ({page, browser}, info) => {
  const lang = info.project.metadata.locale;
  const admin = await seededStaff(page, lang, 'platform_admin');
  const peer = await browser.newContext({
    baseURL: new URL(page.url()).origin, locale: lang, viewport: info.project.use.viewport,
  });
  const [previous] = await query('SELECT catalog_revision,activated_by,created_at::text,updated_at::text FROM store_active_catalog WHERE id=1');
  try {
    const reviewer = await peer.newPage();
    const reviewerId = await seededStaff(reviewer, lang, 'platform_admin');
    const source = `commerce.${unique()}`, offer = `commerce.${unique()}`;
    const revision = importGameCatalog(admin, source, 21);
    expect(catalogCommand(['approve', catalogCommand(['activate', revision], admin)], reviewerId)).toBe(revision);
    await peer.clearCookies();
    await seededStaff(reviewer, lang, 'security_admin');
    const url = `/admin/store-catalog?lang=${lang}`;
    expect((await reviewer.goto(url)).status()).toBe(403);
    expect((await page.goto(url)).status()).toBe(200);
    const form = page.locator('article').filter({has: page.getByRole('heading', {name: source})}).locator('form');
    await form.locator('[name=new_offer]').fill(offer);
    await form.locator('[name=price]').fill('31');
    await form.locator('[name=reason]').selectOption('new_offer');
    const fields = await form.evaluate(form => Object.fromEntries(new FormData(form)));
    await fitsViewport(page);
    await csrfRejected(page, url, fields);
    const headers = {origin: new URL(page.url()).origin};
    for (const invalid of [{new_offer: source}, {new_offer: 'INVALID'}, {price: '0'}, {reason: ''}]) {
      const response = await page.request.post(url, {form: {...fields, ...invalid}, headers, maxRedirects: 0});
      expect(response.status()).toBe(422);
    }
    await form.getByRole('button').click();
    const heading = lang === 'pl' ? 'Propozycje nowych ofert' : 'New offer proposals';
    const proposals = page.locator('section').filter({has: page.getByRole('heading', {name: heading})});
    await expect(proposals).toContainText(`${offer} · 31 COINS`);
    await expect(proposals).toContainText(source);
    const replay = await page.request.post(url, {form: fields, headers, maxRedirects: 0});
    expect(replay.status()).toBe(303);
    const audit = await query(
      "SELECT staff_reason,before,after FROM audit_log WHERE actor=$1 AND action='store.catalog.offer.staged'",
      [admin],
    );
    expect(audit).toHaveLength(1);
    expect(audit[0]).toMatchObject({
      staff_reason: 'new_offer',
      before: {revision, offer: null},
      after: {offer, source_offer: source, unit_price: 31},
    });
    expect(await query('SELECT 1 FROM store_offers WHERE offer_key=$1', [offer])).toEqual([]);
    expect(await query('SELECT catalog_revision FROM store_active_catalog WHERE id=1')).toEqual([{catalog_revision: revision}]);
  } finally {
    await query('UPDATE store_active_catalog SET catalog_revision=$1,activated_by=$2,created_at=$3,updated_at=$4 WHERE id=1',
      [previous.catalog_revision, previous.activated_by, previous.created_at, previous.updated_at]);
    await peer.close();
  }
});
