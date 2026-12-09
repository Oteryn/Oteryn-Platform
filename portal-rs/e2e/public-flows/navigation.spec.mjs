import { expect, testWithIsolatedSource as test } from '../fixtures.mjs';
import { messages } from '../public-depth-helpers.mjs';
import { heading, openPage, quality, refusal, ui } from './checks.mjs';

test('home keyboard navigation reaches content and the localized news archive', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const phone = info.project.use.viewport.width === 390;
  await openPage(page, lang, `/${lang}/`);
  await heading(page, ui(lang)['home-link']);
  await expect(page.locator('.hero-news').getByRole('heading', { level: 2 })).toHaveText(ui(lang)['shell-news']);

  const skip = page.locator('a[href="#main"]').first();
  await page.keyboard.press('Tab');
  await expect(skip).toBeFocused();
  await page.keyboard.press('Enter');
  await expect(page.locator('#main')).toBeFocused();

  const menu = page.locator('#portal-menu-toggle');
  if (phone) {
    await expect(menu).toHaveAttribute('aria-expanded', 'false');
    await menu.focus();
    await page.keyboard.press('Enter');
    await expect(menu).toHaveAttribute('aria-expanded', 'true');
  }
  const world = page.locator('#portal-world-button');
  const panel = page.locator('#portal-world-panel');
  await world.focus();
  await page.keyboard.press('ArrowDown');
  await expect(world).toHaveAttribute('aria-expanded', 'true');
  await expect(panel.getByRole('link').first()).toBeFocused();
  await quality(page, lang);
  await page.keyboard.press('Escape');
  await expect(panel).toBeHidden();
  await expect(world).toBeFocused();

  await page.locator('.hero-news-all').click();
  await expect(page).toHaveURL(`/${lang}/news`);
  await heading(page, messages('templates/content', lang).news);
  await quality(page, lang);
});

test('the world registry opens the wiki through the public menu', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  await openPage(page, lang, `/${lang}/worlds`);
  await heading(page, ui(lang)['worlds-title']);
  await expect(page.locator('main article').filter({ hasText: 'Local Bazaar World' })).toBeVisible();
  const menu = page.locator('details.om-fallback-menu > summary');
  if (info.project.use.viewport.width === 390) await menu.click();
  const nav = page.locator('#portal-navigation');
  await expect(nav).toBeVisible();
  await nav.locator('details:has(a[href$="/wiki"]) > summary').click();
  const wiki = nav.locator(`a[href="/${lang}/wiki"]`);
  await expect(wiki).toBeVisible();
  const [response] = await Promise.all([
    page.waitForResponse(reply => reply.request().isNavigationRequest()
      && new URL(reply.url()).pathname === `/${lang}/wiki`),
    wiki.click(),
  ]);
  expect(response.status()).toBe(503);
  await expect(page).toHaveURL(`/${lang}/wiki`);
  await heading(page, messages('crates/wiki/src/entities', lang).unavailable);
  await quality(page, lang);
});

test('404 preserves the missing route when switching language and links back home', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const other = lang === 'pl' ? 'en' : 'pl';
  const missing = '/e2e-missing-public-page';
  await openPage(page, lang, `/${lang}${missing}`, 404);
  await refusal(page, lang, 404);

  const [response] = await Promise.all([
    page.waitForResponse(reply => reply.request().isNavigationRequest()
      && new URL(reply.url()).pathname === `/${other}${missing}`),
    page.locator(`footer a[hreflang="${other}"]`).click(),
  ]);
  expect(response.status()).toBe(404);
  await expect(page).toHaveURL(`/${other}${missing}`);
  await refusal(page, other, 404);
  await quality(page, other);
  await page.getByRole('main').getByRole('link', { name: ui(other)['shell-back'], exact: true }).click();
  await expect(page).toHaveURL(`/${other}/`);
  await heading(page, ui(other)['home-link']);
});

test('service status shows the portal component and localized incident state', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const words = messages('templates/status', lang);
  await openPage(page, lang, `/${lang}/status`);
  await heading(page, words.title);
  await expect(page.locator('main [data-component=portal] .status-state')).toHaveText(/\S+/);
  await expect(page.locator('main #active-incidents')).toContainText(words['empty-active']);
  await expect(page.locator('main a[href$="/status/incidents.atom"]')).toHaveText(words['feed-link']);
});

test('portal search preserves the query and shows a localized empty result', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const words = messages('crates/web/src/search', lang);
  await openPage(page, lang, `/${lang}/search`);
  await heading(page, words.title);
  const form = page.getByRole('main').locator('form');
  const input = form.getByRole('textbox', { name: words.query, exact: true });
  await input.fill('absent e2e search marker');
  await form.getByRole('combobox').selectOption('news');
  const [response] = await Promise.all([
    page.waitForResponse(reply => reply.request().isNavigationRequest()
      && new URL(reply.url()).searchParams.get('q') === 'absent e2e search marker'),
    form.getByRole('button', { name: words.search, exact: true }).click(),
  ]);
  expect(response.headers()['cache-control']).toContain('no-store');
  await expect(input).toHaveValue('absent e2e search marker');
  await expect(page.getByRole('main')).toContainText(words.empty);
  await expect(page.getByRole('article')).toHaveCount(0);
  await quality(page, lang);
});
