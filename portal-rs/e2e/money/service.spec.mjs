// Store SERVICE offers over the real HTTP listeners. The tests play the Game: it buys for
// the player, reads the delivery intent and answers with a receipt.
import { createHash } from 'node:crypto';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { expect, test } from '../fixtures.mjs';
import { pool, submit } from '../helpers.mjs';
import { gameJson, gamePeer, portalCommand as outboxCommand, seededPlayer } from '../outbox-helpers.mjs';
import { paidTopup } from '../staff-commerce-helpers.mjs';
import { query } from '../staff-rbac-helpers.mjs';
import { publishFixturePortfolio, uuid7 } from '../game-sim-helpers.mjs';
import {
  balance, creditEvidence, formAt, loginSeeded, paymentEvent, portalCommand, postForm, seedAccount, topUp, webhook,
} from './fixtures.mjs';
import { issuer, privateStoreClient, store, storeAuthority, storeFixture } from './store-client.mjs';

const fixture = name => storeFixture(name, 'store-service-v1');
const blessing = 'store:blessing:twist_of_fate';
const nameChange = 'store:character-name-change';
const hireling = 'store:hireling:1001';
const hirelingRename = 'store:hireling:25438';
const boost = 'store:xp-boost-1';
const wildcards = 'store:prey-wildcards-20';
const outfit = 'store:outfit:citizen';
const mount = 'store:mount:war_bear';
const premium = 'store:premium-time';

const texts = {
  en: {
    delta: 'Available / reserved change', purchase: 'Store purchase', refund: 'Store refund',
    history: {
      DELIVERY_PENDING: 'Awaiting Game delivery', DELIVERED: 'Game delivery confirmed',
      REFUNDED: 'Refused by Game, purchase cancelled', MANUAL_REVIEW: 'Delivery requires support review',
    },
    order: {
      DELIVERY_PENDING: 'Awaiting delivery', DELIVERED: 'Delivered',
      REFUNDED: 'Purchase cancelled', MANUAL_REVIEW: 'Under manual review',
    },
    accepted: 'Latest receipt accepted', rejected: 'Latest receipt rejected',
    returned: 'The refund is in your coin history.',
    reasons: {
      STORE_SERVICE_NAME_UNAVAILABLE: 'The new name is taken or not allowed.',
      STORE_SERVICE_LIMIT_REACHED: 'This service would exceed a limit in the game.',
      STORE_SERVICE_TARGET_INELIGIBLE: 'The character or hireling can no longer receive this service.',
      STORE_SERVICE_ALREADY_OWNED: 'You already have this service.',
    },
    // The site's error page shows the text of the service module.
    conflict: {
      title: 'Change conflict', description: 'The character, the price or another request has changed. Reload the page and check your recent requests before you try again.',
    },
    recorded: 'Request recorded',
  },
  pl: {
    delta: 'Zmiana dostępnych / zarezerwowanych', purchase: 'Zakup w sklepie', refund: 'Zwrot ze sklepu',
    history: {
      DELIVERY_PENDING: 'Oczekuje na dostawę w grze', DELIVERED: 'Potwierdzono dostawę w grze',
      REFUNDED: 'Odrzucone przez grę, zakup anulowano',
      MANUAL_REVIEW: 'Dostawa wymaga weryfikacji przez zespół wsparcia',
    },
    order: {
      DELIVERY_PENDING: 'Oczekuje na dostawę', DELIVERED: 'Dostarczono',
      REFUNDED: 'Zakup anulowano', MANUAL_REVIEW: 'W trakcie ręcznej weryfikacji',
    },
    accepted: 'Ostatnie potwierdzenie przyjęto', rejected: 'Ostatnie potwierdzenie odrzucono',
    returned: 'Zwrot znajdziesz w historii coinów.',
    reasons: {
      STORE_SERVICE_NAME_UNAVAILABLE: 'Nowa nazwa jest zajęta lub niedozwolona.',
      STORE_SERVICE_LIMIT_REACHED: 'Ta usługa przekroczyłaby limit w grze.',
      STORE_SERVICE_TARGET_INELIGIBLE: 'Postać lub najemnik nie może już otrzymać tej usługi.',
      STORE_SERVICE_ALREADY_OWNED: 'Masz już tę usługę.',
    },
    conflict: {
      title: 'Konflikt zmian', description: 'Postać, cena lub inne zgłoszenie uległy zmianie. Odśwież stronę i sprawdź ostatnie zgłoszenia, zanim spróbujesz ponownie.',
    },
    recorded: 'Zgłoszenie zapisane',
  },
};

