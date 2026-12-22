import { expect, testWithIsolatedSource as test } from '../fixtures.mjs';
import { seedPasswordRange } from '../helpers.mjs';
import { messages } from '../public-depth-helpers.mjs';
import { heading, openPage, quality, ui } from './checks.mjs';

// The public-flow projection specs verify the absence of qualified Game data.
const coldProjections = new Set([
  '/atlas', '/atlas/delivery', '/deaths', '/guilds', '/houses', '/online',
  '/rankings/experience', '/stats/guilds', '/stats/rankings/yesterday',
  '/wiki', '/wiki/creatures', '/wiki/places',
]);

test('every local public header and footer destination renders without serious axe violations', async ({ page }, info) => {
  test.setTimeout(180_000);
  const lang = info.project.metadata.locale;
  await seedPasswordRange('signup');
  await openPage(page, lang, `/${lang}/`);
  const links = await page.locator('#portal-header a[href], footer a[href]').evaluateAll((anchors, lang) => {
    const localized = `/${lang}/`;
    return [...new Set(anchors
      .filter(anchor => anchor.origin === location.origin && anchor.pathname.startsWith(localized))
      .map(anchor => anchor.pathname + anchor.search))];
  }, lang);
  expect(links).toEqual(expect.arrayContaining([`/${lang}/start`, `/${lang}/legal/terms`, `/${lang}/status`]));

  const league = `/${lang}/league`;
  expect(links).toContain(league);
  await expect.poll(async () => (await page.request.get(league)).status(), {
    message: 'League has received its initial publication',
    timeout: 45_000,
  }).toBe(200);

  for (const path of links) {
    await test.step(path, async () => {
      const suffix = new URL(path, page.url()).pathname.slice(lang.length + 1);
      await openPage(page, lang, path, coldProjections.has(suffix) ? 503 : 200);
      await expect.soft(page.getByRole('heading', { level: 1 }), path).toHaveText(/\S+/);
    });
  }
});

test('getting started links to an accessible localized sign-in form', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const words = ui(lang);
  const login = `/${lang}/login`;
  await openPage(page, lang, `/${lang}/start`);
  const install = page.locator('main section').filter({
    has: page.getByRole('heading', { name: words['onboarding-install'], exact: true }),
  });
  const link = install.locator(`a[href="${login}"]`);
  await expect(link).toHaveAccessibleName(words['shell-login']);
  await link.click();
  await expect(page).toHaveURL(login);
  await heading(page, words['shell-login']);
  const mfa = messages('templates/account/mfa', lang);
  const form = page.getByRole('main').locator('form');
  await expect(form.getByLabel(words['register-email'], { exact: true })).toHaveAttribute('type', 'email');
  await expect(form.getByLabel(mfa['mfa-password'], { exact: true })).toHaveAttribute('type', 'password');
  await expect(form.getByRole('button', { name: words['shell-login'], exact: true })).toBeEnabled();
  await quality(page, lang);
});

test('each linked FAQ article and the password recovery destination pass axe', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const faq = `/${lang}/faq`;
  const words = messages('templates/pages', lang);
  await openPage(page, lang, faq);
  await heading(page, words['faq-title']);
  const entries = await page.locator(`main a[href^="${faq}/"]`).evaluateAll(links =>
    links.map(link => ({ title: link.textContent.trim(), path: link.pathname })),
  );
  expect(entries.map(({ path }) => path)).toEqual(expect.arrayContaining([
    `${faq}/account-access`, `${faq}/client-download`, `${faq}/ticket-replies`,
  ]));
  for (const { title, path } of entries) {
    await openPage(page, lang, path);
    await heading(page, title);
    await expect(page.locator('main article')).toContainText(/\S+/);
    await expect(page.getByRole('main').getByRole('link', { name: words['faq-back'], exact: true }))
      .toHaveAttribute('href', faq);
  }

  await openPage(page, lang, `${faq}/account-access`);
  const reset = `/${lang}/forgot-password`;
  await page.locator(`main a[href="${reset}"]`).click();
  await expect(page).toHaveURL(reset);
  const resetWords = messages('templates/account/reset', lang);
  await heading(page, resetWords['reset-title']);
  await expect(page.getByRole('main').getByLabel(resetWords['reset-email'], { exact: true })).toBeVisible();
  await quality(page, lang);
});
