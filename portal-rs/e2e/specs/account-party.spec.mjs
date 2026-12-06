import {test, expect} from '../fixtures.mjs';
import {csrfRejected, pool, submit} from '../helpers.mjs';
import {post, privatePage, seedPlayer, signIn, strings, switchPlayer} from '../account-helpers.mjs';
import {publisherTest} from '../mutation/matrix-helpers.mjs';

publisherTest('party filters, reports, and owner removal honor post ownership', {tag: '@game-publisher'}, async ({page, game}, info) => {
  test.setTimeout(240_000);
  const {locale: lang} = info.project.metadata;
  const target = `/${lang}/party`;
  const owner = seedPlayer(lang);
  const reporter = seedPlayer(lang);
  const db = pool();
  const name = `Qualification ${owner.id.slice(-12)}`;
  try {
    // Existing Platform-owned listing, with a local read-model character marker.
    const {rows: [fixture]} = await db.query(
      'SELECT uuidv7() AS id, uuidv7() AS character, uuidv7() AS world',
    );
    game.seed('world', {worldId: fixture.world, name: `Party World ${owner.id.slice(-8)}`});
    await game.portfolio({
      accountId: owner.id, characterId: fixture.character, worldId: fixture.world, name,
    });
    await db.query(
      `INSERT INTO pd_party_posts (id,account_id,character_id,character_name,world_id,purpose,
       min_level,max_level,profession,note,starts_at,expires_at)
       VALUES ($1,$2,$3,$4,$5,'hunt',10,100,'knight','Local board fixture',now(),now()+interval '1 hour')`,
      [fixture.id, owner.id, fixture.character, name, fixture.world],
    );
    const report = `${target}/${fixture.id}/report`;
    const remove = `${target}/${fixture.id}/remove`;
    const reportForm = `main form[action="${report}"]`;
    const removeForm = `main form[action="${remove}"]`;
    const main = page.locator('main');
    const listing = main.locator('article').filter({hasText: name});
    const catalog = `crates/community/src/party/party_${lang}.ftl`;

    await privatePage(page, target);
    await expect(listing).toBeVisible();
    await strings(main, catalog, ['title', 'hint', 'unavailable']);
    expect((await post(page, remove, {}, page.locator(removeForm))).status()).toBe(403);

    await signIn(page, lang, reporter);
    await privatePage(page, target);
    const filter = main.locator('form[method=get]');
    await filter.locator('[name=world]').fill(fixture.world);
    await filter.locator('[name=level]').fill('101');
    await filter.locator('[name=profession]').selectOption('knight');
    await filter.getByRole('button').click();
    await strings(main, catalog, ['empty']);
    await expect(listing).toHaveCount(0);

    await filter.locator('[name=world]').fill(fixture.world);
    await filter.locator('[name=level]').fill('50');
    await filter.locator('[name=profession]').selectOption('knight');
    await filter.getByRole('button').click();
    await expect(listing).toContainText('Local board fixture');
    await strings(main, catalog, [
      'world', 'purpose', 'level', 'profession', 'filter', 'create', 'character', 'min', 'max',
      'starts', 'expires', 'note', 'contact', 'reason', 'report', 'remove',
      'hunt', 'boss', 'quest', 'any', 'knight', 'paladin', 'sorcerer', 'druid', 'monk',
    ]);

    expect((await post(page, remove, {}, page.locator(removeForm))).status()).toBe(404);
    expect((await post(page, report, {reason: ' '}, page.locator(reportForm))).status()).toBe(422);
    await submit(page, reportForm, {reason: 'First local report'});
    await expect(page).toHaveURL(target);
    await submit(page, reportForm, {reason: 'Duplicate local report'});
    const reports = await db.query(
      'SELECT account_id, reason, status FROM pd_party_reports WHERE post_id=$1',
      [fixture.id],
    );
    expect(reports.rows).toEqual([{account_id: reporter.id, reason: 'First local report', status: 'open'}]);

    await switchPlayer(page, lang, owner);
    await privatePage(page, target);
    expect((await post(page, report, {reason: 'Self report'}, page.locator(reportForm))).status()).toBe(403);
    await submit(page, removeForm);
    await expect(listing).toHaveCount(0);
    expect((await db.query('SELECT status FROM pd_party_posts WHERE id=$1', [fixture.id])).rows[0].status)
      .toBe('removed');
  } finally {
    await db.end();
  }
});

test('party creation validates form input and refuses an unproven Game character', async ({page}, info) => {
  const {locale: lang} = info.project.metadata;
  const target = `/${lang}/party`;
  const player = seedPlayer(lang);
  await signIn(page, lang, player);
  await privatePage(page, target);
  const main = page.locator('main');
  // community party view: without a qualified Game character the create form is
  // replaced by a status (same gate as journey-player, lane commit 8d1f684f).
  await expect(main.locator('#party-create ~ [role=status]')).toBeVisible();
  await expect(main.locator(`form[method=post][action="${target}"]`)).toHaveCount(0);
  const now = Math.floor(Date.now() / 1000);
  const draft = {
    character: '019a541b-a000-7000-8000-000000000001',
    purpose: 'hunt', profession: 'any', min_level: '1', max_level: '100',
    starts_at: String(now + 300), expires_at: String(now + 3600), note: 'Unproven Game character',
  };
  const csrf = await page.locator('input[name=_csrf]').first().inputValue();
  const send = fields => page.request.post(target, {
    form: {...fields, _csrf: csrf},
    headers: {accept: 'text/html', origin: new URL(page.url()).origin},
    maxRedirects: 0,
  });
  expect((await send({...draft, max_level: '0'})).status()).toBe(422);
  await csrfRejected(page, target, draft);
  const refused = await send(draft);
  expect(refused.status()).toBe(403);
  expect(refused.headers()['cache-control']).toContain('no-store');
  const refusedPage = await refused.text();
  expect(refusedPage).toMatch(new RegExp(`<html\\b[^>]*\\slang="${lang}"`));
  expect(refusedPage).toContain(`<h1>${lang === 'pl' ? 'Brak dostępu' : 'Access denied'}</h1>`);

  const db = pool();
  try {
    expect((await db.query('SELECT id FROM pd_party_posts WHERE account_id=$1', [player.id])).rows).toEqual([]);
  } finally {
    await db.end();
  }
});
