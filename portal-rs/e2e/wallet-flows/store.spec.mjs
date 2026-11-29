import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { test, expect } from '../fixtures.mjs';
import { login, pool, submit } from '../helpers.mjs';
import { seedAccount, seedEntity } from '../security/auth-fixtures.mjs';
import { gameJson, gamePeer, portalCommand, seededPlayer, sourceTime } from '../outbox-helpers.mjs';
import { paidTopup, uuid7 } from '../staff-commerce-helpers.mjs';
import { query } from '../staff-rbac-helpers.mjs';
import { entry, ledgerEntry, sandboxTopUp } from './helpers.mjs';

const offer = 'wallet-premium';
const grant = 'premium_time';
const price = 25;
const days = 5;
const store = '/internal/v1/products-entitlements/store';

async function seedCatalog(seed) {
  const directory = await mkdtemp(path.join(tmpdir(), 'portal-wallet-catalog-'));
  try {
    const file = path.join(directory, 'catalog.json');
    await writeFile(file, JSON.stringify({
      contract_version: 1,
      offers: [{
        offer_key: offer, currency: 'COINS', unit_price: String(price), max_quantity: 1, purchasable: true,
        units: [{
          product_id: 'oteryn.premium_time', product_version: '1', unit_kind: 'PREMIUM_TIME',
          grant_key: grant, grant_revision: '1', quantity: days,
        }],
      }],
    }));
    const result = await seed(file);
    expect(result).toMatchObject({
      catalogRevision: expect.stringMatching(/^[a-f0-9]{64}$/), offers: 1, active: true,
    });
    return result.catalogRevision;
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
}

test('a player can buy an active Premium offer from the Store with sandbox coins', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const player = await seedAccount(lang);
  await login(page, lang, player);
  await sandboxTopUp(page, lang, player.id);
  const revision = await seedCatalog(file => seedEntity('store-catalog', { file }));
  const [world] = await query("SELECT id FROM world_status WHERE name='Local Bazaar World'");
  const character = uuid7();
  const producer = await fetch(`${process.env.PORTAL_E2E_GAME_CLOSURE_CONTROL_URL}/portfolio`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ account_id: player.id, character_id: character, world_id: world.id }),
  });
  expect(await producer.json()).toEqual({ name: `Fixture ${character.slice(-12)}` });

  await page.goto(`/${lang}/shop`);
  const card = page.locator('main article').filter({ has: page.getByRole('heading', { name: offer, exact: true }) });
  await expect(card).toContainText(lang === 'pl' ? 'Cena w coinach: 25' : 'Price in coins: 25');
  const form = card.locator('form');
  await expect(form, 'the active Premium offer exposes a purchase form to its funded owner').toBeVisible();
  await expect(form.locator('[name=revision]')).toHaveValue(revision);
  const operation = await form.locator('[name=operation]').inputValue();
  await submit(page, `main article:has(input[name=offer][value="${offer}"]) form`, {
    character, world: world.id, quantity: '1',
  });
  await expect(page).toHaveURL(`/${lang}/shop/history`);
  await ledgerEntry(player.id, operation, 'store_purchase', -price);
  await expect(entry(page, operation).getByRole('heading', { level: 3 })).toHaveText(`${grant} × ${days}`);
});