// The contract example plus one offer of every group it leaves out.
function priceList() {
  const document = fixture('price-list.valid.json');
  const unit = document.offers.find(offer => offer.offer_key === nameChange).units[0];
  const add = (key, price, changes = {}) => document.offers.push({
    offer_key: key, currency: 'COINS', unit_price: String(price), max_quantity: 1, purchasable: true,
    units: [{ ...unit, grant_key: key, ...changes }],
  });
  add(hireling, 120);
  add(hirelingRename, 40);
  add(boost, 30);
  add(wildcards, 60);
  add(outfit, 90, {
    product_id: 'oteryn.store.outfit_unlock', unit_kind: 'COSMETIC', grant_key: 'oteryn:outfit.citizen',
  });
  add(mount, 95, {
    product_id: 'oteryn.store.mount_unlock', unit_kind: 'COSMETIC', grant_key: 'oteryn:mount.war_bear',
  });
  add(premium, 50, { product_id: 'oteryn.premium_time', unit_kind: 'PREMIUM_TIME', grant_key: 'premium_time' });
  return document;
}

const offers = Object.fromEntries(priceList().offers.map(offer => [offer.offer_key, {
  price: Number(offer.unit_price), grant: offer.units[0].grant_key,
}]));

async function activatePriceList(command) {
  const directory = mkdtempSync(path.join(os.tmpdir(), 'portal-e2e-money-services-'));
  try {
    const file = path.join(directory, 'price-list.json');
    const document = priceList();
    writeFileSync(file, JSON.stringify(document));
    const result = JSON.parse(await command(['seed', 'store-catalog', JSON.stringify({ file })]));
    expect(result).toMatchObject({
      catalogRevision: expect.stringMatching(/^[a-f0-9]{64}$/), offers: document.offers.length, active: true,
    });
    return result.catalogRevision;
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
}

async function fundedBuyer(page, lang) {
  const buyer = seedAccount(lang);
  await loginSeeded(page, lang, buyer);
  const payment = await topUp(page, lang);
  expect((await webhook(page, paymentEvent(payment))).status).toBe(204);
  await creditEvidence(payment.id, buyer.id);
  const [{ available_delta: coins }] = await query(
    'SELECT available_delta FROM wallet_entries WHERE operation_id=$1', [payment.id],
  );
  return { ...buyer, coins: Number(coins), character: uuid7(), world: uuid7() };
}

function purchaseRequest(buyer, revision, offer) {
  return {
    ...fixture('purchase-request.name-change.json'),
    purchase_request_id: uuid7(),
    account_id: buyer.id,
    character_id: buyer.character,
    world_id: buyer.world,
    catalog_revision: revision,
    offer_key: offer,
    unit_price: String(offers[offer].price),
  };
}

function ordered(request, body, offer) {
  const answer = JSON.parse(body);
  expect(answer).toMatchObject({
    purchase_request_id: request.purchase_request_id, result: 'ACCEPTED', total_price: String(offers[offer].price),
    units: [{ unit_kind: 'SERVICE' }],
  });
  expect(answer.units).toHaveLength(1);
  const [{ entitlement_id: entitlement, delivery_operation_id: operation }] = answer.units;
  return {
    offer, entitlement, operation, order: answer.order_id, purchase: request.purchase_request_id,
    left: Number(answer.available_after),
  };
}

async function buy(game, buyer, revision, offer) {
  const request = purchaseRequest(buyer, revision, offer);
  const response = await game.post('/purchases', request);
  expect(response.status).toBe(200);
  return ordered(request, response.body, offer);
}

const readRequest = operation => ({
  contract_version: 1,
  operation: 'ReadStoreOperationIntentV1',
  source_authority: storeAuthority,
  issuer_authority: issuer,
  operation_kind: 'DELIVER',
  operation_id: operation,
});

// The receipt binds the exact intent bytes, as Game does before it decides.
async function decide(game, buyer, order, name, changes = {}) {
  const response = await game.post('/operations/read', readRequest(order.operation));
  expect(response.status).toBe(200);
  expect(JSON.parse(response.body)).toMatchObject({
    operation_id: order.operation, order_id: order.order, entitlement_id: order.entitlement,
    account_id: buyer.id, character_id: buyer.character, world_id: buyer.world,
    product_id: 'oteryn.store.character_service', unit_kind: 'SERVICE',
    offer_key: order.offer, grant_key: offers[order.offer].grant, quantity: 1,
  });
  return {
    ...fixture(name),
    operation_id: order.operation,
    binding_digest: createHash('sha256').update(response.body).digest('hex'),
    account_id: buyer.id,
    entitlement_id: order.entitlement,
    decided_at: String(Math.floor(Date.now() / 1000)),
    ...changes,
  };
}

async function publish(game, receipt) {
  const response = await game.post('/operations/receipt', receipt);
  expect(response.status).toBe(200);
  expect(JSON.parse(response.body)).toEqual({ contract_version: 1, result: 'accepted' });
}

// One row per operation of the entitlement, so an extra CLAIM or a second delivery shows here.
async function expectUnit(order, state, operation) {
  expect(await query(
    `SELECT u.state, u.unit_kind, u.grant_key, u.refund_owed, o.operation_id, o.operation_kind, o.state AS operation_state
     FROM store_fulfilment_units u JOIN store_operations o USING (entitlement_id) WHERE u.entitlement_id=$1`,
    [order.entitlement],
  )).toEqual([{
    state, unit_kind: 'SERVICE', grant_key: offers[order.offer].grant, refund_owed: null,
    operation_id: order.operation, operation_kind: 'DELIVER', operation_state: operation,
  }]);
}

async function expectCapacity(order, held) {
  expect(await query('SELECT amount FROM wallet_incoming_capacity WHERE id=$1', [order.entitlement]))
    .toEqual(held ? [{ amount: String(offers[order.offer].price) }] : []);
}

async function expectReceipts(order, codes) {
  expect(await query('SELECT result_code FROM store_receipts WHERE operation_id=$1', [order.operation]))
    .toEqual(codes.map(result_code => ({ result_code })));
}

const debit = order => ({
  id: order.purchase, kind: 'store_purchase', available_delta: String(-offers[order.offer].price), reserved_delta: '0',
});
const refund = order => ({
  id: order.entitlement, kind: 'store_reversal', available_delta: String(offers[order.offer].price), reserved_delta: '0',
});

async function expectLedger(buyer, entries) {
  const rows = await query(
    `SELECT o.id, o.kind, e.available_delta, e.reserved_delta
     FROM wallet_entries e JOIN wallet_operations o ON o.id=e.operation_id
     WHERE e.account_id=$1 AND o.kind<>'top_up'`, [buyer.id],
  );
  const byId = (left, right) => left.id < right.id ? -1 : 1;
  expect(rows.sort(byId)).toEqual([...entries].sort(byId));
}

const historyEntry = (page, operation) => page.locator(`main article[data-wallet-operation="${operation}"]`);

// The page must already show the coin history.
async function expectPurchaseInHistory(page, lang, order, state) {
  const text = texts[lang];
  const { price, grant } = offers[order.offer];
  const entry = historyEntry(page, order.purchase);
  await expect(entry.getByRole('heading', { level: 2 })).toHaveText(text.purchase);
  await expect(entry).toContainText(`${text.delta}: -${price} / 0`);
  await expect(entry.getByRole('heading', { level: 3 })).toHaveText(`${grant} × 1`);
  await expect(entry.getByText(text.history[state], { exact: true })).toBeVisible();
  await expect(entry.getByText(order.operation, { exact: true })).toBeVisible();
  const credit = historyEntry(page, order.entitlement);
  if (state === 'REFUNDED') {
    await expect(credit).toHaveCount(1);
    await expect(credit.getByRole('heading', { level: 2 })).toHaveText(text.refund);
    await expect(credit).toContainText(`${text.delta}: ${price} / 0`);
  } else {
    await expect(credit).toHaveCount(0);
  }
}

async function expectOrderPage(page, lang, order, state, ...lines) {
  expect((await page.goto(`/${lang}/account/store-orders/${order.order}`)).status()).toBe(200);
  const unit = page.locator('main section article');
  await expect(unit).toHaveCount(1);
  for (const line of [texts[lang].order[state], ...lines]) {
    await expect(unit.getByText(line, { exact: true })).toBeVisible();
  }
  if (state !== 'REFUNDED') await expect(unit.getByText(texts[lang].returned)).toHaveCount(0);
}

// A stored refusal: the answer Game gets again on a retry, and nothing bought.
async function expectRefused(request, result) {
  expect(await query('SELECT result FROM store_purchase_requests WHERE purchase_request_id=$1', [request]))
    .toEqual([{ result }]);
  expect(await query('SELECT order_id FROM store_orders WHERE purchase_request_id=$1', [request])).toEqual([]);
}

let game;
test.afterEach(() => {
  game?.close();
  game = undefined;
});

test('one service of every group is bought, applied and shown with one debit and one receipt', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const buyer = await fundedBuyer(page, lang);
  const revision = await activatePriceList(portalCommand);
  game = privateStoreClient();
  const orders = [];
  let left = buyer.coins;
  for (const offer of [blessing, nameChange, hireling, boost, wildcards]) {
    const order = await buy(game, buyer, revision, offer);
    left -= offers[offer].price;
    expect(order.left, offer).toBe(left);
    await expectUnit(order, 'DELIVERY_PENDING', 'PENDING');
    await expectCapacity(order, true);
    orders.push(order);
  }
  await balance(page, lang, buyer.id, left);
  for (const order of orders) await expectPurchaseInHistory(page, lang, order, 'DELIVERY_PENDING');
  await expectOrderPage(page, lang, orders[0], 'DELIVERY_PENDING');

  for (const order of orders) {
    await publish(game, await decide(game, buyer, order, 'receipt.blessing.committed.json'));
    await expectUnit(order, 'DELIVERED', 'COMMITTED');
    await expectCapacity(order, false);
    await expectReceipts(order, ['STORE_OK']);
  }
  await expectLedger(buyer, orders.map(debit));
  await balance(page, lang, buyer.id, left);
  for (const order of orders) await expectPurchaseInHistory(page, lang, order, 'DELIVERED');
  for (const order of orders) await expectOrderPage(page, lang, order, 'DELIVERED', texts[lang].accepted);
});

