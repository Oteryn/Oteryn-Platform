// Staff command journeys: a disposable console harness with its own operation allowlist.
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import https from 'node:https';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { publishStaffPortfolio, readStaffFixture, worldId } from '../../admin-agent.mjs';
import { expect, test as base } from '../../fixtures.mjs';
import { uuid7 } from '../../game-sim-helpers.mjs';
import { isolatedClientSourceHeaders, submit } from '../../helpers.mjs';
import { registerFixtureOrigin } from '../../ledger/record.mjs';
import { fixtureDatabasePool } from '../../local-database.mjs';
import { freshTotpCode, query, seedAccount, seededLogin, seededMfaAccount } from '../../staff-rbac-helpers.mjs';
import { trustHarnessCa } from '../../trust.mjs';
import { startPhase2Harness } from './phase2-harness.mjs';

/** The fixture Game identities that publish character ownership and character state. */
async function publishers(out, { internalPort, caFile }) {
  const json = async (...file) => JSON.parse(await readFile(join(out, ...file), 'utf8'));
  const { clients } = await json('report.json');
  const env = await json('secrets', 'env.json');
  return {
    portfolio: { internalPort, caFile, lcfaClient: clients.lcfa, lcfaAuthority: env.OTERYN_LCFA_SOURCE_AUTHORITY },
    services: {
      internalPort, caFile, client: clients['character-services'],
      authority: env.PORTAL_CHARACTER_SERVICES_PROJECTION_AUTHORITY,
    },
  };
}

/** Post documents of the character-services projection as its Game publisher. */
async function publishServices({ internalPort, caFile, client }, documents) {
  const agent = new https.Agent({
    ca: await readFile(caFile), cert: await readFile(client.cert), key: await readFile(client.key),
    servername: 'localhost', minVersion: 'TLSv1.3',
  });
  try {
    for (const [route, document] of documents) {
      const body = JSON.stringify(document);
      const status = await new Promise((resolve, reject) => {
        const request = https.request({
          host: '127.0.0.1', port: internalPort, agent, method: 'POST',
          path: `/internal/v2/game-auth/character-services/${route}`,
          headers: { 'content-type': 'application/json', 'content-length': Buffer.byteLength(body) },
        }, response => {
          response.resume();
          response.on('end', () => resolve(response.statusCode));
          response.on('error', reject);
        });
        request.setTimeout(15000, () => request.destroy(new Error('Character state publication timed out')));
        request.on('error', reject);
        request.end(body);
      });
      expect(status).toBe(200);
    }
  } finally {
    agent.destroy();
  }
}

