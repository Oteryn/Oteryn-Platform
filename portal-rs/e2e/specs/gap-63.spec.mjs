import { test, expect } from '../fixtures.mjs';
import { csrfRejected, pool } from '../helpers.mjs';
import { messages } from '../public-depth-helpers.mjs';
import { seasonPassFixture, uuid7 } from '../staff-commerce-helpers.mjs';
import { seededAccount, seededLogin, seededStaff } from '../staff-rbac-helpers.mjs';

async function historicalPuzzle(db) {
  // Reuse a historical fixture across projects. Published puzzles are immutable
  // and the repository runner drops the disposable database when it exits.
  const day = "(statement_timestamp() AT TIME ZONE 'UTC')::date - 2";
  const { rows: [existing] } = await db.query(`SELECT id FROM puzzles_daily WHERE day=${day} AND kind='quiz'`);
  if (existing) return existing.id;

  const version = uuid7();
  const id = uuid7();
  const definition = {
    kind: 'quiz',
    world_version: version,
    question: { en: 'Which animal has a bushy tail?', pl: 'Które zwierzę ma puszysty ogon?' },
    choices: [
      { label: { en: 'Fox', pl: 'Lis' }, source: { kind: 'creature', key: 'fox' } },
      { label: { en: 'Frog', pl: 'Żaba' }, source: { kind: 'creature', key: 'frog' } },
    ],
    correct_choice: 0,
  };
  await db.query("INSERT INTO world_versions(id,source_commit,status) VALUES($1,$2,'ready')",
    [version, '63'.repeat(20)]);
  await db.query(`INSERT INTO puzzles_daily(id,day,kind,world_version,definition)
    VALUES($1,${day},'quiz',$2,$3)`, [id, version, definition]);
  return id;
}

