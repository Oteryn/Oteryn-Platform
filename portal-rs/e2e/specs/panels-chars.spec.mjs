import { run as withPortal } from '../api/harness.mjs';
import { expect, test as browserTest } from '../fixtures.mjs';
import { login } from '../helpers.mjs';
import { query } from '../staff-rbac-helpers.mjs';

const authority = 'oteryn-game-e2e';
const test = browserTest.extend({
  portal: async ({}, use, info) => {
    const port = 19740 + info.parallelIndex * 10;
    await withPortal({
      harnessEnv: {
        PORTAL_E2E_HTTP_PORT: String(port),
        PORTAL_E2E_INTERNAL_PORT: String(port + 1),
        PORTAL_E2E_ADMISSION_PORT: String(port + 2),
        PORTAL_E2E_GATEWAY_PORT: String(port + 3),
        PORTAL_API_NATIVE_PORT: String(port + 4),
        PORTAL_API_SMTP_PORT: String(port + 5),
        PORTAL_E2E_KEEP_DATABASE: '0',
        // The private exchange and browser request must use the same authority.
        PORTAL_CHARACTER_COMMAND_SOURCE_AUTHORITY: authority,
        PORTAL_CHARACTER_SERVICES_PROJECTION_AUTHORITY: authority,
      },
      portalOptions: {
        OTERYN_ACCOUNT_OVERVIEW_ENABLED: 'true',
        OTERYN_ACCOUNT_CREDENTIALS: 'true',
        OTERYN_LCFA_ENABLED: 'true',
        OTERYN_LCFA_SOURCE_AUTHORITY: authority,
        OTERYN_CHARACTER_SERVICES_ENABLED: 'true',
        OTERYN_CHARACTER_SERVICES_SCHEDULE_ENABLED: 'true',
        OTERYN_CHARACTER_SERVICES_CANCEL_ENABLED: 'true',
        OTERYN_CHARACTER_SERVICES_EXCHANGE_ENABLED: 'true',
        OTERYN_CHARACTER_SERVICES_PROJECTION_ENABLED: 'true',
        OTERYN_CHARACTER_SERVICES_COMMAND_AUTHORITY: authority,
        OTERYN_CHARACTER_SERVICES_PROJECTION_AUTHORITY: authority,
        OTERYN_CHARACTER_SERVICES_CLOCK_UNCERTAINTY_SECONDS: '0',
      },
    }, use);
  },
  baseURL: async ({ portal }, use) => use(portal.origin),
});

test.use({ trace: 'off', screenshot: 'off' });

test('owner overview links the eligible deletion action @layout @i18n', async ({page, portal}, info) => {
  const lang = info.project.metadata.locale;
  const owner = portal.account.accountId;
  const sql = (statement, params = []) => query(statement, params, portal.databaseURL);
  await login(page, lang, portal.account, portal.databaseURL);

  const [{character, world, stamp}] = await sql(`
    SELECT uuidv7() AS character, uuidv7() AS world,
           floor(extract(epoch FROM clock_timestamp()))::text AS stamp
  `);
  const name = 'Aldric Vale';
  const path = `/${lang}/account/characters/${character}/services`;
  await sql(`
    UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',
      source_authority=$1,complete_through=$2,observed_at=$2 WHERE id=1
  `, [authority, stamp]);
  await sql(`
    UPDATE character_service_feed SET epoch=1,complete_through=$1,observed_at=$1 WHERE id=1
  `, [stamp]);
  await sql(`
    INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,
      projection_revision,source_observed_at,content_digest)
    VALUES ($1,$2,'1','1',$3,$4)
  `, [owner, authority, stamp, Buffer.alloc(32)]);
  await sql(`
    INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
    VALUES ($1,$2,$3,$4,'AVAILABLE')
  `, [owner, character, world, name]);
  const state = {
    contract_version: 2, operation: 'PublishCharacterServiceStateV2', source_authority: authority,
    account_id: owner, character_id: character, projection_epoch: '1', projection_revision: '1',
    source_observed_at: stamp, character_revision: '1', world_id: world, name, sex: null,
    lifecycle: 'ACTIVE', deletion_operation_id: null, deletion_scheduled_at: null,
    deletion_effective_at: null,
  };

  const row = page.locator('main li.op-panel').filter({has: page.getByRole('heading', {name})});
  const services = row.locator(`a[href="${path}"]`);
  const schedule = row.locator(`a[href="${path}#deletion"]`);
  const cancel = row.locator(`a[href="${path}#cancellation"]`);
  expect((await page.goto('/account')).status()).toBe(200);
  await expect(row).toBeVisible();
  await expect(services).toHaveCount(0);
  await expect(schedule).toHaveCount(0);
  await expect(cancel).toHaveCount(0);

  await sql(`
    INSERT INTO character_service_states(account_id,character_id,epoch,revision,character_revision,snapshot_json)
    VALUES ($1,$2,1,1,'1',$3)
  `, [owner, character, JSON.stringify(state)]);
  await page.reload();
  await expect(services).toBeVisible();
  await expect(schedule).toBeVisible();
  await expect(cancel).toHaveCount(0);
  await schedule.click();
  await expect(page.locator('#deletion')).toBeVisible();
  await expect(page.locator('form:has(input[name=action][value=schedule])')).toBeVisible();

  const [{deletion}] = await sql('SELECT uuidv7() AS deletion');
  await sql(`
    UPDATE character_service_states SET revision=2,character_revision='2',snapshot_json=$3
    WHERE account_id=$1 AND character_id=$2
  `, [owner, character, JSON.stringify({
    ...state, projection_revision: '2', character_revision: '2', lifecycle: 'DELETION_PENDING',
    deletion_operation_id: deletion, deletion_scheduled_at: stamp,
    deletion_effective_at: String(Number(stamp) + 600),
  })]);
  expect((await page.goto('/account')).status()).toBe(200);
  await expect(schedule).toHaveCount(0);
  await expect(cancel).toBeVisible();
  expect(await page.evaluate(() => document.documentElement.scrollWidth))
    .toBeLessThanOrEqual(page.viewportSize().width);
  await cancel.click();
  await expect(page.locator('#cancellation')).toBeVisible();
  await expect(page.locator('input[name=deletion_operation_id]')).toHaveValue(deletion);
});
