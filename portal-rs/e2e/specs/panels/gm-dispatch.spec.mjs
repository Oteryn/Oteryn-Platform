// Console actions and catalog reads from their own page to a signed Game receipt (Game side: the signed fixture agent).
import { adminAgent, agentId, catalogReads, characterId, nodeId, resultRevision, worldId } from '../../admin-agent.mjs';
import { expect } from '../../fixtures.mjs';
import { submit } from '../../helpers.mjs';
import { query } from '../../staff-rbac-helpers.mjs';
import { audits, clickDecision, commandTest, operator, proveIdentity, stored, withReviewer } from './gm-command-helpers.mjs';

const kick = 'player.kick';
const teleport = 'player.teleport';
const broadcast = 'world.broadcast';
const drain = 'node.drain';
const test = commandTest([kick, teleport, broadcast, drain]);
const readsTest = commandTest([], true, { PORTAL_ADMIN_CONTROL_CATALOG_READS: 'true' });
const copy = {
  en: {
    receipt: 'Game receipt', selfApproval: 'A different staff member must approve this command.',
    '/console/agents': 'Game agent catalog', '/console/analytics-catalog': 'Game analytics catalog',
  },
  pl: {
    receipt: 'Odpowiedź serwera gry', selfApproval: 'Polecenie musi zatwierdzić inna osoba z zespołu.',
    '/console/agents': 'Katalog agentów gry', '/console/analytics-catalog': 'Katalog analityki gry',
  },
};
// These targets need no ownership evidence, so only the agent has to stay current.
const subject = { refresh: async () => {} };
const noTarget = { world_id: null, node_id: null, character_id: null, account_ref: null };
const characterPage = lang => `/${lang}/admin/console/characters/${worldId}/${characterId}`;
const opsPage = lang => `/${lang}/admin/console/worlds/${worldId}/ops`;
const nodePage = lang => `/${lang}/admin/console/worlds?agent=${agentId}&world=${worldId}&node=${nodeId}`;
const drainForm = 'main form[action*="/admin/console/worlds/drain"]';

async function open(page, path, game, info) {
  await game.heartbeat();
  expect((await page.goto(path)).status()).toBe(200);
  await expect(page.locator('html')).toHaveAttribute('lang', info.project.metadata.locale);
  expect(await page.evaluate(() => document.documentElement.scrollWidth))
    .toBeLessThanOrEqual(info.project.use.viewport.width);
}

async function preview(page, form, operation, fields) {
  await submit(page, form, fields);
  await expect(page.getByRole('heading', { name: operation, exact: true })).toBeVisible();
  const { pathname, search } = new URL(page.url());
  return { id: pathname.split('/').at(-1), path: pathname + search, url: page.url() };
}

async function confirm(page, receipt) {
  const decision = page.locator('main form:has(input[name=action][value=confirm])');
  await decision.locator('[name=code]').fill('E2E_DISPATCH');
  await decision.locator('[name=reason]').fill('Verified live operation');
  await decision.locator('[name=ticket_ref]').fill('CASE-42');
  await clickDecision(page, decision.getByRole('button'), receipt.path);
}

/** Exactly one signed execution of this receipt reaches Game; its answer reaches the page. */
async function finish(page, game, receipt, lang, actor, expected, shown) {
  const requests = await game.poll();
  expect(requests).toHaveLength(1);
  expect(requests[0]).toMatchObject({
    request_id: receipt.id, dry_run: false, risk_class: 'R2', actor: { admin_id: actor.id },
    reason: { code: 'E2E_DISPATCH', text: 'Verified live operation', ticket_ref: 'CASE-42' }, ...expected,
  });
  expect(await stored(receipt.id)).toEqual([{ status: 'delivered' }]);
  await game.answer(requests[0], 'success');
  expect((await page.goto(receipt.url)).status()).toBe(200);
  const result = page.getByRole('heading', { name: copy[lang].receipt, exact: true }).locator('+ pre');
  for (const value of shown) await expect(result).toContainText(value);
  expect(await stored(receipt.id)).toEqual([{ status: 'succeeded' }]);
  for (const action of ['console.command.previewed', 'console.command.confirmed']) {
    expect(await audits(receipt.id, action)).toMatchObject([{ actor: actor.id }]);
  }
}