const outbox = test.extend({
  outboxEnvironment: [async ({}, use) => {
    const previous = Object.fromEntries(Object.keys(outboxEnv).map(key => [key, process.env[key]]));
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
const outboxEnv = JSON.parse(readFileSync(process.env.PORTAL_E2E_OUTBOX_ENV, 'utf8'));

outbox.describe('Store Game delivery', () => {
  outbox.use({ baseURL: outboxEnv.PORTAL_E2E_ORIGIN });

  outbox('Game purchase debits coins and the player sees pending then confirmed Premium delivery', async ({ page }, info) => {
    const lang = info.project.metadata.locale;
    const pl = lang === 'pl';
    const player = await seededPlayer(page, lang);
    const db = pool();
    try {
      await paidTopup(page, lang, db);
    } finally {
      await db.end();
    }
    const revision = await seedCatalog(async file =>
      JSON.parse(await portalCommand(['seed', 'store-catalog', JSON.stringify({ file })])));
    const premium = `/${lang}/panel/premium`;
    await page.goto(premium);
    await expect(page.locator('main dl dd').first()).toHaveText(pl ? 'Brak premium' : 'No premium');

    const game = gamePeer('store');
    const head = operation => ({
      contract_version: 1, operation, source_authority: process.env.PRODUCTS_ENTITLEMENTS_STORE_SOURCE_AUTHORITY,
    });
    const operation = uuid7();
    const purchase = await gameJson(game, `${store}/purchases`, {
      ...head('PurchaseStoreOfferV1'),
      purchase_request_id: operation, account_id: player.id, character_id: uuid7(), world_id: uuid7(),
      catalog_revision: revision, offer_key: offer, currency: 'COINS', unit_price: String(price), quantity: 1,
    });
    expect(purchase).toMatchObject({
      result: 'ACCEPTED', total_price: String(price), available_after: '1209',
      units: [{ unit_kind: 'PREMIUM_TIME' }],
    });
    await ledgerEntry(player.id, operation, 'store_purchase', -price);
    const [unit] = purchase.units;
    const delivery = unit.delivery_operation_id;
    const state = () => query(
      `SELECT u.state,o.state AS operation_state FROM store_fulfilment_units u
       JOIN store_operations o USING (entitlement_id)
       WHERE u.account_id=$1 AND o.operation_id=$2`, [player.id, delivery],
    );
    expect(await state()).toEqual([{ state: 'DELIVERY_PENDING', operation_state: 'PENDING' }]);
    await page.goto(`/${lang}/shop/history`);
    const row = entry(page, operation);
    await expect(row.getByRole('heading', { level: 3 })).toHaveText(`${grant} × ${days}`);
    await expect(row.getByText(delivery, { exact: true })).toBeVisible();
    await expect(row).toContainText(pl ? 'Oczekuje na dostawę w grze' : 'Awaiting Game delivery');

    const issuer_authority = 'OTERYN_PLATFORM_STORE_AUTHORITY';
    const read = await game(`${store}/operations/read`, {
      ...head('ReadStoreOperationIntentV1'), issuer_authority, operation_kind: 'DELIVER', operation_id: delivery,
    });
    const intent = JSON.parse(read.raw);
    expect(intent).toMatchObject({
      account_id: player.id, entitlement_id: unit.entitlement_id, operation_id: delivery,
      product_id: 'oteryn.premium_time', quantity: days,
    });
    expect(await gameJson(game, `${store}/operations/receipt`, {
      ...head('PublishStoreDeliveryReceiptV1'), issuer_authority, operation_kind: 'DELIVER',
      operation_id: delivery, binding_digest: createHash('sha256').update(read.raw).digest('hex'),
      outcome: 'COMMITTED', result_code: 'STORE_OK', account_id: player.id, entitlement_id: unit.entitlement_id,
      product_id: intent.product_id, product_version: intent.product_version, delivered_quantity: days,
      recovery_generation: '1', decided_at: sourceTime(),
    })).toEqual({ contract_version: 1, result: 'accepted' });
    expect(await state()).toEqual([{ state: 'DELIVERED', operation_state: 'COMMITTED' }]);
    await page.reload();
    await expect(row).toContainText(pl ? 'Potwierdzono dostawę w grze' : 'Game delivery confirmed');
    await expect(row.getByText(delivery, { exact: true })).toBeVisible();

    const grants = await query(
      "SELECT effective_until,delta_seconds FROM premium_ledger WHERE account_id=$1 AND event_type='GRANT'",
      [player.id],
    );
    expect(grants).toEqual([{ effective_until: expect.any(Date), delta_seconds: String(days * 86400) }]);
    await page.goto(premium);
    await expect(page.locator('main dl dd').first()).toHaveText(pl ? 'Aktywne' : 'Active');
    await expect(page.locator('main')).toContainText(grants[0].effective_until.toISOString().slice(0, 10));
  });
});
