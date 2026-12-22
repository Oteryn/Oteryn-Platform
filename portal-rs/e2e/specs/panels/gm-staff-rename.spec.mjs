// character.rename.staff from the character page to a signed Game receipt (Game side: the signed fixture agent).
import { adminAgent, characterName } from '../../admin-agent.mjs';
import { expect } from '../../fixtures.mjs';
import { uuid7 } from '../../game-sim-helpers.mjs';
import { submit } from '../../helpers.mjs';
import { query } from '../../staff-rbac-helpers.mjs';
import {
  answerDryRun, audits, clickDecision, commandTest, confirm, execution, operator, ownedCharacter, projection, proveIdentity,
  publishedCharacter, stored, withReviewer,
} from './gm-command-helpers.mjs';

const operation = 'character.rename.staff';
const selector = `main form[action$="?operation=${operation}"]`;
const test = commandTest([operation], true, projection);
const copy = {
  en: {
    title: 'Rename the character', current: 'Current name', permission: 'Your role does not permit this operation.',
    invalid: 'Check the target and parameters',
    stale: 'The character changed since you opened this page.', receipt: 'Game receipt', again: 'Open a new preview to confirm it again',
    single: 'One person is enough', ready: 'Ready to carry out.', approval: 'second staff member',
    waiting: 'Waiting for the requester to carry it out', cancel: 'Cancel this command', cancelled: 'Cancelled',
    refused: 'The game refused this check. Nothing was changed. This name is not available. Code: CHAR_CMD_NAME_UNAVAILABLE',
    unconfirmed: 'The effect is unconfirmed',
    unavailable: 'The current name and state of this character cannot be confirmed right now.',
  },
  pl: {
    title: 'Zmiana imienia postaci', current: 'Obecne imię', permission: 'Twoja rola nie zezwala na tę operację.',
    invalid: 'Sprawdź cel i parametry',
    stale: 'Postać zmieniła się od otwarcia tej strony.', receipt: 'Odpowiedź serwera gry', again: 'Otwórz nowy podgląd, aby potwierdzić ponownie',
    single: 'Wystarczy jedna osoba', ready: 'Gotowe do wykonania.', approval: 'drugą osobę',
    waiting: 'Czeka na wykonanie przez osobę zgłaszającą', cancel: 'Anuluj polecenie', cancelled: 'Anulowano',
    refused: 'Gra odrzuciła to sprawdzenie. Niczego nie zmieniono. Ta nazwa jest niedostępna. Kod: CHAR_CMD_NAME_UNAVAILABLE',
    unconfirmed: 'Skutek jest niepotwierdzony',
    unavailable: 'Nie można teraz potwierdzić obecnego imienia i stanu tej postaci.',
  },
};

async function open(page, subject, game) {
  await subject.refresh();
  await game.heartbeat();
  expect((await page.goto(subject.path)).status()).toBe(200);
}

async function preview(page, subject, game, fields) {
  await open(page, subject, game);
  await submit(page, selector, fields);
  await expect(page.getByRole('heading', { name: operation, exact: true })).toBeVisible();
  const { pathname, search } = new URL(page.url());
  return { id: pathname.split('/').at(-1), path: pathname + search, url: page.url() };
}

