import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { adminAgent, ledgerId, readStaffFixture, restartSaveReceipt, worldId } from '../../admin-agent.mjs';
import { expect, test as base } from '../../fixtures.mjs';
import { isolatedClientSourceHeaders, submit } from '../../helpers.mjs';
import { registerFixtureOrigin } from '../../ledger/record.mjs';
import { fixtureDatabasePool } from '../../local-database.mjs';
import { freshTotpCode, query, seededLogin, seededMfaAccount, seededStaff } from '../../staff-rbac-helpers.mjs';
import { trustHarnessCa } from '../../trust.mjs';
import { startPhase2Harness } from './phase2-harness.mjs';

const commands = '/console/commands';
const operation = 'world.restart';
const params = { countdown_seconds: 30 };
const previewFields = { operation, world_id: worldId, params: JSON.stringify(params) };
const copy = {
  en: {
    receipt: 'Game receipt', selfApproval: 'A different staff member must approve this command.',
    agentOffline: 'No connected owner advertises this operation',
  },
  pl: {
    receipt: 'Odpowiedź serwera gry', selfApproval: 'Polecenie musi zatwierdzić inna osoba z zespołu.',
    agentOffline: 'Żaden połączony właściciel nie oferuje tej operacji',
  },
};

const commandTest = (operations, enabled = true) => base.extend({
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
            await use(settings);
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

const url = (path, values) => `${path}?${new URLSearchParams(values)}`;
const formFields = form => form.evaluate(element => Object.fromEntries(new FormData(element)));

async function operator(page, lang) {
  const account = await seededMfaAccount(lang);
  expect(await query(
    "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='game_operator' RETURNING role_id",
    [account.id],
  )).toHaveLength(1);
  await seededLogin(page, lang, account);
  return account;
}

function post(page, route, form, source) {
  return page.request.post(route, {
    form, headers: { ...source, origin: new URL(page.url()).origin }, maxRedirects: 0,
  });
}

async function clickDecision(page, button, receiptPath) {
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

async function csrfFromSudo(page, lang) {
  expect((await page.goto(`/${lang}/account/sudo`)).status()).toBe(200);
  return page.locator('main form [name=_csrf]').inputValue();
}

async function stepUp(page, account, receipt) {
  await page.locator('a[href^="/console/commands/step-up?"]').click();
  await submit(page, 'main form', { code: await freshTotpCode(account) });
  expect((await page.goto(receipt)).status()).toBe(200);
  await submit(page, 'main form[action*="/sudo?"]', {
    password: account.password, totp: await freshTotpCode(account),
  });
  await expect(page).toHaveURL(receipt);
}

async function expectAudit(page, lang, id, requester, approver) {
  const audit = url('/admin/console/audit', { lang, request_id: id });
  expect((await page.goto(audit)).status()).toBe(200);
  await expect(page.locator('html')).toHaveAttribute('lang', lang);
  const rows = page.locator('main ul.op-prose > li');
  for (const [actor, action] of [
    [requester, 'console.command.previewed'],
    [requester, 'console.command.confirmed'],
    [approver, 'console.command.approved'],
  ]) {
    const row = rows
      .filter({ has: page.getByText(`${id} · ${actor} · ${action}`, { exact: true }) })
      .filter({ has: page.getByText(id, { exact: true }) });
    await expect(row).toHaveCount(1);
    await expect(row).toBeVisible();
  }
  const execution = rows
    .filter({ hasText: `${id} ·  · admin.control.transition · ${id}` })
    .filter({ has: page.getByRole('cell', { name: 'succeeded', exact: true }) });
  await expect(execution).toHaveCount(1);
  await expect(execution).toBeVisible();
}

commandTest([operation])('a bound command replay preserves the receipt and four-eyes audit @i18n @layout', async ({
  page, browser, extraHTTPHeaders, commandHarness,
}, info) => {
  const lang = info.project.metadata.locale;
  const reviewerSource = isolatedClientSourceHeaders();
  const reviewerContext = await browser.newContext({
    baseURL: commandHarness.origin, locale: lang, viewport: info.project.use.viewport,
    extraHTTPHeaders: reviewerSource,
  });
  const game = adminAgent(commandHarness);
  try {
    const reviewer = await reviewerContext.newPage();
    const requester = await operator(page, lang);
    const approver = await operator(reviewer, lang);
    expect(await game.hello()).toEqual({ status: 'registered' });

    expect((await page.goto(url(commands, { lang, operation }))).status()).toBe(200);
    await submit(page, 'main form[method=post]', { world_id: worldId, params: previewFields.params });
    const receipt = page.url();
    const receiptUrl = new URL(receipt);
    const receiptPath = receiptUrl.pathname + receiptUrl.search;
    const id = receiptUrl.pathname.split('/').at(-1);
    await expect(page.getByRole('heading', { name: operation, exact: true })).toBeVisible();
    await expect(page.locator('html')).toHaveAttribute('lang', lang);
    await stepUp(page, requester, receipt);
    await game.heartbeat();

    const confirm = page.locator('main form:has(input[name=action][value=confirm])');
    await confirm.locator('[name=acknowledge]').check();
    await confirm.locator('[name=confirmation]').fill(worldId);
    await confirm.locator('[name=code]').fill('E2E_RESTART');
    await confirm.locator('[name=reason]').fill('Qualify the disposable world restart');
    // Restart uses the intent ID as its execution key and binds each decision to that intent.
    const confirmation = await formFields(confirm);
    expect(confirmation.receipt).toBe(id);
    expect(confirmation.binding).toMatch(/^[a-f0-9]{64}$/);
    await clickDecision(page, confirm.getByRole('button'), receiptPath);
    const resubmitted = await post(page, receiptPath, confirmation, extraHTTPHeaders);
    expect(resubmitted.status()).toBe(303);
    expect(resubmitted.headers().location).toBe(receiptPath);
    const previews = await game.poll();
    expect(previews).toHaveLength(1);
    expect(previews[0]).toMatchObject({
      operation, params, dry_run: true, actor: { admin_id: requester.id }, target: { world_id: worldId },
    });
    expect(previews[0].request_id).not.toBe(id);
    await game.answer(previews[0], 'success');

    expect((await page.reload()).status()).toBe(200);
    await expect(page.locator('button[value=approve]')).toHaveCount(0);
    expect((await reviewer.goto(receipt)).status()).toBe(200);
    await stepUp(reviewer, approver, receipt);
    await game.heartbeat();

    const approve = reviewer.locator('main form:has(button[value=approve])');
    await approve.locator('[name=acknowledge]').check();
    await approve.locator('[name=confirmation]').fill(worldId);
    const approval = { ...await formFields(approve), action: 'approve' };
    const selfApproval = await post(page, receiptPath, {
      ...approval, _csrf: confirmation._csrf,
    }, extraHTTPHeaders);
    expect(selfApproval.status()).toBe(403);
    expect(await selfApproval.text()).toContain(copy[lang].selfApproval);
    expect(await game.poll()).toEqual([]);

    await clickDecision(reviewer, approve.locator('button[value=approve]'), receiptPath);
    const executions = await game.poll();
    expect(executions).toHaveLength(1);
    expect(executions[0]).toMatchObject({
      operation, request_id: id, admin_operation_id: id, dry_run: false,
      target: { world_id: worldId }, approvals: [{ admin_id: approver.id }],
    });
    await game.answer(executions[0], 'success');

    const result = page.getByRole('heading', { name: copy[lang].receipt, exact: true }).locator('+ pre');
    expect((await page.reload()).status()).toBe(200);
    await expect(result).toContainText(restartSaveReceipt);
    const originalReceipt = await result.textContent();
    const replay = await post(reviewer, receiptPath, approval, reviewerSource);
    expect(replay.status()).toBe(303);
    expect(replay.headers().location).toBe(receiptPath);
    expect((await page.goto(replay.headers().location)).status()).toBe(200);
    await expect(result).toHaveText(originalReceipt);
    expect(await game.poll()).toEqual([]);

    expect(await query(
      `SELECT r.request_id,r.status,result.game_ledger_id
       FROM admin_control_requests r LEFT JOIN admin_control_results result USING (request_id)
       WHERE r.actor=$1 AND r.operation=$2 AND NOT r.dry_run`, [requester.id, operation],
    )).toEqual([{ request_id: id, status: 'succeeded', game_ledger_id: `${ledgerId}-${id}` }]);

    await reviewerContext.clearCookies();
    await seededStaff(reviewer, lang, 'platform_admin');
    await expectAudit(reviewer, lang, id, requester.id, approver.id);
  } finally {
    game.close();
    await reviewerContext.close();
  }
});

commandTest([], false)('command routes return 404 by default @i18n', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  await operator(page, lang);
  for (const path of [commands, `${commands}/typed`, `${commands}/history`, `${commands}/step-up`, '/console/integrity/commands']) {
    expect((await page.goto(url(path, { lang }))).status()).toBe(404);
  }
});

commandTest([])('the mounted console refuses an unlisted command with 404 @i18n', async ({ page, extraHTTPHeaders }, info) => {
  const lang = info.project.metadata.locale;
  const actor = await operator(page, lang);
  const _csrf = await csrfFromSudo(page, lang);
  const response = await post(page, url(commands, { lang }), { ...previewFields, _csrf }, extraHTTPHeaders);
  expect(response.status()).toBe(404);
  expect(await query('SELECT id FROM admin_control_command_intents WHERE requester=$1', [actor.id])).toEqual([]);
});

commandTest([operation])('an allowlisted command with no owning agent returns 503 @i18n', async ({ page, extraHTTPHeaders }, info) => {
  const lang = info.project.metadata.locale;
  const actor = await operator(page, lang);
  const _csrf = await csrfFromSudo(page, lang);
  const response = await post(page, url(commands, { lang }), { ...previewFields, _csrf }, extraHTTPHeaders);
  expect(response.status()).toBe(503);
  expect(await response.text()).toContain(copy[lang].agentOffline);
  expect(await query('SELECT id FROM admin_control_command_intents WHERE requester=$1', [actor.id])).toEqual([]);
});