export const commandTest = (operations, enabled = true, extraEnv = {}) => base.extend({
  commandHarness: [async ({}, use) => {
    const directory = await mkdtemp(join(tmpdir(), 'gm-commands-'));
    try {
      const harness = await startPhase2Harness(directory, operations, enabled, extraEnv);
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
            await use({ ...settings, ...await publishers(harness.out, settings) });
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

/** A character whose current owner Platform can prove. */
export async function ownedCharacter(settings, lang) {
  const { accountId: account } = await seedAccount(lang);
  const character = uuid7();
  await query(
    `INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,
       from_projection_revision,to_projection_revision,projection_epoch,recovery_generation,accepted_at)
     VALUES($1,$2,$3,1,1,1,1,1,clock_timestamp()-interval '1 hour')`,
    [character, account, worldId],
  );
  const [{ epoch }] = await query(
    'SELECT (COALESCE(highest_epoch::numeric,0)+1)::text epoch FROM account_character_feed WHERE id=1',
  );
  await publishStaffPortfolio(settings.portfolio, [{ account, character }], epoch);
  return {
    account, character, epoch,
    path: `/${lang}/admin/console/characters/${worldId}/${character}`,
    // Ownership evidence is current for 30 seconds only.
    refresh: () => publishStaffPortfolio(settings.portfolio, [], epoch),
  };
}

/** Settings under which the portal takes the published character state. */
export const projection = {
  OTERYN_CHARACTER_SERVICES_PROJECTION_ENABLED: 'true',
  OTERYN_CHARACTER_SERVICES_PROJECTION_AUTHORITY: 'oteryn-game-e2e',
  OTERYN_CHARACTER_SERVICES_CLOCK_UNCERTAINTY_SECONDS: '0',
  PORTAL_CHARACTER_SERVICES_CLOCK_UNCERTAINTY_SECONDS: '0',
  PORTAL_CHARACTER_SERVICES_FRESHNESS_SECONDS: '30',
};

/** An owned character that Game also publishes with its exact name and revision. */
export async function publishedCharacter(settings, lang, name, characterRevision = 8) {
  const subject = await ownedCharacter(settings, lang);
  const source_authority = settings.services.authority;
  const now = () => String(Math.floor(Date.now() / 1000));
  let revision = 0;
  const publish = (current, atRevision, deletion = null) => {
    revision += 1;
    return publishServices(settings.services, [['state', {
      contract_version: 2, operation: 'PublishCharacterServiceStateV2', source_authority,
      account_id: subject.account, character_id: subject.character, projection_epoch: subject.epoch,
      projection_revision: String(revision), source_observed_at: now(), character_revision: String(atRevision),
      world_id: worldId, name: current, sex: null, lifecycle: deletion ? 'DELETION_PENDING' : 'ACTIVE',
      deletion_operation_id: deletion?.schedule ?? null, deletion_scheduled_at: deletion?.scheduled ?? null,
      deletion_effective_at: deletion?.effective ?? null,
    }]]);
  };
  const refresh = async () => {
    await subject.refresh();
    const at = now();
    await publishServices(settings.services, [['watermark', {
      contract_version: 2, operation: 'PublishCharacterServiceWatermarkV2', source_authority,
      projection_epoch: subject.epoch, complete_through: at, observed_at: at,
    }]]);
  };
  await publish(name, characterRevision);
  await refresh();
  return { ...subject, publish, refresh };
}

/** Load the receipt while the agent and the ownership evidence are current. */
async function openLive(page, receipt, subject, game) {
  await subject.refresh();
  await game.heartbeat();
  expect((await page.goto(receipt.url)).status()).toBe(200);
}

/** Prove identity only as far as this receipt still asks for it. A new code can take 30 seconds. */
export async function proveIdentity(page, account, receipt, subject, game) {
  await openLive(page, receipt, subject, game);
  const totp = page.locator('a[href^="/console/commands/step-up?"]');
  if (await totp.count()) {
    await totp.click();
    await submit(page, 'main form', { code: await freshTotpCode(account) });
    await openLive(page, receipt, subject, game);
  }
  const sudo = page.locator('main form[action*="/sudo?"]');
  if (await sudo.count()) {
    const fields = { password: account.password };
    if (await sudo.locator('[name=totp]').count()) fields.totp = await freshTotpCode(account);
    await subject.refresh();
    await game.heartbeat();
    await submit(page, 'main form[action*="/sudo?"]', fields);
    await expect(page).toHaveURL(receipt.url);
  }
}

export async function confirm(page, receipt, subject, game, target) {
  const decision = page.locator('main form:has(input[name=action][value=confirm])');
  if (await decision.locator('[name=acknowledge]').count()) await decision.locator('[name=acknowledge]').check();
  if (await decision.locator('[name=confirmation]').count()) await decision.locator('[name=confirmation]').fill(target);
  await decision.locator('[name=code]').fill('RULE_BREAK');
  await decision.locator('[name=reason]').fill('Verified player report');
  // The ticket is mandatory for staff decisions.
  await expect(decision.locator('[name=ticket_ref]')).toHaveAttribute('required', '');
  await decision.locator('[name=ticket_ref]').fill('CASE-42');
  await clickDecision(page, decision.getByRole('button'), receipt.path);
}

/** Game answers the dry run of this receipt with a preview. */
export async function answerDryRun(receipt, subject, game) {
  const [dryRun, ...rest] = await game.poll();
  expect(rest).toEqual([]);
  expect(dryRun).toMatchObject({ dry_run: true, target: { character_id: subject.character, account_ref: subject.account } });
  expect(dryRun.request_id).not.toBe(receipt.id);
  await game.answer(dryRun, 'success');
}

/** Second person: checks the Game preview, then sends the command. */
export async function approve(reviewer, account, receipt, subject, game) {
  await answerDryRun(receipt, subject, game);
  await proveIdentity(reviewer, account, receipt, subject, game);
  const decision = reviewer.locator('main form:has(button[value=approve])');
  await decision.locator('[name=acknowledge]').check();
  await decision.locator('[name=confirmation]').fill(subject.character);
  await clickDecision(reviewer, decision.locator('button[value=approve]'), receipt.path);
}

export async function execution(game, receipt, subject, expected) {
  const requests = await game.poll();
  expect(requests).toHaveLength(1);
  expect(requests[0]).toMatchObject({
    request_id: receipt.id, dry_run: false,
    target: { world_id: worldId, character_id: subject.character, account_ref: subject.account },
    reason: { code: 'RULE_BREAK', ticket_ref: 'CASE-42' },
    ...expected,
  });
  return requests[0];
}

export const audits = (id, action) => query(
  'SELECT actor,before,after FROM audit_log WHERE request_id=$1 AND action=$2', [id, action],
);
export const stored = id => query('SELECT status FROM admin_control_requests WHERE request_id=$1', [id]);

export async function withReviewer(browser, settings, info, run) {
  const context = await browser.newContext({
    baseURL: settings.origin, locale: info.project.metadata.locale, viewport: info.project.use.viewport,
    extraHTTPHeaders: isolatedClientSourceHeaders(),
  });
  try {
    await run(await context.newPage());
  } finally {
    await context.close();
  }
}
