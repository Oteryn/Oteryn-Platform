import { test, expect } from '../fixtures.mjs';
import { uuid7 } from '../game-sim-helpers.mjs';
import { seededStaff } from '../staff-rbac-helpers.mjs';

async function submitFilter(page, path, fields, status) {
  const form = page.locator('main form[method=get]');
  for (const [name, value] of Object.entries(fields)) {
    await form.locator(`[name=${name}]`).fill(value);
  }
  const [response] = await Promise.all([
    page.waitForResponse(response => response.request().isNavigationRequest()
      && response.request().method() === 'GET' && new URL(response.url()).pathname === path),
    form.getByRole('button').click(),
  ]);
  expect(response.status(), path).toBe(status);
  const params = new URL(response.url()).searchParams;
  for (const [name, value] of Object.entries(fields)) {
    expect(params.get(name), name).toBe(value);
  }
}

test('game support submits console agent and target selectors without a connected agent', async ({page}, info) => {
  const lang = info.project.metadata.locale;
  const unavailable = lang === 'pl' ? 'Niedostępne' : 'Unavailable';
  await seededStaff(page, lang, 'game_support');
  const agent = uuid7();

  for (const [section, target] of [
    ['dashboard', ''], ['database', ''], ['worlds', uuid7()], ['nodes', uuid7()],
  ]) {
    await test.step(section, async () => {
      const path = `/console/${section}`;
      expect((await page.goto(`${path}?lang=${lang}`)).status()).toBe(200);
      await submitFilter(page, path, {agent, target}, 200);
      await expect(page.locator('main input[name=agent]')).toHaveValue(agent);
      await expect(page.locator('main input[name=target]')).toHaveValue(target);
      await expect(page.locator('main section .op-badge').first()).toHaveText(`R0 · ${unavailable}`);
      await expect(page.locator('main form[method=post]')).toHaveCount(0);
      const invalid = new URL(page.url());
      invalid.searchParams.set('agent', 'invalid/id');
      expect((await page.request.get(invalid.href)).status()).toBe(400);
    });
  }
});

test('game support submits the player dossier lookup without a connected agent', async ({page}, info) => {
  const lang = info.project.metadata.locale;
  const unavailable = lang === 'pl' ? 'Niedostępne' : 'Unavailable';
  await seededStaff(page, lang, 'game_support');

  const path = '/admin/console/players';
  expect((await page.goto(`${path}?lang=${lang}`)).status()).toBe(200);
  await submitFilter(page, path, {character: uuid7()}, 200);
  const rows = page.locator('main section ul > li');
  await expect(rows).toHaveText([unavailable, unavailable, unavailable]);
  await submitFilter(page, path, {character: 'invalid/id'}, 400);
});

test('platform admin submits the economy filter and an invalid world', async ({page}, info) => {
  const lang = info.project.metadata.locale;
  await seededStaff(page, lang, 'platform_admin');
  const path = '/admin/analytics/economy';
  expect((await page.goto(path)).status()).toBe(200);

  const end = new Date();
  end.setUTCHours(0, 0, 0, 0);
  end.setUTCDate(end.getUTCDate() - 2);
  const start = new Date(end);
  start.setUTCDate(start.getUTCDate() - 1);
  const fields = {world: uuid7(), from: start.toISOString().slice(0, 16), to: end.toISOString().slice(0, 16)};
  await submitFilter(page, path, fields, 200);
  for (const [name, value] of Object.entries(fields)) {
    await expect(page.locator(`main form [name=${name}]`)).toHaveValue(value);
  }
  await expect(page.locator('main [data-state=unavailable]:visible').first()).toBeVisible();
  await submitFilter(page, path, {world: 'invalid-world'}, 400);
});
