// Outfit and item corrections from the character page to a signed Game receipt (Game side: the signed fixture agent).
import { adminAgent, characterName } from '../../admin-agent.mjs';
import { expect } from '../../fixtures.mjs';
import { submit } from '../../helpers.mjs';
import { query } from '../../staff-rbac-helpers.mjs';
import {
  approve, audits, commandTest, confirm, execution, operator, ownedCharacter, projection, proveIdentity, publishedCharacter,
  stored, withReviewer,
} from './gm-command-helpers.mjs';

const outfit = 'character.outfit.correct';
const compensate = 'character.item.compensate';
const confiscate = 'character.item.confiscate';
const test = commandTest([outfit, compensate, confiscate], true, projection);
const copy = {
  en: { title: 'Outfit and item corrections', permission: 'Your role does not permit this operation.', invalid: 'Check the target and parameters',
    unavailable: 'The current name and state of this character cannot be confirmed right now.', receipt: 'Game receipt' },
  pl: { title: 'Korekty wyglądu i przedmiotów', permission: 'Twoja rola nie zezwala na tę operację.', invalid: 'Sprawdź cel i parametry',
    unavailable: 'Nie można teraz potwierdzić obecnego imienia i stanu tej postaci.', receipt: 'Odpowiedź serwera gry' },
};
const outfitFields = {
  outfit_key: 'outfit.citizen', colour_1: '1', colour_2: '2', colour_3: '3', colour_4: '4', addons: '3', mount_key: 'mount.horse',
  content_revision: 'content-8', expected_appearance_revision: 'appearance-1', expected_entitlement_revision: 'entitlement-1',
  evidence_ref: 'case:42',
};
const item = {
  item_definition_key: 'item:sword', definition_revision: 'definition-1', quantity: '2', provenance_ref: 'loss-log:9',
  line_id: 'line-1', expected_inventory_revision: 'inventory-1',
};
const compensateFields = { ...item, loss_id: 'loss-9', expected_loss_revision: 'loss-1' };
const confiscateFields = { ...item, quantity: '1', item_instance_id: 'item-5', expected_custody_revision: 'custody-1' };
const form = operation => `main form[action$="?operation=${operation}"]`;

async function open(page, subject, game) {
  await subject.refresh();
  await game.heartbeat();
  expect((await page.goto(subject.path)).status()).toBe(200);
}

async function preview(page, subject, game, operation, fields) {
  await open(page, subject, game);
  await submit(page, form(operation), fields);
  await expect(page.getByRole('heading', { name: operation, exact: true })).toBeVisible();
  const { pathname, search } = new URL(page.url());
  return { id: pathname.split('/').at(-1), path: pathname + search, url: page.url() };
}

