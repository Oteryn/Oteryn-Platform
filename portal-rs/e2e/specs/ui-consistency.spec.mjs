import { readFileSync } from 'node:fs';
import { withFallback } from '../bazaar/fallback.mjs';
import { expect, testWithIsolatedSource as test } from '../fixtures.mjs';
import { seedPasswordRange } from '../helpers.mjs';
import { messages } from '../public-depth-helpers.mjs';

const mainHeading = page => page.getByRole('main').getByRole('heading', { level: 1 });
const mobile = info => info.project.use.viewport.width === 390;
const primaryNav = page => page.locator('#portal-navigation');

async function revealNav(page, info) {
  if (!mobile(info)) return;
  await page.locator('#portal-header').getByText('Menu', { exact: true }).filter({ visible: true }).click();
  await expect(primaryNav(page)).toBeVisible();
}

async function expectTargets(links) {
  expect(await links.count()).toBeGreaterThan(0);
  for (const link of await links.all()) {
    const bounds = await link.boundingBox();
    expect(bounds, await link.textContent()).toBeTruthy();
    expect(bounds.width).toBeGreaterThanOrEqual(44);
    expect(bounds.height).toBeGreaterThanOrEqual(44);
  }
}

test('sign-in, registration and verification use the same terms', { tag: ['@layout', '@i18n'] }, async ({ page }, info) => {
  const { locale: lang } = info.project.metadata;
  const [signIn, createAccount, email] = lang === 'pl'
    ? ['Zaloguj się', 'Utwórz konto', 'Adres e-mail']
    : ['Sign in', 'Create an account', 'Email address'];

  await page.goto('/' + lang + '/');
  await revealNav(page, info);
  await primaryNav(page).getByRole('link', { name: signIn, exact: true }).click();
  await expect(page).toHaveURL(new RegExp(`/${lang}/login$`));
  await expect(mainHeading(page)).toHaveText(signIn);
  await expect(page).toHaveTitle(`${signIn} · Oteryn`);
  await expect(page.getByRole('main').getByLabel(email, { exact: true })).toBeVisible();
  await expect(page.getByRole('main').getByRole('button', { name: signIn, exact: true })).toBeVisible();
  await revealNav(page, info);
  await expect(primaryNav(page).locator('.om-login')).toHaveAttribute('aria-current', 'page');

  await seedPasswordRange('signup');
  await page.getByRole('main').getByRole('link', { name: createAccount, exact: true }).click();
  await expect(mainHeading(page)).toHaveText(createAccount);
  await expect(page.getByLabel(email, { exact: true })).toBeVisible();
  await expect(page.getByRole('main').getByRole('button', { name: createAccount, exact: true })).toBeVisible();
  if (mobile(info)) {
    const consent = page.locator('main label:has(input[type=checkbox])');
    await expect(consent).toHaveCount(2);
    await expectTargets(consent);
    await expectTargets(page.locator('main a[href*="/legal/"]'));
    await consent.first().click();
    await expect(consent.first().getByRole('checkbox')).toBeChecked();
  }

  await page.goto(`/${lang}/verify-email/resend`);
  await expect(page.getByRole('main').getByLabel(email, { exact: true })).toBeVisible();
});

test('home uses the page heading scale and matches its title', { tag: ['@layout', '@i18n'] }, async ({ page }, info) => {
  const { locale: lang } = info.project.metadata;
  const title = messages('crates/ui/i18n', lang)['home-link'];
  await page.goto(`/${lang}/`);
  await expect(mainHeading(page)).toHaveText(title);
  await expect(page).toHaveTitle(`${title} · Oteryn`);
  const fontSize = await mainHeading(page).evaluate(node => parseFloat(getComputedStyle(node).fontSize));
  expect(fontSize).toBeGreaterThanOrEqual(mobile(info) ? 31 : 56);
});

test.describe('home navigation', () => {
  test.use({ hasTouch: true });

  test('switches groups and follows the getting-started link', { tag: ['@layout', '@i18n'] }, async ({ page }, info) => {
    const { locale: lang } = info.project.metadata;
    await page.goto(`/${lang}/`);

    const toggle = page.locator('#portal-menu-toggle');
    const world = page.locator('#portal-world-button');
    const community = page.locator('#portal-community-button');
    const gettingStarted = primaryNav(page).locator(`a[href="/${lang}/start"]`);
    if (mobile(info)) {
      await toggle.tap();
      await world.tap();
      await expect(world).toHaveAttribute('aria-expanded', 'true');
      await community.tap();
      await expect(toggle).toHaveAttribute('aria-expanded', 'true');
      await expect(world).toHaveAttribute('aria-expanded', 'false');
      await expect(community).toHaveAttribute('aria-expanded', 'true');
      await gettingStarted.tap();
    } else {
      await world.click();
      await expect(world).toHaveAttribute('aria-expanded', 'true');
      await community.click();
      await expect(community).toHaveAttribute('aria-expanded', 'true');
      await gettingStarted.click();
    }
    await expect(page).toHaveURL(`/${lang}/start`);
    await expect(page.locator('#jak-zaczac')).toBeVisible();
    await page.locator('a[href="#main"]').first().focus();
    await page.keyboard.press('Enter');
    await expect(page.locator('#main')).toBeFocused();
  });
});

