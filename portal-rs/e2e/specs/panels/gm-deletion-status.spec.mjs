// character.deletion.status.get from the character page to a signed Game answer (Game side: the signed fixture agent).
import { adminAgent, characterName, worldId } from '../../admin-agent.mjs';
import { expect } from '../../fixtures.mjs';
import { uuid7 } from '../../game-sim-helpers.mjs';
import { submit } from '../../helpers.mjs';
import { query } from '../../staff-rbac-helpers.mjs';
import {
  commandTest, operator, ownedCharacter, projection, publishedCharacter, stored, withReviewer,
} from './gm-command-helpers.mjs';

const operation = 'character.deletion.status.get';
const permission = 'game.player.deletion.status.read';
const selector = `main form[action$="?operation=${operation}"]`;
const test = commandTest([operation], true, projection);
const copy = {
  en: {
    title: 'Deletion status', permission: 'Your role does not permit this operation.',
    invalid: 'Check the target and parameters',
    pending: 'The deletion is scheduled. The character still exists.',
    overdue: 'The waiting period is over, but the game has not confirmed the deletion.',
    deleted: 'The game confirmed that the character was deleted.',
    refused: 'The game refused the question. This says nothing about the deletion.',
  },
  pl: {
    title: 'Stan usunięcia', permission: 'Twoja rola nie zezwala na tę operację.',
    invalid: 'Sprawdź cel i parametry',
    pending: 'Usunięcie jest zaplanowane. Postać nadal istnieje.',
    overdue: 'Czas oczekiwania minął, ale gra nie potwierdziła usunięcia.',
    deleted: 'Gra potwierdziła, że postać została usunięta.',
    refused: 'Gra odrzuciła pytanie. To nic nie mówi o usunięciu.',
  },
};
const seconds = offset => String(Math.floor(Date.now() / 1000) + offset);

/** The Game answer for each case the operator can meet. */
const answers = {
  pending: () => ({ lifecycle: 'DELETION_PENDING', deletion_effective_at: seconds(3600) }),
  overdue: () => ({ lifecycle: 'DELETION_PENDING', deletion_effective_at: seconds(-60) }),
  deleted: ({ params }) => ({
    lifecycle: 'DELETED', deletion_effective_at: seconds(-60), finalized_at: seconds(-30),
    tombstone_ref: params.schedule_operation_id,
  }),
};

function agent(settings) {
  const game = { answer: 'pending' };
  return Object.assign(game, {
    wire: adminAgent(settings, {
      [operation]: request => ({
        character_revision: '9', projection_epoch: '1', projection_revision: '2', source_observed_at: seconds(0),
        ...answers[game.answer](request),
      }),
    }),
  });
}

async function open(page, subject, game) {
  await subject.refresh();
  await game.wire.heartbeat();
  expect((await page.goto(subject.path)).status()).toBe(200);
}