test('a lost purchase answer and a lost receipt answer are retried into one debit and one effect', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const buyer = await fundedBuyer(page, lang);
  const revision = await activatePriceList(portalCommand);
  game = privateStoreClient();
  const request = purchaseRequest(buyer, revision, blessing);
  await game.lose('/purchases', request);
  // The purchase is decided although Game never saw the answer.
  const stored = await query(
    'SELECT result, answer_bytes FROM store_purchase_requests WHERE purchase_request_id=$1', [request.purchase_request_id],
  );
  expect(stored).toEqual([{ result: 'ACCEPTED', answer_bytes: expect.any(Buffer) }]);
  for (let retry = 0; retry < 2; retry += 1) {
    const response = await game.post('/purchases', request);
    expect(response.status).toBe(200);
    expect(response.body.equals(stored[0].answer_bytes)).toBe(true);
  }
  const order = ordered(request, stored[0].answer_bytes, blessing);
  expect((await game.post('/purchases', { ...request, character_id: uuid7() })).status).toBe(409);
  expect(await query('SELECT order_id FROM store_orders WHERE account_id=$1', [buyer.id]))
    .toEqual([{ order_id: order.order }]);
  await expectLedger(buyer, [debit(order)]);

  const receipt = await decide(game, buyer, order, 'receipt.blessing.committed.json');
  await game.lose('/operations/receipt', receipt);
  await expectUnit(order, 'DELIVERED', 'COMMITTED');
  for (let retry = 0; retry < 2; retry += 1) await publish(game, receipt);
  expect((await game.post('/operations/receipt', {
    ...receipt, decided_at: String(Number(receipt.decided_at) - 1),
  })).status).toBe(409);
  await expectUnit(order, 'DELIVERED', 'COMMITTED');
  await expectReceipts(order, ['STORE_OK']);
  await expectLedger(buyer, [debit(order)]);
  await balance(page, lang, buyer.id, buyer.coins - offers[blessing].price);
  await expectPurchaseInHistory(page, lang, order, 'DELIVERED');
});

