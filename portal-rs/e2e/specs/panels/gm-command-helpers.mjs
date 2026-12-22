// Staff command journeys: a disposable console harness with its own operation allowlist.
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { readStaffFixture } from '../../admin-agent.mjs';
import { expect, test as base } from '../../fixtures.mjs';
import { isolatedClientSourceHeaders, submit } from '../../helpers.mjs';
import { registerFixtureOrigin } from '../../ledger/record.mjs';
import { fixtureDatabasePool } from '../../local-database.mjs';
import { freshTotpCode, query, seededLogin, seededMfaAccount } from '../../staff-rbac-helpers.mjs';
import { trustHarnessCa } from '../../trust.mjs';
import { startPhase2Harness } from './phase2-harness.mjs';

/** The fixture Game identity that publishes character ownership. */
async function portfolioPublisher(out, { internalPort, caFile }) {
  const json = async (...file) => JSON.parse(await readFile(join(out, ...file), 'utf8'));
  return {
    internalPort, caFile, lcfaClient: (await json('report.json')).clients.lcfa,
    lcfaAuthority: (await json('secrets', 'env.json')).OTERYN_LCFA_SOURCE_AUTHORITY,
  };
}

export const commandTest = (operations, enabled = true) => base.extend({
  commandHarness: [async ({}, use) => {
    const directory = await mkdtemp(join(tmpdir(), 'gm-commands-'));
    try {
      const harness = await startPhase2Harness(directory, operations, enabled);
      try {
        const { settings, env, seedBinary } = readStaffFixture(harness.out);
        const releaseCa = trustHarnessCa(settings.caFile);
        try {
          const pool = fixtureDatabasePool(env.OTERYN_DATABASE_URL);
          const unregister = registerFixtureOrigin(settings.origin, pool);
          const database = new URL(env.OTERYN_DATABASE_URL);
          database.searchParams.delete('hostaddr');
          const overrides = {
            ...env, PORTAL_E2E_DATABASE_URL: database.href, PORTAL_E2E_BINARY: seedBinary,
          };
          const previous = Object.keys(overrides).map(key => [key, process.env[key]]);
          Object.assign(process.env, overrides);
          try {
            await use({ ...settings, portfolio: await portfolioPublisher(harness.out, settings) });
          } finally {
            for (const [key, value] of previous) {
              if (value === undefined) delete process.env[key];
              else process.env[key] = value;
            }
            unregister();
            await pool.end();
          }
        } finally {
          releaseCa();
        }
      } finally {
        await harness.close();
      }
    } finally {
      await rm(directory, { recursive: true, force: true });
    }
  }, { scope: 'worker' }],
  browser: [async ({ playwright, browserName, launchOptions, commandHarness: _harness }, use) => {
    const browser = await playwright[browserName].launch(launchOptions);
    try {
      await use(browser);
    } finally {
      await browser.close();
    }
  }, { scope: 'worker' }],
  baseURL: async ({ commandHarness }, use) => use(commandHarness.origin),
  extraHTTPHeaders: async ({}, use) => use(isolatedClientSourceHeaders()),
});

export async function operator(page, lang, role = 'game_operator') {
  const account = await seededMfaAccount(lang);
  expect(await query(
    'INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2 RETURNING role_id',
    [account.id, role],
  )).toHaveLength(1);
  await seededLogin(page, lang, account);
  return account;
}

export async function clickDecision(page, button, receiptPath) {
  const destination = new URL(receiptPath, page.url()).href;
  const [response] = await Promise.all([
    page.waitForResponse(candidate => candidate.request().isNavigationRequest()
      && candidate.request().method() === 'POST'
      && candidate.url() === destination),
    button.click(),
  ]);
  expect(response.status()).toBe(303);
  expect(response.headers().location).toBe(receiptPath);
  await page.waitForLoadState('domcontentloaded');
}

export async function stepUp(page, account, receipt) {
  await page.locator('a[href^="/console/commands/step-up?"]').click();
  await submit(page, 'main form', { code: await freshTotpCode(account) });
  expect((await page.goto(receipt)).status()).toBe(200);
  await submit(page, 'main form[action*="/sudo?"]', {
    password: account.password, totp: await freshTotpCode(account),
  });
  await expect(page).toHaveURL(receipt);
}
