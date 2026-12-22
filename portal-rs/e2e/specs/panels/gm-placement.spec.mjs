// A staff repair of the World or Channel of one character (Game side: the signed fixture agent).
import { adminAgent, characterName, worldId } from '../../admin-agent.mjs';
import { expect } from '../../fixtures.mjs';
import { uuid7 } from '../../game-sim-helpers.mjs';
import { submit } from '../../helpers.mjs';
import { query } from '../../staff-rbac-helpers.mjs';
import {
  approve, audits, commandTest, confirm, execution, operator, ownedCharacter, projection, proveIdentity, publishedCharacter,
  stored, withReviewer,
} from './gm-command-helpers.mjs';

const operation = 'character.transfer.placement';
const test = commandTest([operation], true, projection);
const copy = {
  en: { title: 'Move the character', permission: 'Your role does not permit this operation.', invalid: 'Check the target and parameters',
    stale: 'The character changed since you opened this page.',
    queued: 'The transfer is approved and waits to be sent to the game.',
    held: 'The transfer was sent once and waits until the game proves its outcome.', receipt: 'Game receipt' },
  pl: { title: 'Przeniesienie postaci', permission: 'Twoja rola nie zezwala na tę operację.', invalid: 'Sprawdź cel i parametry',
    stale: 'Postać zmieniła się od otwarcia tej strony.',
    queued: 'Przeniesienie jest zatwierdzone i czeka na wysłanie do gry.',
    held: 'Przeniesienie wysłano jeden raz i czeka, aż gra potwierdzi wynik.', receipt: 'Odpowiedź serwera gry' },
};
const form = kind => `main form[action$="?operation=${operation}"]:has(input[name=kind][value=${kind}])`;
const answers = {
  [operation]: ({ params }) => {
    const { placement } = params;
    return {
      account_id: params.account_id, character_id: params.character_id,
      character_revision: String(Number(params.expected_character_revision) + 1),
      projection_epoch: '1', projection_revision: '9', recovery_generation: '1',
      placement: placement.command === 'TransferCharacterWorld'
        ? { command: placement.command, from_world_id: placement.expected_from_world_id, world_id: placement.target_world_id }
        : { command: placement.command, world_id: placement.world_id, from_channel_id: placement.expected_from_channel_id,
          channel_id: placement.target_channel_id },
    };
  },
};
const filled = (extra = {}) => ({
  target_id: uuid7(), capacity_reservation_ref: uuid7(), transfer_policy_revision: '2', repair_decision_ref: uuid7(), ...extra,
});

async function open(page, subject, game) {
  await subject.refresh();
  await game.heartbeat();
  expect((await page.goto(subject.path)).status()).toBe(200);
}

/** The transfer ID is the one the form shows. */
async function preview(page, subject, game, kind, fields) {
  await open(page, subject, game);
  const transfer = await page.locator(form(kind)).locator('[name=transfer_operation_id]').inputValue();
  await submit(page, form(kind), fields);
  await expect(page.getByRole('heading', { name: operation, exact: true })).toBeVisible();
  const { pathname, search } = new URL(page.url());
  return { id: pathname.split('/').at(-1), path: pathname + search, url: page.url(), transfer };
}