for (const [title, offer, name] of [
  ['a name taken before the delivery', nameChange, 'receipt.name-change.rejected-name-unavailable.json'],
  ['wildcards over the limit', wildcards, 'receipt.prey-wildcards.rejected-limit-reached.json'],
  ['a hireling sold before its rename', hirelingRename, 'receipt.name-change.rejected-target-ineligible.json'],
]) {
  test(`${title}: the service is refused and its coins return once`, async ({ page }, info) => {
    const lang = info.project.metadata.locale;
    const buyer = await fundedBuyer(page, lang);
    const revision = await activatePriceList(portalCommand);
    game = privateStoreClient();
    const order = await buy(game, buyer, revision, offer);
    expect(order.left).toBe(buyer.coins - offers[offer].price);
    const receipt = await decide(game, buyer, order, name);
    for (let attempt = 0; attempt < 3; attempt += 1) {
      await publish(game, receipt);
      await expectUnit(order, 'REFUNDED', 'REJECTED');
      await expectLedger(buyer, [debit(order), refund(order)]);
    }
    await expectReceipts(order, [receipt.result_code]);
    await expectCapacity(order, false);
    // Game cannot read the intent again and apply a service whose coins returned.
    expect((await game.post('/operations/read', readRequest(order.operation))).status).toBe(409);
    await balance(page, lang, buyer.id, buyer.coins);
    await expectPurchaseInHistory(page, lang, order, 'REFUNDED');
    await expectOrderPage(page, lang, order, 'REFUNDED', texts[lang].reasons[receipt.result_code], texts[lang].returned);
  });
}

