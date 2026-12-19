import { expect, test } from '../fixtures.mjs';
import { seedEntity } from '../security/auth-fixtures.mjs';
import { gamePost } from '../game-sim-helpers.mjs';
import { sourceTime } from '../outbox-helpers.mjs';
import { query } from '../staff-rbac-helpers.mjs';
import { expectRedirect, parallelSubmit, reloadGet, replay, signIn, snapshot, submitForm } from './forms.mjs';

const copy = {
  en: {
    heading: 'Character profile settings',
    conflict: 'These settings changed since you opened the form. Review the current values and try again.',
  },
  pl: {
    heading: 'Ustawienia profilu postaci',
    conflict: 'Te ustawienia zmieniły się od otwarcia formularza. Sprawdź bieżące wartości i spróbuj ponownie.',
  },
};

async function publishPortfolio(account, character, world, name, epoch) {
  const route = '/internal/v1/game-auth/native-account-characters';
  const head = { contract_version: 1, source_authority: process.env.OTERYN_LCFA_SOURCE_AUTHORITY };
  const observed = sourceTime();
  expect((await gamePost(route, {
    ...head, operation: 'PublishAccountCharactersV1', account_id: account,
    projection_epoch: epoch, projection_revision: '1', source_observed_at: observed,
    characters: [{ character_id: character, world_id: world, name, availability: 'AVAILABLE' }],
  }, 'closure-portfolio')).status).toBe(200);
  expect((await gamePost(`${route}/watermark`, {
    ...head, operation: 'PublishProjectionWatermarkV1', projection_epoch: epoch,
    complete_through: observed, observed_at: observed,
  }, 'closure-portfolio')).status).toBe(200);
}

test('profile rejects parallel replay and a competing tab at the same privacy revision', async ({ page, context }, info) => {
  const lang = info.project.metadata.locale;
  const owner = await signIn(page, lang);
  const [{ character, world, epoch }] = await query(
    `SELECT uuidv7() AS character, uuidv7() AS world,
            (COALESCE(highest_epoch::numeric, 0) + 1)::text AS epoch FROM account_character_feed WHERE id=1`,
  );
  await seedEntity('world', { worldId: world, name: `Profile world ${world.slice(-12)}` });
  const name = lang === 'pl' ? 'Olek Vale' : 'Aldric Vale';
  await publishPortfolio(owner.id, character, world, name, epoch);
  const portfolio = await query(
    'SELECT name FROM account_characters WHERE account_id=$1 AND character_id=$2',
    [owner.id, character],
  );
  expect(portfolio).toEqual([{ name }]);
  const path = `/${lang}/account/characters/${encodeURIComponent(name)}/profile`;
  const button = tab => tab.locator('main form button[type=submit]');
  const firstComment = lang === 'pl' ? 'Pierwszy komentarz' : 'First saved comment';
  const second = await context.newPage();
  const [{ privacy_revision: revision }] = await query('SELECT privacy_revision FROM accounts WHERE id=$1', [owner.id]);
  let baseline;
  for (const [tab, comment] of [[page, firstComment], [second, 'Concurrent edit']]) {
    expect((await tab.goto(path)).status()).toBe(200);
    await expect(tab.locator('html')).toHaveAttribute('lang', lang);
    await expect(tab.getByRole('heading', { level: 1 })).toHaveText(copy[lang].heading);
    const field = tab.locator('main [name=baseline]');
    await expect(field).toHaveValue(/^[0-9a-f]{64}$/);
    baseline ??= await field.inputValue();
    await expect(field).toHaveValue(baseline);
    await tab.locator('main [name=comment]').fill(comment);
  }

  const original = await snapshot(button(page));
  const [accepted, refused] = (await parallelSubmit(page, button(page), original))
    .sort((a, b) => a.status() - b.status());
  expectRedirect(accepted, 303, path);
  expect(refused.status()).toBe(409);
  expect(await refused.text()).toContain(copy[lang].conflict);
  const stale = await snapshot(button(second));
  expect((await submitForm(second, button(second), stale.url)).status()).toBe(409);
  await expect(second.locator('main [role=alert]')).toHaveText(copy[lang].conflict);
  const unversioned = { ...stale, fields: stale.fields.filter(([key]) => key !== 'baseline') };
  const oldForm = await replay(page, unversioned);
  expect(oldForm.status()).toBe(409);
  expect(await oldForm.text()).toContain(copy[lang].conflict);
  const malformed = { ...unversioned, fields: [...unversioned.fields, ['baseline', 'invalid']] };
  expect((await replay(page, malformed)).status()).toBe(422);

  expect((await page.goto(path)).status()).toBe(200);
  await reloadGet(page);
  await expect(page.getByRole('heading', { level: 1 })).toHaveText(copy[lang].heading);
  await expect(page.locator('main [name=comment]')).toHaveValue(firstComment);
  expect(await query(
    'SELECT character_id, comment FROM character_profiles WHERE account_id=$1',
    [owner.id],
  )).toEqual([{ character_id: character, comment: firstComment }]);
  expect(await query('SELECT privacy_revision FROM accounts WHERE id=$1', [owner.id])).toEqual([
    { privacy_revision: String(BigInt(revision) + 1n) },
  ]);
  expect(await query('SELECT event_type FROM character_profile_events WHERE account_id=$1', [owner.id])).toEqual([
    { event_type: 'character.profile_preferences_updated' },
  ]);
});
