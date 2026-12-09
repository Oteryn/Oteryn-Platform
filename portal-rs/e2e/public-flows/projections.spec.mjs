import { expect, testWithIsolatedSource as test } from '../fixtures.mjs';
import { messages, missingId, seedWorld } from '../public-depth-helpers.mjs';
import { heading, openPage, quality, ui } from './checks.mjs';

const entityKinds = ['items', 'creatures', 'npcs', 'spells', 'quests', 'loot', 'achievements', 'areas'];
const rankingKinds = ['level', 'experience', 'magic', 'fist', 'club', 'sword', 'axe', 'distance', 'shielding', 'fishing'];
const growthKinds = ['yesterday', 'week', 'month', 'record', 'oldest', 'anniversaries', 'name-changes', 'transfers', 'sold'];
const unsupportedGrowthKinds = new Set(['oldest', 'anniversaries', 'sold']);
const characterTabs = ['history', 'experience', 'rankings', 'deaths', 'progress', 'online'];

async function unavailable(page, lang, path, detail, empty = 'main tbody tr') {
  await openPage(page, lang, path, 503);
  expect(detail, 'expected unavailable text must be defined').toBeTruthy();
  await expect.soft(page.getByRole('main'), path).toContainText(detail);
  await expect.soft(page.locator(empty), path).toHaveCount(0);
}

for (const route of ['', '/search?q=health+potion', '/places',
  ...entityKinds.flatMap(kind => [`/${kind}`, `/${kind}/absent-e2e`])]) {
  const suffix = `/wiki${route}`;
  test(`${suffix} gives a localized catalogue refusal without data`, async ({ page }, info) => {
    const lang = info.project.metadata.locale;
    const text = route === '/places'
      ? messages('crates/wiki/src/places', lang).unavailable
      : messages('crates/wiki/src/entities', lang).unavailable;
    await unavailable(page, lang, `/${lang}${suffix}`, text);
  });
}

test('wiki loot calculator divides a real input and keeps the result visible', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const text = messages('templates/wiki/calculators', lang);
  await openPage(page, lang, `/${lang}/wiki/calculators`);
  await heading(page, text.title);
  const loot = page.locator('form:has(input[value=loot])');
  await loot.locator('[name=total]').fill('101');
  await loot.locator('[name=members]').fill('4');
  await loot.getByRole('button', { name: text.calculate, exact: true }).click();
  await expect(page.locator('output')).toHaveText('25; 1');
  await expect(page.getByRole('main')).toContainText(text['loot-result']);
  await quality(page, lang);
});

for (const [suffix, directory, key] of [
  ['/atlas', 'templates/atlas', 'unavailable'],
  ['/atlas/7/100/101', 'templates/atlas', 'unavailable'],
  ['/atlas/delivery?tab=creatures', 'crates/atlas/src/delivery', 'unavailable'],
]) {
  test(`${suffix} reports unavailable map data`, async ({ page }, info) => {
    const lang = info.project.metadata.locale;
    await unavailable(page, lang, `/${lang}${suffix}`, messages(directory, lang)[key],
      'main :is(img, canvas, tbody tr)');
  });
}

for (const [suffix, directory, key] of [
  ...rankingKinds.map(kind => [`/rankings/${kind}`, 'crates/ui/i18n', 'rankings-unavailable']),
  ...growthKinds.map(kind => [
    `/stats/rankings/${kind}`, 'templates/stats/rankings',
    unsupportedGrowthKinds.has(kind) ? 'unsupported' : 'unavailable',
  ]),
  ...characterTabs.map(tab => [`/stats/characters/${missingId}/${tab}`, 'templates/stats/character', 'unavailable']),
  ['/stats/guilds', 'templates/stats/guilds', 'guild-unavailable'],
  ['/deaths', 'crates/community/src/deaths', 'unavailable'],
  ['/online', 'crates/ui/i18n', 'online-unavailable'],
  ['/guilds', 'templates/guilds', 'unavailable'],
  ['/houses', 'templates/houses', 'unavailable'],
]) {
  test(`${suffix} reports unavailable projections without result rows`, async ({ page }, info) => {
    const lang = info.project.metadata.locale;
    await unavailable(page, lang, `/${lang}${suffix}`, messages(directory, lang)[key]);
  });
}

test('world statistics picker submits a real world and reports unavailable observations', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const words = messages('templates/stats/world', lang);
  const world = await seedWorld();
  await openPage(page, lang, `/${lang}/stats/world`);
  await heading(page, words['world-title']);
  const form = page.getByRole('main').locator('form');
  await form.locator('select[name=world]').selectOption({ label: world.name });
  await form.locator('[name=start]').fill('2026-10-01');
  await form.locator('[name=end]').fill('2026-10-02');
  const [response] = await Promise.all([
    page.waitForResponse(reply => reply.request().isNavigationRequest()
      && new URL(reply.url()).searchParams.get('world') === world.id),
    form.getByRole('button', { name: words['world-show'], exact: true }).click(),
  ]);
  expect(response.status()).toBe(503);
  expect(response.headers()['cache-control']).toContain('no-store');
  await heading(page, words['world-title']);
  await expect(page.getByRole('main')).toContainText(words['world-unavailable']);
  await expect(page.getByRole('main').getByRole('table')).toHaveCount(0);
  await quality(page, lang);
});

test('character comparison exposes localized controls and refuses to show missing observations', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const words = messages('templates/stats/character', lang);
  const path = `/${lang}/stats/compare`;
  await openPage(page, lang, path);
  await heading(page, words['compare-title']);
  const form = page.getByRole('main').locator('form');
  await expect(form.locator('[name=first]')).toBeVisible();
  await expect(form.locator('[name=second]')).toBeVisible();
  await expect(form.locator('[name=metric]')).toHaveValue('level');
  const secondId = missingId.slice(0, -1) + 'e';
  await unavailable(page, lang,
    `${path}?ids=${missingId},${secondId}&metric=level&start=2026-10-01&end=2026-10-02`,
    words.unavailable, 'main :is(figure, table)');
});

test('cold rankings retain their category across the locale switch', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const other = lang === 'pl' ? 'en' : 'pl';
  const path = '/rankings/magic';
  await unavailable(page, lang, `/${lang}${path}`, ui(lang)['rankings-unavailable'], 'main table');
  await page.locator(`footer a[hreflang="${other}"]`).click();
  await expect(page).toHaveURL(`/${other}${path}`);
  await expect(page.getByRole('main')).toContainText(ui(other)['rankings-unavailable']);
  await expect(page.getByRole('main').getByRole('table')).toHaveCount(0);
  await quality(page, other);
});

test('public bestiary explains the sign-in requirement before showing private progress', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const words = messages('crates/atlas/src/bestiary', lang);
  await openPage(page, lang, `/${lang}/atlas/bestiary`);
  await heading(page, words.title);
  await expect(page.getByRole('main')).toContainText(words['sign-in-message']);
  await expect(page.getByRole('main').getByRole('link', { name: words['sign-in'], exact: true }))
    .toHaveAttribute('href', `/${lang}/login`);
  await expect(page.getByRole('main').locator('table, canvas')).toHaveCount(0);
});