test('a conflicting service operation goes to manual review without a credit', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const buyer = await fundedBuyer(page, lang);
  const revision = await activatePriceList(portalCommand);
  game = privateStoreClient();
  const order = await buy(game, buyer, revision, blessing);
  const receipt = await decide(game, buyer, order, 'receipt.hireling.rejected-already-owned.json', {
    result_code: 'STORE_OPERATION_CONFLICT',
  });
  for (let attempt = 0; attempt < 2; attempt += 1) await publish(game, receipt);
  await expectUnit(order, 'MANUAL_REVIEW', 'REJECTED');
  await expectReceipts(order, ['STORE_OPERATION_CONFLICT']);
  // The room for a later refund stays held until support decides.
  await expectCapacity(order, true);
  await expectLedger(buyer, [debit(order)]);
  await balance(page, lang, buyer.id, buyer.coins - offers[blessing].price);
  await expectPurchaseInHistory(page, lang, order, 'MANUAL_REVIEW');
  await expectOrderPage(page, lang, order, 'MANUAL_REVIEW', texts[lang].rejected);
});

test('a second blessing is delivered while a second hireling unlock is refused and refunded', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const buyer = await fundedBuyer(page, lang);
  const revision = await activatePriceList(portalCommand);
  game = privateStoreClient();
  const delivered = [];
  for (const offer of [blessing, blessing, hireling]) {
    const order = await buy(game, buyer, revision, offer);
    await publish(game, await decide(game, buyer, order, 'receipt.blessing.committed.json'));
    await expectUnit(order, 'DELIVERED', 'COMMITTED');
    delivered.push(order);
  }
  const second = await buy(game, buyer, revision, hireling);
  const receipt = await decide(game, buyer, second, 'receipt.hireling.rejected-already-owned.json');
  await publish(game, receipt);
  await expectUnit(second, 'REFUNDED', 'REJECTED');
  for (const order of delivered) await expectUnit(order, 'DELIVERED', 'COMMITTED');
  await expectLedger(buyer, [...delivered.map(debit), debit(second), refund(second)]);
  await balance(page, lang, buyer.id, buyer.coins - 2 * offers[blessing].price - offers[hireling].price);
  for (const order of delivered) await expectPurchaseInHistory(page, lang, order, 'DELIVERED');
  await expectPurchaseInHistory(page, lang, second, 'REFUNDED');
  await expectOrderPage(page, lang, second, 'REFUNDED', texts[lang].reasons[receipt.result_code], texts[lang].returned);
});