test('a move needs a second person and settles on the Game receipt @i18n @layout', async ({
  page, browser, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const game = adminAgent(settings, answers);
  try {
    await withReviewer(browser, settings, info, async reviewer => {
      const subject = await publishedCharacter(settings, lang, characterName);
      const requester = await operator(page, lang, 'game_master_senior');
      const approver = await operator(reviewer, lang, 'game_master_senior');
      expect(await game.hello()).toEqual({ status: 'registered' });
      await open(page, subject, game);
      await expect(page.getByRole('heading', { name: copy[lang].title, exact: true })).toBeVisible();
      expect(await page.evaluate(() => document.documentElement.scrollWidth))
        .toBeLessThanOrEqual(info.project.use.viewport.width);
      const from = uuid7();
      for (const [kind, fields, revision] of [['channel', filled({ from_channel_id: from }), 8], ['world', filled(), 9]]) {
        const receipt = await preview(page, subject, game, kind, fields);
        await expect(page.locator('main')).toContainText('R4');
        await proveIdentity(page, requester, receipt, subject, game);
        await confirm(page, receipt, subject, game, subject.character);
        await approve(reviewer, approver, receipt, subject, game);
        await expect(reviewer.locator('main')).toContainText(copy[lang].queued);
        const request = await execution(game, receipt, subject, {
          operation, risk_class: 'R4', admin_operation_id: receipt.transfer, approvals: [{ admin_id: approver.id }],
          params: {
            account_id: subject.account, character_id: subject.character, transfer_operation_id: receipt.transfer,
            expected_character_revision: String(revision), expected_lifecycle_revision: String(revision), transfer_policy_revision: '2',
            capacity_reservation_ref: fields.capacity_reservation_ref,
            authorization: { profile: 'staff_repair', repair_decision_ref: fields.repair_decision_ref },
            placement: kind === 'world'
              ? { command: 'TransferCharacterWorld', expected_from_world_id: worldId, target_world_id: fields.target_id }
              : { command: 'TransferCharacterChannel', world_id: worldId, expected_from_channel_id: from, target_channel_id: fields.target_id },
            preview_digest: 'e2e-restart-preview',
          },
        });
        expect((await page.goto(receipt.url)).status()).toBe(200);
        await expect(page.locator('main')).toContainText(copy[lang].held);
        await game.answer(request, 'success');
        expect((await page.goto(receipt.url)).status()).toBe(200);
        await expect(page.getByRole('heading', { name: copy[lang].receipt, exact: true }).locator('+ pre'))
          .toContainText(fields.target_id);
        await expect(page.locator('main')).not.toContainText(copy[lang].held);
        expect(await stored(receipt.id)).toEqual([{ status: 'succeeded' }]);
        expect(await audits(receipt.id, 'console.command.correction_dispatched')).toMatchObject([{
          actor: requester.id, before: { world_id: worldId, character_revision: String(revision) }, after: { risk: 'R4', approver: approver.id },
        }]);
        // Game publishes the moved character: the next move names its new revision.
        await subject.publish(characterName, revision + 1);
      }
    });
  } finally {
    game.close();
  }
});

test('a refused move is never sent again and holds the character @i18n', async ({
  page, browser, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const game = adminAgent(settings, answers);
  try {
    await withReviewer(browser, settings, info, async reviewer => {
      const subject = await publishedCharacter(settings, lang, characterName);
      const requester = await operator(page, lang, 'game_master_senior');
      const approver = await operator(reviewer, lang, 'game_master_senior');
      await game.hello();
      await open(page, subject, game);
      const late = await page.locator(form('world')).evaluate(node => Object.fromEntries(new FormData(node)));
      const receipt = await preview(page, subject, game, 'world', filled());
      await proveIdentity(page, requester, receipt, subject, game);
      await confirm(page, receipt, subject, game, subject.character);
      await approve(reviewer, approver, receipt, subject, game);
      await game.answer(await execution(game, receipt, subject, { operation }), 'refusal');
      expect(await stored(receipt.id)).toEqual([{ status: 'rejected' }]);

      expect((await page.goto(receipt.url)).status()).toBe(200);
      await expect(page.locator('main')).toContainText(copy[lang].held);
      await expect(page.locator('main form')).toHaveCount(0);
      await open(page, subject, game);
      await expect(page.locator('main')).toContainText(copy[lang].held);
      await expect(page.locator(form('world'))).toHaveCount(0);
      // The step-up renewed the session, so the kept form needs its current token.
      await page.goto(`/${lang}/account/sudo`);
      const _csrf = await page.locator('main form [name=_csrf]').inputValue();
      const response = await page.request.post(`${subject.path}?operation=${operation}`, {
        form: { ...late, ...filled(), _csrf }, maxRedirects: 0, headers: { origin: settings.origin },
      });
      expect(response.status()).toBe(503);
      expect(await response.text()).toContain(copy[lang].held);
      expect(await game.poll()).toEqual([]);
    });
  } finally {
    game.close();
  }
});

test('unusable moves leave nothing in the Game queue @i18n', async ({
  page, browser, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const game = adminAgent(settings, answers);
  try {
    const subject = await publishedCharacter(settings, lang, characterName);
    const actor = await operator(page, lang, 'game_master_senior');
    await game.hello();
    await open(page, subject, game);
    const fields = {
      ...await page.locator(form('world')).evaluate(node => Object.fromEntries(new FormData(node))), ...filled(),
    };
    const post = (actorPage, values) => actorPage.request.post(`${subject.path}?operation=${operation}`, {
      form: values, maxRedirects: 0, headers: { origin: settings.origin },
    });
    const invalid = [
      { target_id: worldId }, { target_id: 'other' }, { capacity_reservation_ref: '' }, { transfer_policy_revision: '0' },
      { repair_decision_ref: '00000000-0000-0000-0000-000000000000' }, { from_channel_id: uuid7() }, { account_id: uuid7() },
    ];
    for (const bad of invalid) {
      const response = await post(page, { ...fields, ...bad });
      expect(response.status()).toBe(400);
      expect(await response.text()).toContain(copy[lang].invalid);
    }
    expect((await post(page, { ...fields, _csrf: '' })).status()).toBe(403);
    // Game changed the character after the form was shown.
    await subject.publish(characterName, 9);
    await subject.refresh();
    const late = await post(page, fields);
    expect(late.status()).toBe(409);
    expect(await late.text()).toContain(copy[lang].stale);
    expect(await query(
      "SELECT after->>'reason' AS reason FROM audit_log WHERE actor=$1 AND action='console.command.correction_refused' ORDER BY id",
      [actor.id],
    )).toEqual([...invalid.map(() => ({ reason: 'invalid_input' })), { reason: 'stale_revision' }]);

    await withReviewer(browser, settings, info, async support => {
      await operator(support, lang, 'game_support');
      await open(support, subject, game);
      await expect(support.locator(form('world'))).toHaveCount(0);
      await expect(support.getByRole('heading', { name: copy[lang].title, exact: true }).locator('xpath=..'))
        .toContainText(copy[lang].permission);
      await support.goto(`/${lang}/account/sudo`);
      const _csrf = await support.locator('main form [name=_csrf]').inputValue();
      expect((await post(support, { ...fields, _csrf })).status()).toBe(403);
    });
    expect(await game.poll()).toEqual([]);
  } finally {
    game.close();
  }
});

commandTest(['world.restart'], true, projection)('the move is absent and refused until allowlisted @i18n', async ({
  page, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const subject = await ownedCharacter(settings, lang);
  const actor = await operator(page, lang, 'game_master_senior');
  expect((await page.goto(subject.path)).status()).toBe(200);
  await expect(page.getByRole('heading', { name: copy[lang].title, exact: true })).toHaveCount(0);
  await page.goto(`/${lang}/account/sudo`);
  const _csrf = await page.locator('main form [name=_csrf]').inputValue();
  const response = await page.request.post(`${subject.path}?operation=${operation}`, {
    form: { ...filled(), _csrf }, maxRedirects: 0, headers: { origin: settings.origin },
  });
  expect(response.status()).toBe(404);
  expect(await query('SELECT id FROM admin_control_command_intents WHERE requester=$1', [actor.id])).toEqual([]);
});