test('an outfit correction runs on the requester\'s own confirmation @i18n @layout', async ({
  page, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const game = adminAgent(settings);
  try {
    const subject = await publishedCharacter(settings, lang, characterName);
    const actor = await operator(page, lang, 'game_master_senior');
    expect(await game.hello()).toEqual({ status: 'registered' });
    await open(page, subject, game);
    await expect(page.locator('html')).toHaveAttribute('lang', lang);
    await expect(page.getByRole('heading', { name: copy[lang].title, exact: true })).toBeVisible();
    expect(await page.evaluate(() => document.documentElement.scrollWidth))
      .toBeLessThanOrEqual(info.project.use.viewport.width);

    const receipt = await preview(page, subject, game, outfit, outfitFields);
    await proveIdentity(page, actor, receipt, subject, game);
    await confirm(page, receipt, subject, game, subject.character);
    const request = await execution(game, receipt, subject, {
      operation: outfit, risk_class: 'R2', approvals: [],
      params: { outfit_key: 'outfit.citizen', colours: [1, 2, 3, 4], addons: 3, mount_key: 'mount.horse' },
    });
    await game.answer(request, 'success');
    expect((await page.goto(receipt.url)).status()).toBe(200);
    await expect(page.getByRole('heading', { name: copy[lang].receipt, exact: true }).locator('+ pre'))
      .toContainText('appearance-2');
    expect(await stored(receipt.id)).toEqual([{ status: 'succeeded' }]);
    expect(await audits(receipt.id, 'console.command.correction_dispatched')).toMatchObject([{
      actor: actor.id, before: { expected_appearance_revision: 'appearance-1' }, after: { risk: 'R2' },
    }]);
  } finally {
    game.close();
  }
});

test('item corrections need a second person @i18n', async ({ page, browser, commandHarness: settings }, info) => {
  const lang = info.project.metadata.locale;
  const game = adminAgent(settings);
  try {
    await withReviewer(browser, settings, info, async reviewer => {
      const subject = await publishedCharacter(settings, lang, characterName);
      const requester = await operator(page, lang, 'game_master_senior');
      const approver = await operator(reviewer, lang, 'game_master_senior');
      await game.hello();
      for (const [operation, risk, fields, expected] of [
        [compensate, 'R3', compensateFields, { quantity: 2, loss_id: 'loss-9' }],
        [confiscate, 'R4', confiscateFields, { quantity: 1, item_instance_id: 'item-5', custody_location: 'character_backpack' }],
      ]) {
        const receipt = await preview(page, subject, game, operation, fields);
        await expect(page.locator('main')).toContainText(risk);
        await proveIdentity(page, requester, receipt, subject, game);
        await confirm(page, receipt, subject, game, subject.character);
        await approve(reviewer, approver, receipt, subject, game);
        const request = await execution(game, receipt, subject, {
          operation, risk_class: risk, approvals: [{ admin_id: approver.id }],
          params: { ...expected, preview_digest: 'e2e-restart-preview' },
        });
        await game.answer(request, 'success');
        expect((await page.goto(receipt.url)).status()).toBe(200);
        await expect(page.getByRole('heading', { name: copy[lang].receipt, exact: true }).locator('+ pre'))
          .toContainText('inventory-2');
        expect(await stored(receipt.id)).toEqual([{ status: 'succeeded' }]);
        expect(await audits(receipt.id, 'console.command.correction_dispatched'))
          .toMatchObject([{ actor: requester.id, after: { risk, approver: approver.id } }]);
      }
    });
  } finally {
    game.close();
  }
});

test('refused corrections leave nothing in the Game queue @i18n', async ({
  page, browser, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const game = adminAgent(settings);
  try {
    const subject = await publishedCharacter(settings, lang, characterName);
    const actor = await operator(page, lang, 'game_master_senior');
    await game.hello();
    await open(page, subject, game);
    const filled = async (actorPage, operation, fields) => ({
      ...await actorPage.locator(form(operation)).evaluate(node => Object.fromEntries(new FormData(node))), ...fields,
    });
    const post = (actorPage, operation, values) => actorPage.request.post(`${subject.path}?operation=${operation}`, {
      form: values, maxRedirects: 0, headers: { origin: settings.origin },
    });
    const bad = [
      [outfit, outfitFields, { colour_4: '65536' }], [outfit, outfitFields, { outfit_key: 'two words' }],
      [compensate, compensateFields, { quantity: '101' }], [compensate, compensateFields, { preview_digest: 'forged' }],
      [confiscate, confiscateFields, { custody_location: 'depot' }], [confiscate, confiscateFields, { quantity: '0' }],
    ];
    for (const [operation, fields, change] of bad) {
      const response = await post(page, operation, { ...await filled(page, operation, fields), ...change });
      expect(response.status()).toBe(400);
      expect(await response.text()).toContain(copy[lang].invalid);
    }
    expect((await post(page, outfit, { ...await filled(page, outfit, outfitFields), _csrf: '' })).status()).toBe(403);
    expect(await query(
      "SELECT after->>'reason' AS reason FROM audit_log WHERE actor=$1 AND action='console.command.correction_refused'", [actor.id],
    )).toEqual(bad.map(() => ({ reason: 'invalid_input' })));

    // Game publishes no state for this character, so nothing shows that it is free.
    const unknown = await ownedCharacter(settings, lang);
    await open(page, unknown, game);
    for (const [operation, fields] of [[outfit, outfitFields], [compensate, compensateFields], [confiscate, confiscateFields]]) {
      const response = await page.request.post(`${unknown.path}?operation=${operation}`, {
        form: await filled(page, operation, fields), maxRedirects: 0, headers: { origin: settings.origin },
      });
      expect(response.status()).toBe(503);
      expect(await response.text()).toContain(copy[lang].unavailable);
    }
    await open(page, subject, game);

    await withReviewer(browser, settings, info, async support => {
      await operator(support, lang, 'game_support');
      await open(support, subject, game);
      const section = support.locator('section:has(> h2#character-corrections)');
      await expect(section.getByText(copy[lang].permission)).toHaveCount(3);
      await expect(section.locator('form')).toHaveCount(0);
      await support.goto(`/${lang}/account/sudo`);
      const _csrf = await support.locator('main form [name=_csrf]').inputValue();
      expect((await post(support, confiscate, { ...confiscateFields, custody_location: 'character_backpack', _csrf })).status()).toBe(403);
    });
    expect(await game.poll()).toEqual([]);
  } finally {
    game.close();
  }
});

commandTest(['world.restart'])('corrections are absent and refused until allowlisted @i18n', async ({
  page, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const subject = await ownedCharacter(settings, lang);
  const actor = await operator(page, lang, 'game_master_senior');
  expect((await page.goto(subject.path)).status()).toBe(200);
  await expect(page.getByRole('heading', { name: copy[lang].title, exact: true })).toHaveCount(0);
  await page.goto(`/${lang}/account/sudo`);
  const _csrf = await page.locator('main form [name=_csrf]').inputValue();
  for (const operation of [outfit, compensate, confiscate]) {
    const response = await page.request.post(`${subject.path}?operation=${operation}`, {
      form: { _csrf }, maxRedirects: 0, headers: { origin: settings.origin },
    });
    expect(response.status()).toBe(404);
  }
  expect(await query('SELECT id FROM admin_control_command_intents WHERE requester=$1', [actor.id])).toEqual([]);
});