test('outfits and mounts are refused although their kind is listed', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  expect(JSON.parse(process.env.PRODUCTS_ENTITLEMENTS_STORE_ENABLED_UNIT_KINDS)).toContain('COSMETIC');
  const buyer = await fundedBuyer(page, lang);
  const revision = await activatePriceList(portalCommand);
  game = privateStoreClient();
  for (const offer of [outfit, mount]) {
    const request = purchaseRequest(buyer, revision, offer);
    const response = await game.post('/purchases', request);
    expect(response.status).toBe(200);
    expect(JSON.parse(response.body), offer).toMatchObject({
      purchase_request_id: request.purchase_request_id, result: 'PURCHASE_DISABLED',
    });
    await expectRefused(request.purchase_request_id, 'PURCHASE_DISABLED');
  }
  await expectLedger(buyer, []);
  await balance(page, lang, buyer.id, buyer.coins);
});

test('the portal checkout offers no service and refuses a posted one', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const buyer = await fundedBuyer(page, lang);
  const revision = await activatePriceList(portalCommand);
  const { character, world } = await publishFixturePortfolio(buyer.id);
  expect((await page.goto(`/${lang}/shop`)).status()).toBe(200);
  // The shop lists only Premium time. Its card shows that the active price list was
  // rendered, so the missing service cards are not an empty page.
  await expect(page.locator('main article h2')).toHaveText([premium]);
  for (const offer of [blessing, nameChange, hireling, boost, wildcards]) {
    await expect(page.getByRole('heading', { name: offer, exact: true })).toHaveCount(0);
    await expect(page.locator(`main input[name="offer"][value="${offer}"]`)).toHaveCount(0);
  }

  const { _csrf } = await formAt(page, `/${lang}/shop/coins`);
  const operation = uuid7();
  const response = await postForm(page, `/${lang}/shop`, {
    _csrf, operation, revision, offer: blessing, price: String(offers[blessing].price), quantity: '1', character, world,
  });
  expect(response.status).toBe(403);
  await expectRefused(operation, 'PURCHASE_DISABLED');
  await expectLedger(buyer, []);
  await balance(page, lang, buyer.id, buyer.coins);

  // Only the checkout is closed: Game sells the same service to the same character.
  game = privateStoreClient();
  const order = await buy(game, { ...buyer, character, world }, revision, blessing);
  expect(order.left).toBe(buyer.coins - offers[blessing].price);
});