test('a deletion status check shows what Game answered @i18n @layout', async ({
  page, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const game = agent(settings);
  try {
    const subject = await publishedCharacter(settings, lang, characterName);
    const actor = await operator(page, lang, 'game_master_senior');
    expect(await game.wire.hello()).toEqual({ status: 'registered' });
    const schedule = uuid7();
    await subject.publish(characterName, 9, { schedule, scheduled: seconds(-60), effective: seconds(3600) });
    for (const outcome of ['pending', 'overdue', 'deleted', 'refused']) {
      await open(page, subject, game);
      await expect(page.locator('html')).toHaveAttribute('lang', lang);
      await expect(page.getByRole('heading', { name: copy[lang].title, exact: true })).toBeVisible();
      // The published schedule is offered, so nobody has to look it up.
      await expect(page.locator(selector).locator('[name=schedule_operation_id]')).toHaveValue(schedule);
      await submit(page, selector, { case_ref: 'case-17' });
      const answer = page.locator('#deletion-answer');
      await expect(answer.getByRole('link')).toHaveAttribute('href', /\?deletion=/);
      const id = new URL(page.url()).searchParams.get('deletion');
      const requests = await game.wire.poll();
      expect(requests).toHaveLength(1);
      expect(requests[0]).toMatchObject({
        request_id: id, admin_operation_id: id, operation, risk_class: 'R1', dry_run: false,
        actor: { admin_id: actor.id, permission },
        target: { world_id: worldId, node_id: null, character_id: subject.character, account_ref: subject.account },
        params: { schedule_operation_id: schedule, case_ref: 'case-17' },
      });
      game.answer = outcome;
      await game.wire.answer(requests[0], outcome === 'refused' ? 'refusal' : 'success');
      await game.wire.heartbeat();
      await answer.getByRole('link').click();
      await expect(answer.getByRole('status')).toHaveText(copy[lang][outcome]);
      await expect(answer.locator('time')).toHaveCount({ pending: 3, overdue: 3, deleted: 4, refused: 0 }[outcome]);
      expect(await page.evaluate(() => document.documentElement.scrollWidth))
        .toBeLessThanOrEqual(info.project.use.viewport.width);
      expect(await stored(id)).toEqual([{ status: outcome === 'refused' ? 'rejected' : 'succeeded' }]);
      expect(await query(
        "SELECT actor,after->>'state' AS state FROM audit_log WHERE request_id=$1 AND action='console.viewed'", [id],
      )).toEqual([{ actor: actor.id, state: `character-deletion-${outcome}` }]);
    }
  } finally {
    game.wire.close();
  }
});

test('refused deletion status checks leave nothing in the Game queue @i18n', async ({
  page, browser, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const game = agent(settings);
  try {
    const subject = await publishedCharacter(settings, lang, characterName);
    await operator(page, lang, 'game_master_senior');
    await game.wire.hello();
    await open(page, subject, game);
    const action = await page.locator(selector).getAttribute('action');
    const fields = {
      ...await page.locator(selector).evaluate(node => Object.fromEntries(new FormData(node))),
      schedule_operation_id: uuid7(), case_ref: 'case-17',
    };
    const post = (actorPage, values) => actorPage.request.post(action, {
      form: values, maxRedirects: 0, headers: { origin: settings.origin },
    });
    for (const bad of [{ schedule_operation_id: '' }, { schedule_operation_id: 'x' }, { case_ref: '' }, { case_ref: 'a b' }, { extra: 'x' }]) {
      const response = await post(page, { ...fields, ...bad });
      expect(response.status()).toBe(400);
      expect(await response.text()).toContain(copy[lang].invalid);
    }
    expect((await post(page, { ...fields, _csrf: '' })).status()).toBe(403);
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
    expect(await game.wire.poll()).toEqual([]);
  } finally {
    game.wire.close();
  }
});

commandTest(['world.restart'], true, projection)('the deletion status is absent and refused until allowlisted @i18n', async ({
  page, commandHarness: settings,
}, info) => {
  const lang = info.project.metadata.locale;
  const game = agent(settings);
  try {
    const subject = await ownedCharacter(settings, lang);
    await operator(page, lang, 'game_master_senior');
    // An agent that already advertises the operation still registers.
    expect(await game.wire.hello()).toEqual({ status: 'registered' });
    await open(page, subject, game);
    await expect(page.getByRole('heading', { name: copy[lang].title, exact: true })).toHaveCount(0);
    await page.goto(`/${lang}/account/sudo`);
    const _csrf = await page.locator('main form [name=_csrf]').inputValue();
    const response = await page.request.post(`${subject.path}?operation=${operation}`, {
      form: { _csrf, schedule_operation_id: uuid7(), case_ref: 'case-17' },
      maxRedirects: 0, headers: { origin: settings.origin },
    });
    expect(response.status()).toBe(404);
    expect(await game.wire.poll()).toEqual([]);
  } finally {
    game.wire.close();
  }
});