test('shared footer leads to matching page headings and current links', { tag: ['@layout', '@i18n'] }, async ({ page }, info) => {
  const { locale: lang } = info.project.metadata;
  await page.goto(`/${lang}/news`);
  const footer = page.locator('footer.foot');
  await expect(footer.locator(`a[href="/${lang}/news"]`)).toHaveAttribute('aria-current', 'page');
  if (mobile(info)) {
    await expectTargets(footer.locator('a'));
  }

  for (const path of ['today', 'rules', 'server-information', 'legal/terms']) {
    await page.goto(`/${lang}/news`);
    const link = footer.locator(`a[href="/${lang}/${path}"]`);
    const headings = {
      rules: lang === 'pl' ? 'Zasady społeczności' : 'Community rules',
      'server-information': lang === 'pl' ? 'Informacje o serwerach' : 'Server information',
      'legal/terms': lang === 'pl' ? 'Regulamin Oteryn' : 'Terms of Service',
    };
    if (path === 'legal/terms') await expect(link).toHaveText(lang === 'pl' ? 'Regulamin' : 'Terms of service');
    const label = headings[path] ?? (await link.innerText()).trim();
    await link.click();
    await expect(mainHeading(page)).toHaveText(label);
  }

  await footer.locator(`a[href="/${lang}/help"]`).click();
  await expect(footer.locator(`a[href="/${lang}/help"]`)).toHaveAttribute('aria-current', 'page');
  await expect(footer.locator('a[href$="/report-a-bug"]')).not.toHaveAttribute('aria-current', 'page');
  if (mobile(info)) await expectTargets(page.locator('main li > a'));
});

test('standalone public pages carry one Oteryn title suffix', { tag: ['@layout', '@i18n'] }, async ({ page }, info) => {
  const { locale: lang } = info.project.metadata;
  for (const path of ['news', 'events', 'help', 'today', 'legal/terms', 'legal/privacy',
    'legal/cookies', 'rules', 'server-information']) {
    await page.goto(`/${lang}/${path}`);
    expect(await page.title(), path).toMatch(/^.+ · Oteryn$/);
    expect((await page.title()).match(/ · Oteryn/g), path).toHaveLength(1);
  }
});

test('unavailable rankings identify the category and omit live filtering', { tag: ['@layout', '@i18n'] }, async ({ page }, info) => {
  const { locale: lang } = info.project.metadata;
  const t = messages('templates/stats/rankings', lang);
  const response = await page.goto(`/${lang}/stats/rankings/yesterday`);
  expect(response.status()).toBe(503);
  const main = page.getByRole('main');
  await expect(main.getByRole('status')).toHaveText(t.unavailable);
  await expect(main.locator('[aria-current="page"]')).toHaveText(t.yesterday);
  await expect(main.locator('form')).toHaveCount(0);
  await expect(main.locator('nav [aria-disabled=true]').getByText(t.oldest, { exact: true })).toBeVisible();
  expect((await page.goto(`/${lang}/stats/rankings/oldest`)).status()).toBe(503);
  await expect(main.getByRole('status')).toHaveText(t.unsupported);
  await expect(main.locator('[aria-current="page"]')).toHaveText(t.oldest);
  await expect(main.locator('form')).toHaveCount(0);

  const invalid = await page.goto(`/${lang}/stats/rankings/oldest?page=0`);
  expect(invalid.status()).toBe(400);
  await expect(main.getByRole('status')).toHaveText(t.invalid);
  await expect(main.getByRole('button', { name: t.apply, exact: true })).toBeVisible();
});

test('delivery and league use their menu labels and suppress empty league sections', { tag: ['@layout', '@i18n'] }, async ({ page, request }, info) => {
  const { locale: lang } = info.project.metadata;
  await page.goto(`/${lang}/`);
  await revealNav(page, info);
  await page.locator('#portal-world-button').click();
  const delivery = primaryNav(page).locator('a[href$="/atlas/delivery"]');
  const leagueLabel = (await primaryNav(page).locator('a[href$="/league"]').innerText()).trim();
  const deliveryLabel = (await delivery.innerText()).trim();
  const [deliveryPage] = await Promise.all([
    page.waitForResponse(response => new URL(response.url()).pathname === `/${lang}/atlas/delivery`),
    delivery.click(),
  ]);
  expect(deliveryPage.status()).toBe(503);
  expect(deliveryPage.headers()['cache-control']).toContain('no-store');
  await expect(mainHeading(page)).toHaveText(deliveryLabel);

  const control = process.env.PORTAL_E2E_LEAGUE_CONTROL;
  expect(control).toBeTruthy();
  const league = `/${lang}/league`;
  const leagueStatus = () => expect.poll(async () => {
    const response = await request.get(league);
    const status = response.status();
    await response.dispose();
    return status;
  }, { timeout: 45_000, intervals: [1000, 2000] });
  expect((await request.post(`${control}/resume`)).status()).toBe(200);
  await leagueStatus().toBe(200);
  expect((await request.post(`${control}/pause`)).status()).toBe(200);
  try {
    await leagueStatus().toBe(503);
    const response = await page.goto(league);
    expect(response.status()).toBe(503);
    await expect(mainHeading(page)).toHaveText(leagueLabel);
    const main = page.getByRole('main');
    await expect(main.getByRole('status')).toHaveText(messages('crates/minigames/src/league', lang).unavailable);
    await expect(main.locator('h2, section')).toHaveCount(0);
  } finally {
    expect((await request.post(`${control}/resume`)).status()).toBe(200);
  }
});