test('season pass imports solved Portal puzzles once and reports Game availability', async ({ page, browser }, info) => {
  const lang = info.project.metadata.locale;
  const viewport = info.project.use.viewport;
  const origin = new URL(info.project.use.baseURL).origin;
  const pass = `/${lang}/pass`;
  const operatorPath = `/${lang}/admin/pass/operator`;
  const labels = messages('templates/pass', lang);
  const season = uuid7();
  const challenge = uuid7();
  const journal = uuid7();
  const reward = uuid7();
  const futureSeason = uuid7();
  const player = await seededAccount(lang);
  const answer = uuid7();
  const db = pool();
  const staffContext = await browser.newContext({ baseURL: origin, ignoreHTTPSErrors: true, locale: lang, viewport });
  const editorContext = await browser.newContext({ baseURL: origin, ignoreHTTPSErrors: true, locale: lang, viewport });
  try {
    await seasonPassFixture(db, async client => {
      await client.query(`INSERT INTO pass_seasons(id,starts_at,ends_at,price)
        VALUES($1,statement_timestamp()-interval '3 days',statement_timestamp()+interval '39 days',50)`, [season]);
      await client.query(`INSERT INTO pass_challenges(id,season_id,source,metric,target,xp)
        VALUES($1,$2,'portal','daily_puzzles.solved',1,5),($3,$2,'journal','bestiary.complete',7,2)`,
      [challenge, season, journal]);
      await client.query(`INSERT INTO pass_rewards(id,season_id,track,xp,grant_key,grant_revision)
        VALUES($1,$2,'free',5,'season.frame','1')`, [reward, season]);
    });

    await seededLogin(page, lang, player);
    await page.goto(`/${lang}/news`);
    if (viewport.width <= 960) await page.locator('details.om-fallback-menu > summary').click();
    const link = page.locator(`#portal-navigation a[href="${pass}"]`);
    await link.locator('xpath=ancestor::details[contains(@class,"om-section")]').locator('summary').click();
    await link.click();
    await expect(page).toHaveURL(origin + pass);
    await expect(page.locator('#season-points')).toHaveText('0');
    const gameChallenge = page.locator('article').filter({ hasText: labels.journal });
    await expect(gameChallenge).toContainText(labels['data-unavailable']);
    await expect(gameChallenge).not.toContainText('0 / 7');
    const rewardCard = page.locator('article').filter({ hasText: 'season.frame' });
    await expect(rewardCard).toContainText(labels['points-required']);
    expect((await page.request.get(`${pass}/operator`)).status()).toBe(404);
    expect((await page.request.get(operatorPath)).status()).toBe(403);

    const progress = `${pass}/${season}/progress`;
    const form = page.locator(`form[action="${progress}"]`);
    const csrf = await form.locator('[name=_csrf]').inputValue();
    const post = (path, fields) => page.request.post(path, {
      form: { _csrf: csrf, ...fields }, headers: { origin }, maxRedirects: 0,
    });
    await csrfRejected(page, progress, { challenge });
    expect((await post(progress, { challenge: 'invalid' })).status()).toBe(422);
    expect((await post(progress, { challenge, xp: '99' })).status()).toBe(422);
    expect((await post(progress, { challenge: journal })).status()).toBe(403);
    expect((await post(`${pass}/${uuid7()}/progress`, { challenge })).status()).toBe(403);

    const puzzle = await historicalPuzzle(db);
    await db.query(`INSERT INTO puzzles_answers(id,account_id,puzzle_id,choice,correct,created_at)
      VALUES($1,$2,$3,0,true,statement_timestamp()-interval '2 days')`, [answer, player.id, puzzle]);
    await form.getByRole('button', { name: labels['sync-puzzles'] }).click();
    await expect(page.locator('#season-points')).toHaveText('5');
    await expect(page.locator('main')).toContainText(labels['challenge-complete']);
    await expect(rewardCard).toContainText(labels['reward-earned']);
    // Only Premium rewards outlive the season.
    await expect(rewardCard).not.toContainText(labels['reward-kept']);
    await expect(rewardCard).toContainText(`${labels['game-delivery']}: ${labels['data-unavailable']}`);
    await expect(rewardCard.locator('form')).toHaveCount(0);
    expect((await post(progress, { challenge })).status()).toBe(303);
    expect((await post(`${pass}/${season}/claim`, { reward, operation: uuid7() })).status()).toBe(409);
    expect((await db.query("SELECT event_id,amount FROM pass_events WHERE season_id=$1", [season])).rows)
      .toEqual([{ event_id: answer, amount: '1' }]);
    expect((await db.query("SELECT 1 FROM pass_claims WHERE season_id=$1", [season])).rowCount).toBe(0);

    const staff = await staffContext.newPage();
    await seededStaff(staff, lang, 'platform_admin');
    await staff.goto(pass);
    await expect(staff.locator(`a[href="${operatorPath}"]`)).toHaveCount(0);
    await staff.goto(`/admin?lang=${lang}`);
    await staff.locator(`main a[href="${operatorPath}"]`).click();
    await expect(staff).toHaveURL(origin + operatorPath);
    await expect(staff.locator('main')).toContainText(season);
    await expect(staff.locator('main')).toContainText(labels['data-unavailable']);
    const publish = staff.locator(`form[action="${operatorPath}"]`);
    const staffCsrf = await publish.locator('[name=_csrf]').inputValue();
    const day = 24 * 60 * 60 * 1000;
    const today = Date.now();
    const definition = {
      id: futureSeason,
      starts_at: new Date(today + 45 * day).toISOString(),
      ends_at: new Date(today + 87 * day).toISOString(),
      price: 50,
      challenges: [{ id: uuid7(), source: 'portal', metric: 'daily_puzzles.solved', target: 1, xp: 5 }],
    };
    const send = fields => staff.request.post(operatorPath, {
      form: { _csrf: staffCsrf, ...fields }, headers: { origin }, maxRedirects: 0,
    });
    // A cosmetic reward has no delivery yet, so its season cannot be published.
    const cosmetic = await send({ definition: JSON.stringify({
      ...definition, rewards: [{ id: uuid7(), paid: false, xp: 5, grant_key: 'season.frame', grant_revision: '1' }],
    }) });
    expect(cosmetic.status()).toBe(409);
    expect(await cosmetic.text()).toContain(labels['rewards-unavailable']);
    const editor = { definition: JSON.stringify(definition), action: 'add-reward' };
    const premium = { reward_kind: 'PREMIUM_TIME', reward_track: 'free', reward_points: '5', reward_days: '7' };
    for (const [fields, status] of [
      [{ reward_kind: 'COSMETIC' }, 422],
      [{ reward_kind: 'COINS' }, 422],
      [{ reward_track: 'vip' }, 422],
      [{ reward_points: '6' }, 422],
      [{ reward_days: '0' }, 422],
      [{ reward_days: '31' }, 422],
    ]) {
      expect((await send({ ...editor, ...premium, ...fields })).status(), JSON.stringify(fields)).toBe(status);
    }
    await csrfRejected(staff, operatorPath, { definition: JSON.stringify(definition) });
    await publish.locator('[name=definition]').fill(JSON.stringify(definition));
    await publish.locator('[name=reward_kind]').selectOption(premium.reward_kind);
    await publish.locator('[name=reward_track]').selectOption('paid');
    await publish.locator('[name=reward_points]').fill(premium.reward_points);
    await publish.locator('[name=reward_days]').fill(premium.reward_days);
    // A reward left in the editor stops publication, so it cannot be forgotten.
    await publish.getByRole('button', { name: labels['publish-season'], exact: true }).click();
    await expect(staff.locator('main [role=alert]')).toHaveText(labels['reward-pending']);
    const kept = async points => {
      await expect(publish.locator('[name=definition]')).toHaveValue(JSON.stringify(definition));
      await expect(publish.locator('[name=reward_kind]')).toHaveValue(premium.reward_kind);
      await expect(publish.locator('[name=reward_track]')).toHaveValue('paid');
      await expect(publish.locator('[name=reward_points]')).toHaveValue(points);
      await expect(publish.locator('[name=reward_days]')).toHaveValue(premium.reward_days);
    };
    await kept(premium.reward_points);
    // The season has only 5 points to earn, so a reward at 6 is refused.
    await publish.locator('[name=reward_points]').fill('6');
    await publish.getByRole('button', { name: labels['add-reward'], exact: true }).click();
    await expect(staff.locator('main [role=alert]')).toHaveText(labels['reward-invalid']);
    await kept('6');
    await publish.locator('[name=reward_points]').fill(premium.reward_points);
    await publish.getByRole('button', { name: labels['add-reward'], exact: true }).click();
    await expect(staff.locator('main [role=alert]')).toHaveText(labels['reward-added']);
    const complete = await publish.locator('[name=definition]').inputValue();
    await expect(publish.locator('[name=reward_points]')).toHaveValue('');
    await expect(publish.locator('[name=reward_days]')).toHaveValue('');
    expect(JSON.parse(complete).rewards).toEqual([
      { id: expect.any(String), paid: true, xp: 5, kind: 'PREMIUM_TIME', premium_days: 7 },
    ]);
    expect((await db.query('SELECT 1 FROM pass_seasons WHERE id=$1', [futureSeason])).rowCount).toBe(0);
    await publish.getByRole('button', { name: labels['publish-season'], exact: true }).click();
    await expect(staff.locator('main')).toContainText(futureSeason);
    await expect(staff.locator('main')).toContainText(labels['season-scheduled']);
    const replay = await staff.request.post(operatorPath, {
      form: { _csrf: staffCsrf, definition: complete },
      headers: { origin },
      maxRedirects: 0,
    });
    expect(replay.status()).toBe(409);
    // The refusal is the editor with the whole draft.
    const refusal = await replay.text();
    expect(refusal).toContain(labels.conflict);
    expect(refusal).toContain('name="reward_kind"');
    // A content editor may publish seasons, but not ones that give Premium.
    const editorPage = await editorContext.newPage();
    await seededStaff(editorPage, lang, 'content_editor');
    await editorPage.goto(operatorPath);
    await expect(editorPage.locator('main')).toContainText(labels['premium-permission']);
    await expect(editorPage.locator('[name=reward_kind]')).toHaveCount(0);
    const later = { ...JSON.parse(complete), id: uuid7() };
    await editorPage.locator('[name=definition]').fill(JSON.stringify(later));
    await editorPage.getByRole('button', { name: labels['publish-season'], exact: true }).click();
    await expect(editorPage.locator('main [role=alert]')).toHaveText(labels['premium-permission']);
    await expect(editorPage.locator('[name=definition]')).toHaveValue(JSON.stringify(later));
    expect((await db.query('SELECT 1 FROM pass_seasons WHERE id=$1', [later.id])).rowCount).toBe(0);
    expect((await db.query('SELECT kind,premium_days,track FROM pass_rewards WHERE season_id=$1', [futureSeason])).rows)
      .toEqual([{ kind: 'PREMIUM_TIME', premium_days: 7, track: 'paid' }]);
    const { rows: [audit] } = await db.query("SELECT after->'granted' AS granted FROM audit_log WHERE action='pass.season.published' AND target=$1", [futureSeason]);
    expect(audit.granted).toEqual([
      { id: expect.any(String), track: 'paid', points: 5, kind: 'PREMIUM_TIME', premium_days: 7 },
    ]);
    for (const screen of [page, staff]) {
      expect(await screen.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(viewport.width);
    }
  } finally {
    await editorContext.close();
    await staffContext.close();
    try {
      const seasons = [[season, futureSeason]];
      await db.query('DELETE FROM pass_progress WHERE season_id=ANY($1::uuid[])', seasons);
      await seasonPassFixture(db, async client => {
        await client.query('DELETE FROM pass_rewards WHERE season_id=ANY($1::uuid[])', seasons);
        await client.query('DELETE FROM pass_challenges WHERE season_id=ANY($1::uuid[])', seasons);
        await client.query('DELETE FROM pass_seasons WHERE id=ANY($1::uuid[])', seasons);
      });
      await db.query('DELETE FROM puzzles_answers WHERE id=$1', [answer]);
    } finally {
      await db.end();
    }
  }
});

test('season pass labels have Polish and English parity', () => {
  const [pl, en] = ['pl', 'en'].map(lang => messages('templates/pass', lang));
  expect(Object.keys(pl).sort()).toEqual(Object.keys(en).sort());
  for (const key of ['sync-puzzles', 'data-unavailable', 'reward-earned', 'operations', 'publish-season',
    'premium-days', 'premium-added', 'rewards-unavailable', 'reward-kept', 'past-rewards', 'add-reward', 'premium-permission']) {
    expect(pl[key]).toBeTruthy();
    expect(en[key]).toBeTruthy();
  }
});
