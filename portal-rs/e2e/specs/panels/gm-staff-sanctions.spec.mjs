// staff.* from the character page to a signed Game receipt (Game side: the signed fixture agent).
import { adminAgent } from '../../admin-agent.mjs';
import { expect } from '../../fixtures.mjs';
import { uuid7 } from '../../game-sim-helpers.mjs';
import { submit } from '../../helpers.mjs';
import { query } from '../../staff-rbac-helpers.mjs';
import {
  approve, audits, commandTest, confirm, execution, operator, ownedCharacter, proveIdentity, stored, withReviewer,
} from './gm-command-helpers.mjs';

const operations = ['staff.warning', 'staff.notation', 'staff.namelock', 'staff.ban', 'staff.unban'];
const copy = {
  en: {
    title: 'Staff sanctions', permission: 'Your role does not permit this operation.',
    noBans: 'There is no ban from this panel to lift.', invalid: 'Check the target and parameters',
    receipt: 'Game receipt', again: 'Open a new preview for confirmation and approval', superseded: 'A newer sanction decision exists for this account.', older: 'Older bans',
  },
  pl: {
    title: 'Sankcje personelu', permission: 'Twoja rola nie zezwala na tę operację.',
    noBans: 'Nie ma blokady z tego panelu, którą można zdjąć.', invalid: 'Sprawdź cel i parametry',
    receipt: 'Odpowiedź serwera gry', again: 'Otwórz nowy podgląd do potwierdzenia i zatwierdzenia', superseded: 'To konto ma już nowszą decyzję o sankcji.', older: 'Starsze blokady',
  },
};

const form = (operation, kind) =>
  `main form[action$="?operation=${operation}"]:has(input[name=kind][value=${kind}])`;

async function preview(page, subject, game, operation, kind, fields = {}) {
  await subject.refresh();
  await game.heartbeat();
  expect((await page.goto(subject.path)).status()).toBe(200);
  await submit(page, form(operation, kind), fields);
  await expect(page.getByRole('heading', { name: operation, exact: true })).toBeVisible();
  const { pathname, search } = new URL(page.url());
  return { id: pathname.split('/').at(-1), path: pathname + search, url: page.url() };
}

/** Fifty newer dispatched bans of the same character. Returns a cleanup. */
async function newerBans(id) {
  const copies = Array.from({ length: 50 }, () => uuid7());
  await query(
    `INSERT INTO admin_control_requests
     SELECT (jsonb_populate_record(r,jsonb_build_object('request_id',n,'admin_operation_id',n,
       'nonce','\\x'||replace(n::text,'-','')))).*
     FROM admin_control_requests r, unnest($2::uuid[]) n WHERE request_id=$1`, [id, copies],
  );
  await query(
    `INSERT INTO admin_control_command_intents
     SELECT (jsonb_populate_record(i,jsonb_build_object('id',n,'dispatched',n,'created_at',clock_timestamp(),
       'params',jsonb_set(i.params,'{sanction_id}',to_jsonb(n::text))))).*
     FROM admin_control_command_intents i, unnest($2::uuid[]) n WHERE id=$1`, [id, copies],
  );
  return async () => {
    await query('DELETE FROM admin_control_command_intents WHERE id=ANY($1)', [copies]);
    await query('DELETE FROM admin_control_requests WHERE request_id=ANY($1)', [copies]);
  };
}