test('one person carries out a rename and it settles on the Game receipt @i18n @layout', async ({
  page, browser, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const game = adminAgent(settings);
  try {
    await withReviewer(browser, settings, info, async colleague => {
      const subject = await publishedCharacter(settings, lang, characterName);
      const requester = await operator(page, lang, 'game_master_senior');
      await operator(colleague, lang, 'game_master_senior');
      expect(await game.hello()).toEqual({ status: 'registered' });
      await open(page, subject, game);
      await expect(page.locator('html')).toHaveAttribute('lang', lang);
      const heading = page.getByRole('heading', { name: copy[lang].title, exact: true });
      await expect(heading).toBeVisible();
      await expect(heading.locator('xpath=..')).toContainText(copy[lang].single);
      await expect(page.locator('main')).toContainText(`${copy[lang].current}: ${characterName}`);
      expect(await page.evaluate(() => document.documentElement.scrollWidth))
        .toBeLessThanOrEqual(info.project.use.viewport.width);

      const stream = uuid7();
      const receipt = await preview(page, subject, game, {
        requested_name: 'Aldric Vale', evidence_ref: 'case:42', namelock_stream: stream, namelock_revision: '3',
      });
      await expect(page.locator('main')).toContainText('R3');
      await expect(page.locator('main')).not.toContainText(copy[lang].approval);
      await proveIdentity(page, requester, receipt, subject, game);
      await confirm(page, receipt, subject, game, subject.character);
      // Nothing to carry out until Game answers the dry run.
      const decision = page.locator('main form:has(input[name=action][value=execute])');
      await expect(decision).toHaveCount(0);
      await expect(page.locator('main')).not.toContainText(copy[lang].approval);
      await answerDryRun(receipt, subject, game);
      await proveIdentity(page, requester, receipt, subject, game);
      await expect(page.locator('main')).toContainText(copy[lang].ready);
      await expect(page.locator('main')).not.toContainText(copy[lang].approval);
      await expect(page.locator('main button[value=approve], main button[value=reject]')).toHaveCount(0);
      expect(await page.evaluate(() => document.documentElement.scrollWidth))
        .toBeLessThanOrEqual(info.project.use.viewport.width);

      // The rename is nobody else's decision.
      expect((await colleague.goto(`/${lang}/admin/console/approvals`)).status()).toBe(200);
      await expect(colleague.locator('main')).not.toContainText(receipt.id);
      expect((await colleague.goto(receipt.url)).status()).toBe(404);

      await decision.locator('[name=acknowledge]').check();
      await decision.locator('[name=confirmation]').fill(subject.character);
      await clickDecision(page, decision.getByRole('button'), receipt.path);
      const request = await execution(game, receipt, subject, {
        operation, risk_class: 'R3', approvals: [], actor: { admin_id: requester.id },
        params: {
          requested_name: 'Aldric Vale', expected_character_revision: '8', evidence_ref: 'case:42',
          namelock_ref: { sanction_stream_id: stream, decision_revision: '3' },
          preview_digest: 'e2e-restart-preview',
        },
      });
      expect(request.approvals).toEqual([]);
      await game.answer(request, 'success');
      expect((await page.goto(receipt.url)).status()).toBe(200);
      await expect(page.getByRole('heading', { name: copy[lang].receipt, exact: true }).locator('+ pre'))
        .toContainText('Aldric Vale');
      expect(await stored(receipt.id)).toEqual([{ status: 'succeeded' }]);
      expect(await audits(receipt.id, 'console.command.correction_admitted')).toMatchObject([{
        actor: requester.id, before: { name: characterName, character_revision: '8' },
        after: { risk: 'R3', params: { requested_name: 'Aldric Vale' } },
      }]);
      expect(await audits(receipt.id, 'console.command.executed'))
        .toMatchObject([{ actor: requester.id, after: { reason: { ticket_ref: 'CASE-42' } } }]);
      const dispatched = await audits(receipt.id, 'console.command.correction_dispatched');
      expect(dispatched).toMatchObject([{ actor: requester.id, after: { executed_by: requester.id } }]);
      expect(dispatched[0].after).not.toHaveProperty('approver');
      expect(await audits(receipt.id, 'console.command.approved')).toEqual([]);
    });
  } finally {
    game.close();
  }
});

test('the requester can cancel a rename before carrying it out @i18n', async ({
  page, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const game = adminAgent(settings);
  try {
    const subject = await publishedCharacter(settings, lang, characterName);
    const requester = await operator(page, lang, 'game_master_senior');
    await game.hello();
    const receipt = await preview(page, subject, game, { requested_name: 'Aldric Vale', evidence_ref: 'case:42' });
    await proveIdentity(page, requester, receipt, subject, game);
    await confirm(page, receipt, subject, game, subject.character);
    await answerDryRun(receipt, subject, game);
    expect((await page.goto(`/console/commands/history?lang=${lang}`)).status()).toBe(200);
    await expect(page.locator('main')).toContainText(copy[lang].waiting);
    expect((await page.goto(receipt.url)).status()).toBe(200);
    await clickDecision(page, page.getByRole('button', { name: copy[lang].cancel, exact: true }), receipt.path);
    await expect(page.locator('main')).toContainText(copy[lang].cancelled);
    await expect(page.locator('main form')).toHaveCount(0);
    expect(await audits(receipt.id, 'console.command.cancelled')).toMatchObject([{ actor: requester.id }]);
    expect(await stored(receipt.id)).toEqual([]);
    expect(await game.poll()).toEqual([]);

    // Before the confirmation too: no step-up and nothing left to submit.
    const early = await preview(page, subject, game, { requested_name: 'Aldric Vale', evidence_ref: 'case:43' });
    await expect(page.locator('main input[name=action][value=confirm], main form[action*="/sudo?"], main a[href^="/console/commands/step-up?"]'))
      .not.toHaveCount(0);
    await clickDecision(page, page.getByRole('button', { name: copy[lang].cancel, exact: true }), early.path);
    await expect(page.locator('main')).toContainText(copy[lang].cancelled);
    await expect(page.locator('main form, main a[href^="/console/commands/step-up?"]')).toHaveCount(0);
  } finally {
    game.close();
  }
});

test('refused renames leave nothing in the Game queue @i18n', async ({
  page, browser, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const game = adminAgent(settings);
  try {
    const subject = await publishedCharacter(settings, lang, characterName);
    const actor = await operator(page, lang, 'game_master_senior');
    await game.hello();
    await open(page, subject, game);
    const action = await page.locator(selector).getAttribute('action');
    const fields = {
      ...await page.locator(selector).evaluate(node => Object.fromEntries(new FormData(node))),
      requested_name: 'Aldric Vale', evidence_ref: 'case:42',
    };
    const post = (actorPage, values) => actorPage.request.post(action, {
      form: values, maxRedirects: 0, headers: { origin: settings.origin },
    });
    const invalid = [
      { requested_name: 'Aldric1' }, { requested_name: characterName }, { evidence_ref: '' },
      { namelock_stream: uuid7() }, { namelock_revision: '3' }, { extra: 'x' },
    ];
    for (const bad of invalid) {
      const response = await post(page, { ...fields, ...bad });
      expect(response.status()).toBe(400);
      expect(await response.text()).toContain(copy[lang].invalid);
    }
    expect((await post(page, { ...fields, _csrf: '' })).status()).toBe(403);

    // Game changed the character after the form was shown.
    await subject.publish('Other Name', 9);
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
      await expect(support.locator(selector)).toHaveCount(0);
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

test('a rename that Game refused can be prepared again from the receipt @i18n', async ({
  page, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const game = adminAgent(settings);
  try {
    const subject = await publishedCharacter(settings, lang, characterName);
    const requester = await operator(page, lang, 'game_master_senior');
    await game.hello();
    const receipt = await preview(page, subject, game, { requested_name: 'Aldric Vale', evidence_ref: 'case:42' });
    await proveIdentity(page, requester, receipt, subject, game);
    await confirm(page, receipt, subject, game, subject.character);
    const [dryRun] = await game.poll();
    await game.answer(dryRun, 'refusal:CHAR_CMD_NAME_UNAVAILABLE');
    expect((await page.goto(receipt.url)).status()).toBe(200);
    await expect(page.getByRole('alert').filter({ hasText: copy[lang].refused })).toBeVisible();
    await expect(page.locator('main')).not.toContainText(copy[lang].unconfirmed);
    const again = page.getByRole('link', { name: copy[lang].again, exact: true });
    await expect(again).toHaveAttribute('href', subject.path);
    await subject.refresh();
    await game.heartbeat();
    await again.click();
    await expect(page.locator(selector)).toBeVisible();
  } finally {
    game.close();
  }
});

test('a character without a published state offers no rename @i18n', async ({
  page, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const game = adminAgent(settings);
  try {
    const subject = await ownedCharacter(settings, lang);
    await operator(page, lang, 'game_master_senior');
    await game.hello();
    await open(page, subject, game);
    await expect(page.locator(selector)).toHaveCount(0);
    await expect(page.locator('main')).toContainText(copy[lang].unavailable);
  } finally {
    game.close();
  }
});

commandTest(['world.restart'], true, projection)('the rename is absent and refused until allowlisted @i18n', async ({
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
    form: { _csrf }, maxRedirects: 0, headers: { origin: settings.origin },
  });
  expect(response.status()).toBe(404);
  expect(await query('SELECT id FROM admin_control_command_intents WHERE requester=$1', [actor.id])).toEqual([]);
});