test('unavailable Item Bazaar and Shop use shared page presentation', { tag: ['@layout', '@i18n'] }, async ({ page }, info) => {
  const { locale: lang } = info.project.metadata;
  const alternate = lang === 'pl' ? 'en' : 'pl';
  const t = messages('crates/bazaar/src/items', lang);
  const admin = process.env.PORTAL_E2E_ADMIN_DATABASE_URL;
  expect(admin, 'disposable PostgreSQL administrator configuration').toBeTruthy();

  await withFallback(admin, async origin => {
    const bazaar = await page.goto(new URL(`/${lang}/bazaar/items`, origin).href);
    expect(bazaar.status()).toBe(503);
    await expect(mainHeading(page)).toHaveText(t.title);
    await expect(page.getByRole('main').getByRole('status')).toHaveText(t.unavailable);

    await page.goto(new URL(`/${lang}/`, origin).href);
    await revealNav(page, info);
    const [shop] = await Promise.all([
      page.waitForResponse(response => new URL(response.url()).pathname === `/static/thais/shop-${lang}.html`),
      primaryNav(page).locator('.om-shop').click(),
    ]);
    expect(shop.status()).toBe(200);
    expect(shop.headers()['content-language']).toBe(lang);
    expect(shop.headers()['cache-control']).toBe('no-store');
    await expect(page).toHaveURL(new RegExp(`/static/thais/shop-${lang}[.]html$`));
    await expect(page.locator('#portal-header')).toHaveClass(/\bom-interior\b/);
    const labels = messages('crates/ui/i18n', lang);
    await expect(mainHeading(page)).toHaveText(labels['shop-fallback-title']);
    await expect(page.getByRole('main').getByRole('status')).toHaveText(labels['shop-fallback-closed']);
    await revealNav(page, info);
    if (mobile(info)) {
      await expectTargets(page.locator('#portal-header .om-brand, #portal-header .om-fallback-menu > summary'));
      await expectTargets(primaryNav(page).locator('.om-tools a'));
      expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(390);
    }
    await expect(primaryNav(page).locator('.om-shop')).toHaveAttribute('aria-current', 'page');
    const alternateLink = page.locator(`.foot-langs a[hreflang="${alternate}"]`);
    const alternatePath = `/static/thais/shop-${alternate}.html?lang=${alternate}`;
    await expect(alternateLink).toHaveAttribute('href', alternatePath);
    await alternateLink.click();
    await expect(page.locator('html')).toHaveAttribute('lang', alternate);
    await expect(page).toHaveURL(new URL(alternatePath, origin).href);
    const alternateLabels = messages('crates/ui/i18n', alternate);
    const main = page.getByRole('main');
    await expect(main.getByRole('heading', { level: 1 })).toHaveText(alternateLabels['shop-fallback-title']);
    await expect(main.getByRole('link', { name: alternateLabels['shell-support'], exact: true }))
      .toHaveAttribute('href', `/${alternate}/help`);
    await expect(main.locator('a[href$="/login"]')).toHaveCount(0);
  });

  await page.goto(`/static/thais/shop-${lang}.html`);
  const signIn = messages('crates/ui/i18n', lang)['shell-login'];
  await expect(page.getByRole('main').getByRole('link', { name: signIn, exact: true }))
    .toHaveAttribute('href', `/${lang}/login`);
});

test('i18n-parity for the UI consistency catalogs', () => {
  for (const dir of ['crates/ui/i18n', 'templates/account/login', 'templates/account/mfa',
    'templates/pages', 'crates/atlas/src/delivery', 'crates/minigames/src/league',
    'crates/bazaar/src/items', 'templates/stats/rankings']) {
    const keys = lang => [...readFileSync(new URL(`../../${dir}/${lang}.ftl`, import.meta.url), 'utf8')
      .matchAll(/^([\w-]+)\s*=/gm)].map(([, key]) => key).sort();
    expect(keys('pl'), dir).toEqual(keys('en'));
  }
});