test('kick and teleport run from the character page @i18n @layout', async ({ page, commandHarness: settings }, info) => {
  const lang = info.project.metadata.locale;
  const game = adminAgent(settings);
  try {
    const actor = await operator(page, lang, 'game_support');
    expect(await game.hello()).toEqual({ status: 'registered' });
    const form = (operation, kind) =>
      `main form[action$="?operation=${operation}"]:has(input[name=destination_kind][value="${kind}"])`;
    for (const [operation, kind, fields, params, shown] of [
      [kick, '', { expected_session_generation: '18446744073709551615' },
        { expected_session_generation: '18446744073709551615' }, ['"fenced_session_generation": "18446744073709551615"']],
      [teleport, 'coordinates', {
        'destination.position.x': '32000', 'destination.position.y': '32001', 'destination.position.z': '7',
      }, { destination: { kind: 'coordinates', position: { x: 32000, y: 32001, z: 7 } } }, ['32000', '32001']],
      [teleport, 'temple', {}, { destination: { kind: 'temple' } }, ['"to_position"', '200']],
    ]) {
      await open(page, characterPage(lang), game, info);
      const receipt = await preview(page, form(operation, kind), operation, fields);
      await proveIdentity(page, actor, receipt, subject, game);
      await confirm(page, receipt);
      await finish(page, game, receipt, lang, actor, {
        operation, params, approvals: [], target: { ...noTarget, world_id: worldId, character_id: characterId },
      }, shown);
    }
  } finally {
    game.close();
  }
});

test('a broadcast runs from the world operations page @i18n @layout', async ({ page, commandHarness: settings }, info) => {
  const lang = info.project.metadata.locale;
  const game = adminAgent(settings);
  try {
    const actor = await operator(page, lang);
    await game.hello();
    await open(page, opsPage(lang), game, info);
    const text = lang === 'pl' ? 'Przerwa techniczna za chwilę.' : 'Maintenance shortly.';
    const receipt = await preview(page, `main form:has(input[name=operation][value="${broadcast}"])`, broadcast, { text });
    await proveIdentity(page, actor, receipt, subject, game);
    await confirm(page, receipt);
    await finish(page, game, receipt, lang, actor, {
      operation: broadcast, params: { text }, approvals: [], target: { ...noTarget, world_id: worldId },
    }, ['"recipients": 41']);
  } finally {
    game.close();
  }
});

test('a node drain needs a second person @i18n @layout', async ({ page, browser, commandHarness: settings }, info) => {
  const lang = info.project.metadata.locale;
  const game = adminAgent(settings);
  try {
    await withReviewer(browser, settings, info, async reviewer => {
      const requester = await operator(page, lang);
      const approver = await operator(reviewer, lang);
      await game.hello();
      await open(page, nodePage(lang), game, info);
      const receipt = await preview(page, drainForm, drain, {});
      await proveIdentity(page, requester, receipt, subject, game);
      const target = { ...noTarget, world_id: worldId, node_id: nodeId };
      const decision = page.locator('main form:has(input[name=action][value=confirm])');
      await decision.locator('[name=acknowledge]').check();
      await decision.locator('[name=confirmation]').fill(nodeId);
      await confirm(page, receipt);

      const [dryRun, ...rest] = await game.poll();
      expect(rest).toEqual([]);
      expect(dryRun).toMatchObject({ operation: drain, dry_run: true, target });
      expect(dryRun.request_id).not.toBe(receipt.id);
      await game.answer(dryRun, 'success');

      await proveIdentity(reviewer, approver, receipt, subject, game);
      const approval = reviewer.locator('main form:has(button[value=approve])');
      await approval.locator('[name=acknowledge]').check();
      const fields = await approval.evaluate(node => Object.fromEntries(new FormData(node)));
      await page.goto(`/${lang}/account/sudo`);
      const own = await page.request.post(receipt.path, {
        form: { ...fields, action: 'approve', _csrf: await page.locator('main form [name=_csrf]').inputValue() },
        headers: { origin: settings.origin }, maxRedirects: 0,
      });
      expect(own.status()).toBe(403);
      expect(await own.text()).toContain(copy[lang].selfApproval);
      expect(await game.poll()).toEqual([]);

      await clickDecision(reviewer, approval.locator('button[value=approve]'), receipt.path);
      await finish(page, game, receipt, lang, requester, {
        operation: drain, target, approvals: [{ admin_id: approver.id }],
      }, ['"admission_closed": true', '"sessions_remaining": 0']);
      expect(await audits(receipt.id, 'console.command.approved')).toMatchObject([{ actor: approver.id }]);
    });
  } finally {
    game.close();
  }
});