commandTest(operations)('staff record a warning and lock a name on their own confirmation @i18n @layout', async ({
  page, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const game = adminAgent(settings);
  try {
    const subject = await ownedCharacter(settings, lang);
    const actor = await operator(page, lang, 'game_master_senior');
    expect(await game.hello()).toEqual({ status: 'registered' });
    expect((await page.goto(subject.path)).status()).toBe(200);
    await expect(page.locator('html')).toHaveAttribute('lang', lang);
    await expect(page.getByRole('heading', { name: copy[lang].title, exact: true })).toBeVisible();
    await expect(page.locator('main')).toContainText(copy[lang].noBans);
    expect(await page.evaluate(() => document.documentElement.scrollWidth))
      .toBeLessThanOrEqual(info.project.use.viewport.width);

    for (const [operation, kind, risk] of [
      ['staff.warning', 'record', 'R1'], ['staff.notation', 'record', 'R1'], ['staff.namelock', 'permanent', 'R2'],
    ]) {
      const receipt = await preview(page, subject, game, operation, kind, { evidence_refs: 'case:42 log:7' });
      await proveIdentity(page, actor, receipt, subject, game);
      expect(await game.poll()).toEqual([]);
      await confirm(page, receipt, subject, game, subject.character);
      const request = await execution(game, receipt, subject, { operation, risk_class: risk, approvals: [] });
      expect(request.params.evidence_refs).toEqual(['case:42', 'log:7']);
      await game.answer(request, 'success');
      expect((await page.reload()).status()).toBe(200);
      await expect(page.getByRole('heading', { name: copy[lang].receipt, exact: true }).locator('+ pre'))
        .toContainText(request.params.sanction_id);
      expect(await stored(receipt.id)).toEqual([{ status: 'succeeded' }]);
      expect((await audits(receipt.id, 'console.command.staff_admitted')).map(row => row.actor)).toEqual([actor.id]);
      const [numbered] = await audits(receipt.id, 'console.command.staff_numbered');
      expect(numbered.after.sanction_revision).toBe(numbered.before.sanction_revision + 1);
      expect(request.params.sanction_revision).toBe(numbered.after.sanction_revision);
      expect(await audits(receipt.id, 'console.command.staff_dispatched')).toHaveLength(1);
    }
  } finally {
    game.close();
  }
});

commandTest(operations)('a permanent ban needs a second person and can be lifted @i18n', async ({
  page, browser, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const game = adminAgent(settings);
  try {
    await withReviewer(browser, settings, info, async reviewer => {
      const subject = await ownedCharacter(settings, lang);
      const requester = await operator(page, lang, 'game_master_senior');
      const approver = await operator(reviewer, lang, 'game_master_senior');
      await game.hello();

      const ban = await preview(page, subject, game, 'staff.ban', 'permanent');
      await expect(page.locator('main')).toContainText('R4');
      await proveIdentity(page, requester, ban, subject, game);
      await confirm(page, ban, subject, game, subject.character);
      await approve(reviewer, approver, ban, subject, game);
      const banned = await execution(game, ban, subject, {
        operation: 'staff.ban', risk_class: 'R4', approvals: [{ admin_id: approver.id }],
        params: { expires_at: null, preview_digest: 'e2e-restart-preview' },
      });
      await game.answer(banned, 'success');
      expect(await stored(ban.id)).toEqual([{ status: 'succeeded' }]);

      await subject.refresh();
      await game.heartbeat();
      expect((await page.goto(subject.path)).status()).toBe(200);
      const option = page.locator(`${form('staff.unban', 'lift')} option`);
      // A ban behind many newer ones stays within reach.
      const cleanup = await newerBans(ban.id);
      await page.reload();
      await expect(option).toHaveCount(50);
      await expect(page.locator(`option[value="${banned.params.sanction_id}"]`)).toHaveCount(0);
      await page.getByRole('link', { name: copy[lang].older, exact: true }).click();
      await expect(option).toHaveCount(1);
      await expect(option).toHaveAttribute('value', banned.params.sanction_id);
      await page.locator(form('staff.unban', 'lift')).getByRole('button').click();
      await expect(page.getByRole('heading', { name: 'staff.unban', exact: true })).toBeVisible();
      await cleanup();
      const { pathname, search } = new URL(page.url());
      const lift = { id: pathname.split('/').at(-1), path: pathname + search, url: page.url() };
      await proveIdentity(page, requester, lift, subject, game);
      await confirm(page, lift, subject, game, subject.character);
      await approve(reviewer, approver, lift, subject, game);
      const lifted = await execution(game, lift, subject, {
        operation: 'staff.unban', risk_class: 'R3', params: { sanction_id: banned.params.sanction_id },
      });
      expect(lifted.params.sanction_revision).toBeGreaterThan(banned.params.sanction_revision);
      await game.answer(lifted, 'success');
      expect((await page.goto(subject.path)).status()).toBe(200);
      await expect(page.locator('main')).toContainText(copy[lang].noBans);
    });
  } finally {
    game.close();
  }
});

commandTest(operations)('only a confirmed command supersedes a waiting ban, and a refused preview can be redone @i18n', async ({
  page, browser, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const game = adminAgent(settings);
  try {
    await withReviewer(browser, settings, info, async reviewer => {
      const subject = await ownedCharacter(settings, lang);
      const requester = await operator(page, lang, 'game_master_senior');
      const approver = await operator(reviewer, lang, 'game_master_senior');
      await game.hello();
      const counter = async () => (await query(
        'SELECT revision::int FROM support_sanction_counters WHERE account_id=$1', [subject.account],
      ))[0]?.revision ?? 0;

      const refused = await preview(page, subject, game, 'staff.ban', 'permanent');
      await proveIdentity(page, requester, refused, subject, game);
      await confirm(page, refused, subject, game, subject.character);
      const [dryRun] = await game.poll();
      await game.answer(dryRun, 'refusal');
      expect((await page.goto(refused.url)).status()).toBe(200);
      const again = page.getByRole('link', { name: copy[lang].again, exact: true });
      await expect(again).toHaveAttribute('href', subject.path);
      await subject.refresh();
      await game.heartbeat();
      await again.click();
      await expect(page.locator(form('staff.ban', 'permanent'))).toBeVisible();
      expect(await counter()).toBe(1);

      const waiting = await preview(page, subject, game, 'staff.ban', 'permanent');
      await proveIdentity(page, requester, waiting, subject, game);
      await confirm(page, waiting, subject, game, subject.character);
      const [checked] = await game.poll();
      await game.answer(checked, 'success');
      // An abandoned preview takes no revision.
      await preview(page, subject, game, 'staff.notation', 'record');
      expect(await counter()).toBe(2);
      await proveIdentity(reviewer, approver, waiting, subject, game);
      const decision = reviewer.locator('main form:has(button[value=approve])');
      await decision.locator('[name=acknowledge]').check();
      await decision.locator('[name=confirmation]').fill(subject.character);

      const newer = await preview(page, subject, game, 'staff.notation', 'record');
      await proveIdentity(page, requester, newer, subject, game);
      await confirm(page, newer, subject, game, subject.character);
      expect(await counter()).toBe(3);
      await game.answer(await execution(game, newer, subject, { operation: 'staff.notation' }), 'success');
      await subject.refresh();
      await game.heartbeat();
      const [response] = await Promise.all([
        reviewer.waitForResponse(candidate => candidate.request().method() === 'POST'
          && new URL(candidate.url()).pathname === `/console/commands/${waiting.id}`),
        decision.locator('button[value=approve]').click(),
      ]);
      expect(response.status()).toBe(409);
      await expect(reviewer.locator('main')).toContainText(copy[lang].superseded);
      expect(await stored(waiting.id)).toEqual([]);
      expect(await game.poll()).toEqual([]);
    });
  } finally {
    game.close();
  }
});

commandTest(operations)('refusals leave nothing in the Game queue @i18n', async ({
  page, browser, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const game = adminAgent(settings);
  try {
    const subject = await ownedCharacter(settings, lang);
    const actor = await operator(page, lang, 'game_master_senior');
    await game.hello();
    expect((await page.goto(subject.path)).status()).toBe(200);
    const selector = form('staff.ban', 'temporary');
    const action = await page.locator(selector).getAttribute('action');
    await expect(page.locator(`${selector} [name=minutes]`)).toHaveAttribute('min', '30');
    const fields = await page.locator(selector).evaluate(node => Object.fromEntries(new FormData(node)));
    const post = (actorPage, target, values) => actorPage.request.post(target, {
      form: values, maxRedirects: 0, headers: { origin: settings.origin },
    });
    for (const bad of [{ minutes: '0' }, { minutes: '29' }, { minutes: 'soon' }, { minutes: '60', evidence_refs: 'bad/ref' }, { minutes: '60', extra: 'x' }]) {
      const response = await post(page, action, { ...fields, ...bad });
      expect(response.status()).toBe(400);
      expect(await response.text()).toContain(copy[lang].invalid);
    }
    expect((await post(page, action, { ...fields, minutes: '60', _csrf: '' })).status()).toBe(403);
    expect(await query(
      "SELECT after->>'reason' AS reason FROM audit_log WHERE actor=$1 AND action='console.command.staff_refused'", [actor.id],
    )).toEqual(Array(5).fill({ reason: 'invalid_input' }));

    // Support may warn but not ban.
    await withReviewer(browser, settings, info, async support => {
      await operator(support, lang, 'game_support');
      await subject.refresh();
      expect((await support.goto(subject.path)).status()).toBe(200);
      await expect(support.locator(form('staff.warning', 'record'))).toBeVisible();
      await expect(support.locator('main form[action$="?operation=staff.ban"]')).toHaveCount(0);
      await expect(support.locator('main')).toContainText(copy[lang].permission);
      const _csrf = await support.locator(`${form('staff.warning', 'record')} [name=_csrf]`).inputValue();
      expect((await post(support, action, { ...fields, _csrf, minutes: '60' })).status()).toBe(403);
    });
    expect(await game.poll()).toEqual([]);
  } finally {
    game.close();
  }
});

commandTest(['world.restart'])('staff sanctions are absent and refused until allowlisted @i18n', async ({
  page, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const subject = await ownedCharacter(settings, lang);
  const actor = await operator(page, lang, 'game_master_senior');
  expect((await page.goto(subject.path)).status()).toBe(200);
  await expect(page.getByRole('heading', { name: copy[lang].title, exact: true })).toHaveCount(0);
  await page.goto(`/${lang}/account/sudo`);
  const _csrf = await page.locator('main form [name=_csrf]').inputValue();
  const response = await page.request.post(`${subject.path}?operation=staff.warning`, {
    form: { _csrf, kind: 'record', evidence_refs: '' }, maxRedirects: 0, headers: { origin: settings.origin },
  });
  expect(response.status()).toBe(404);
  expect(await query('SELECT id FROM admin_control_command_intents WHERE requester=$1', [actor.id])).toEqual([]);
});