test('a portal rename and a Store rename of one character are never open together', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const funded = await fundedBuyer(page, lang);
  const revision = await activatePriceList(portalCommand);
  const { character, world, name } = await publishFixturePortfolio(funded.id);
  const buyer = { ...funded, character, world };
  // The harness has no publisher of the service projection, so its feed is kept fresh here.
  const freshFeed = async () => (await query(
    `UPDATE character_service_feed
     SET epoch=(SELECT highest_epoch::numeric FROM account_character_feed WHERE id=1),
         complete_through=floor(extract(epoch FROM clock_timestamp()))::bigint,
         observed_at=floor(extract(epoch FROM clock_timestamp()))::bigint
     WHERE id=1 RETURNING epoch::text, observed_at::text AS stamp`,
  ))[0];
  const { epoch, stamp } = await freshFeed();
  await query(
    `INSERT INTO character_service_states(account_id,character_id,epoch,revision,character_revision,snapshot_json)
     VALUES($1,$2,$3,1,'1',$4)`,
    [buyer.id, character, epoch, JSON.stringify({
      contract_version: 2, operation: 'PublishCharacterServiceStateV2',
      source_authority: process.env.OTERYN_CHARACTER_SERVICES_PROJECTION_AUTHORITY,
      account_id: buyer.id, character_id: character, projection_epoch: epoch, projection_revision: '1',
      source_observed_at: stamp, character_revision: '1', world_id: world, name, sex: null,
      lifecycle: 'ACTIVE', deletion_operation_id: null, deletion_scheduled_at: null, deletion_effective_at: null,
    })],
  );
  await page.goto(`/${lang}/account/sudo`);
  await submit(page, 'main form', { current_password: buyer.password });

  const url = `/${lang}/account/characters/${character}/services`;
  const selector = 'form:has(input[name=action][value=rename])';
  const openRename = async () => {
    await freshFeed();
    expect((await page.goto(url)).status()).toBe(200);
    return Number(await page.locator(`${selector} input[name=accepted_price]`).inputValue());
  };
  const sendRename = async () => {
    const answered = page.waitForResponse(response => response.request().method() === 'POST'
      && response.request().isNavigationRequest() && new URL(response.url()).pathname === url);
    await submit(page, selector, { requested_name: 'Aldric Vale', confirm: true });
    return (await answered).status();
  };
  const portalOrders = () => query(
    'SELECT financial_state, amount FROM character_service_orders WHERE account_id=$1', [buyer.id],
  );

  game = privateStoreClient();
  // The player has the portal form open when Game sells the Store rename.
  await openRename();
  const order = await buy(game, buyer, revision, nameChange);
  expect(await sendRename()).toBe(409);
  await expect(page.locator('main h1')).toHaveText(texts[lang].conflict.title);
  await expect(page.locator('main')).toContainText(texts[lang].conflict.description);
  expect(await portalOrders()).toEqual([]);
  await expectLedger(buyer, [debit(order)]);

  // Game decides the Store rename, which frees the character for the portal.
  await publish(game, await decide(game, buyer, order, 'receipt.name-change.rejected-name-unavailable.json'));
  await expectUnit(order, 'REFUNDED', 'REJECTED');
  const price = await openRename();
  expect(await sendRename()).toBe(202);
  await expect(page.locator('main h1')).toHaveText(texts[lang].recorded);
  expect(await portalOrders()).toEqual([{ financial_state: 'RESERVED', amount: String(price) }]);

  const refused = purchaseRequest(buyer, revision, nameChange);
  const answer = await game.post('/purchases', refused);
  expect(answer.status).toBe(200);
  expect(JSON.parse(answer.body)).toMatchObject({ result: 'OFFER_UNAVAILABLE' });
  await expectRefused(refused.purchase_request_id, 'OFFER_UNAVAILABLE');
  await balance(page, lang, buyer.id, buyer.coins - price, price);
  await expectPurchaseInHistory(page, lang, order, 'REFUNDED');
});

// The second stack of the launcher sells items and Premium time only.
const outboxEnv = process.env.PORTAL_E2E_OUTBOX_ENV
  ? JSON.parse(readFileSync(process.env.PORTAL_E2E_OUTBOX_ENV, 'utf8'))
  : null;
const closed = test.extend({
  outboxEnvironment: [async ({}, use) => {
    const previous = Object.fromEntries(Object.keys(outboxEnv ?? {}).map(key => [key, process.env[key]]));
    Object.assign(process.env, outboxEnv);
    try {
      await use();
    } finally {
      for (const [key, value] of Object.entries(previous)) {
        if (value === undefined) delete process.env[key];
        else process.env[key] = value;
      }
    }
  }, { auto: true }],
});

closed.describe('without the SERVICE kind', () => {
  if (outboxEnv) closed.use({ baseURL: outboxEnv.PORTAL_E2E_ORIGIN });

  closed('a service purchase is refused without an order or a debit', async ({ page }, info) => {
    const lang = info.project.metadata.locale;
    expect(JSON.parse(outboxEnv.PRODUCTS_ENTITLEMENTS_STORE_ENABLED_UNIT_KINDS)).not.toContain('SERVICE');
    const player = await seededPlayer(page, lang);
    const db = pool();
    let coins;
    try {
      ({ coins } = await paidTopup(page, lang, db));
    } finally {
      await db.end();
    }
    const revision = await activatePriceList(outboxCommand);
    const request = {
      ...purchaseRequest({ id: player.id, character: uuid7(), world: uuid7() }, revision, blessing),
      source_authority: process.env.PRODUCTS_ENTITLEMENTS_STORE_SOURCE_AUTHORITY,
    };
    expect(await gameJson(gamePeer('store'), `${store}/purchases`, request)).toMatchObject({
      purchase_request_id: request.purchase_request_id, result: 'PURCHASE_DISABLED',
    });
    await expectRefused(request.purchase_request_id, 'PURCHASE_DISABLED');
    await expectLedger(player, []);
    await balance(page, lang, player.id, coins);
  });
});