test('bad input and missing permission leave nothing in the Game queue @i18n', async ({
  page, browser, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const game = adminAgent(settings);
  try {
    const world = await operator(page, lang);
    await game.hello();
    const csrf = async actor => {
      await actor.goto(`/${lang}/account/sudo`);
      return actor.locator('main form [name=_csrf]').inputValue();
    };
    const post = (actor, path, form) => actor.request.post(path, {
      form, headers: { origin: settings.origin }, maxRedirects: 0,
    });
    const drainPage = nodePage(lang).replace('/worlds?', '/worlds/drain?');
    const actions = [
      [`${characterPage(lang)}?operation=${kick}`, { destination_kind: '', expected_session_generation: '4' }],
      [`${characterPage(lang)}?operation=${teleport}`, { destination_kind: 'temple' }],
      [opsPage(lang), { operation: broadcast, text: 'Maintenance shortly.' }],
      [drainPage, { preview_digest: 'null' }],
    ];
    await withReviewer(browser, settings, info, async moderator => {
      const player = await operator(moderator, lang, 'game_support');
      const token = { world: await csrf(page), player: await csrf(moderator) };
      // A moderator holds no world or node operations; an operator holds no player moderation.
      for (const [index, [path, fields]] of actions.entries()) {
        const [allowed, denied, own, foreign] = index < 2
          ? [moderator, page, token.player, token.world] : [page, moderator, token.world, token.player];
        expect((await post(denied, path, { ...fields, _csrf: foreign })).status()).toBe(403);
        expect((await post(allowed, path, { ...fields, _csrf: '' })).status()).toBe(403);
        expect((await post(allowed, path, { ...fields, _csrf: own, unexpected: 'field' })).status()).toBe(400);
      }
      for (const [path, fields] of [
        [actions[0][0], { destination_kind: '', expected_session_generation: '0' }],
        [actions[0][0], { destination_kind: '', expected_session_generation: '18446744073709551616' }],
        [actions[1][0], {
          destination_kind: 'coordinates', 'destination.position.x': 'far',
          'destination.position.y': '1', 'destination.position.z': '7',
        }],
      ]) expect((await post(moderator, path, { ...fields, _csrf: token.player })).status()).toBe(400);
      for (const text of ['', 'x'.repeat(256)]) {
        expect((await post(page, opsPage(lang), { operation: broadcast, text, _csrf: token.world })).status()).toBe(400);
      }
      expect((await post(page, drainPage, { preview_digest: 'forged', _csrf: token.world })).status()).toBe(400);
      expect(await query(
        'SELECT id FROM admin_control_command_intents WHERE requester=ANY($1::uuid[])', [[world.id, player.id]],
      )).toEqual([]);
    });
    expect(await game.poll()).toEqual([]);
  } finally {
    game.close();
  }
});

readsTest('the Game catalogs render their signed results @i18n @layout', async ({
  page, browser, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const game = adminAgent(settings, catalogReads);
  try {
    const actor = await operator(page, lang);
    expect(await game.hello()).toEqual({ status: 'registered' });
    for (const [route, operation, permission, shown] of [
      ['/console/agents', 'admin.agent.list', 'game.ops.read', ['game-reported-agent', 'game-reported-digest']],
      ['/console/analytics-catalog', 'analytics.catalog', 'game.analytics.read', ['e2e-players-online', 'e2e-metric-revision']],
    ]) {
      const path = `${route}?agent=${agentId}&lang=${lang}`;
      await open(page, path, game, info);
      await expect(page.locator('main')).toContainText(copy[lang][route]);
      await submit(page, `main form:has(input[name=operation][value="${operation}"])`, {});
      const id = new URL(page.url()).searchParams.get('request');
      const requests = await game.poll();
      expect(requests).toHaveLength(1);
      expect(requests[0]).toMatchObject({
        request_id: id, operation, risk_class: 'R0', target: noTarget, actor: { admin_id: actor.id, permission },
      });
      for (const value of shown) await expect(page.locator('main')).not.toContainText(value);
      await game.answer(requests[0], 'success');
      expect((await page.reload()).status()).toBe(200);
      for (const value of [...shown, resultRevision]) await expect(page.locator('main')).toContainText(value);
      expect(await stored(id)).toEqual([{ status: 'succeeded' }]);
      await withReviewer(browser, settings, info, async outsider => {
        await operator(outsider, lang, 'game_dba');
        expect((await outsider.goto(path)).status()).toBe(403);
      });
    }
  } finally {
    game.close();
  }
});

commandTest([])('actions and catalogs stay closed until they are enabled @i18n', async ({
  page, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const game = adminAgent(settings);
  try {
    const actor = await operator(page, lang);
    await game.hello();
    for (const [path, operation] of [
      ['/console/agents', 'admin.agent.list'], ['/console/analytics-catalog', 'analytics.catalog'],
    ]) {
      await open(page, `${path}?agent=${agentId}&lang=${lang}`, game, info);
      await expect(page.locator(`main form:has(input[value="${operation}"])`)).toHaveCount(0);
      await expect(page.getByRole('link', { name: copy[lang][path], exact: true })).toHaveCount(0);
      await page.goto(`/${lang}/account/sudo`);
      const refused = await page.request.post(path, {
        form: { _csrf: await page.locator('main form [name=_csrf]').inputValue(), agent: agentId, operation, lang, target: '' },
        headers: { origin: settings.origin }, maxRedirects: 0,
      });
      expect(refused.status()).toBe(503);
    }
    await open(page, nodePage(lang), game, info);
    await expect(page.locator(drainForm)).toHaveCount(0);
    await open(page, opsPage(lang), game, info);
    await expect(page.locator(`main form:has(input[value="${broadcast}"]) textarea[name=text]`)).toBeDisabled();
    expect(await query('SELECT id FROM admin_control_command_intents WHERE requester=$1', [actor.id])).toEqual([]);
    expect(await game.poll()).toEqual([]);
  } finally {
    game.close();
  }
});
