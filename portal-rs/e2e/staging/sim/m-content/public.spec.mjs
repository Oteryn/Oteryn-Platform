import { expect } from '@playwright/test';
import { follow, status, test, visit } from './helpers.mjs';

const copy = {
  pl: {
    news: 'Aktualności', newsEmpty: 'Brak pasujących opublikowanych wpisów.',
    events: 'Wydarzenia', eventsEmpty: 'Brak opublikowanych wydarzeń.',
    today: 'Dzisiaj w Oterynie', announcements: 'Ogłoszenia',
    rules: 'Zasady gry', server: 'Informacje o serwerze',
    unpublished: 'Ta strona nie została jeszcze opublikowana.',
    unavailable: 'Ta strona jest obecnie niedostępna.',
    support: 'Pomoc dla graczy', report: 'Zgłoś błąd',
    terms: 'Regulamin Oteryn', privacy: 'Polityka prywatności', cookies: 'Polityka plików cookie',
    wikiEmpty: 'Nie znaleziono opublikowanych poradników.',
    wikiMissing: 'Nie znaleziono artykułu.', entityMissing: 'Nie znaleziono strony.',
    worldUnavailable: 'Dane świata są obecnie niedostępne.',
    wikiInvalid: 'Sprawdź dane. Wyszukiwanie wymaga 2–80 znaków i strony od 1 do 1000.',
    places: 'Miejsca polowań, bestiariusza i bossów', placesEmpty: 'Brak zatwierdzonych danych.',
  },
  en: {
    news: 'News', newsEmpty: 'No published entries match.',
    events: 'Events', eventsEmpty: 'No published events.',
    today: 'Today in Oteryn', announcements: 'Announcements',
    rules: 'Game rules', server: 'Server information',
    unpublished: 'This page has not been published yet.',
    unavailable: 'This page is currently unavailable.',
    support: 'Player support', report: 'Report a bug',
    terms: 'Terms of Service', privacy: 'Privacy Policy', cookies: 'Cookie Policy',
    wikiEmpty: 'No published guides found.',
    wikiMissing: 'Article not found.', entityMissing: 'Page not found.',
    worldUnavailable: 'World data is currently unavailable.',
    wikiInvalid: 'Check the input. Search requires 2–80 characters and a page from 1 to 1000.',
    places: 'Hunting, bestiary and boss places', placesEmpty: 'No qualified data available.',
  },
};
const missing = 'sim-m-content-unpublished-example';
const kinds = ['items', 'creatures', 'npcs', 'spells', 'quests', 'loot', 'achievements', 'areas'];

async function listOutcome(page, path, empty) {
  const entries = page.locator(`main article h2 a[href^="${path}/"]`);
  if (await entries.count()) {
    const first = entries.first();
    const href = await first.getAttribute('href');
    await follow(page, href, (await first.innerText()).trim());
    await page.goBack({ waitUntil: 'domcontentloaded' });
    await expect(page).toHaveURL(url => url.pathname === path);
    return href;
  } else {
    await expect(page.locator('main')).toContainText(empty);
  }
}

test('News and events navigation, aliases and publication visibility', async ({ page, request }, info) => {
  const lang = info.project.metadata.locale;
  const t = copy[lang];
  await visit(page, `/${lang}/`, 200);
  await follow(page, `/${lang}/news`, t.news);
  await listOutcome(page, `/${lang}/news`, t.newsEmpty);
  await visit(page, `/news?lang=${lang}&page=1`, 200, t.news);
  await visit(page, `/${lang}/`, 200);
  await follow(page, `/${lang}/events`, t.events);
  const event = await listOutcome(page, `/${lang}/events`, t.eventsEmpty);

  const localized = { headers: { 'Accept-Language': lang } };
  const archive = await status(request, 'GET', '/events', 303, localized);
  expect.soft(archive.headers().location).toBe(`/${lang}/events`);
  await archive.dispose();
  if (event) {
    const alias = await status(request, 'GET', event.slice(lang.length + 1), 303, localized);
    expect.soft(alias.headers().location).toBe(event);
    await alias.dispose();
  }
  for (const [path, code] of [
    ['/news?page=0', 422], [`/${lang}/news?page=100001`, 422], [`/${lang}/news?page=text`, 400],
    [`/news/${missing}`, 404], [`/${lang}/news/${missing}`, 404],
    [`/${lang}/news/${'a'.repeat(161)}`, 404], ['/xx/news', 404], [`/xx/news/${missing}`, 404],
    ['/events/INVALID', 404], [`/events/${missing}`, 404], [`/${lang}/events/${missing}`, 404],
    [`/${lang}/events/INVALID`, 404], [`/${lang}/events?page=-1`, 400], ['/xx/events', 404],
  ]) {
    await status(request, 'GET', path, code);
  }
});

test('Editorial, help and legal pages remain readable across language and reload', async ({ page, request }, info) => {
  const lang = info.project.metadata.locale;
  const t = copy[lang];
  await visit(page, `/${lang}/`, 200);
  for (const [path, title] of [['rules', t.rules], ['server-information', t.server],
    ['help', t.support], ['support/report-a-bug', t.report]]) {
    await visit(page, `/${lang}/${path}`, 200);
    const article = page.locator('main article');
    if (!(await article.textContent()).trim()) {
      await expect(page.locator('main h1')).toHaveText(title);
      if (path === 'rules' || path === 'server-information') {
        await expect(page.locator('main')).toContainText(t.unpublished);
      }
    } else {
      await expect(article).toBeVisible();
      await expect(page.locator('main h1')).not.toBeEmpty();
    }
  }
  await visit(page, `/${lang}/legal/terms`, 200, t.terms);
  await visit(page, `/${lang}/legal/privacy`, 200, t.privacy);

  await visit(page, `/${lang}/help`, 200);
  const heading = await page.locator('main h1').innerText();
  await visit(page, `/${lang}/support`, 200, heading);
  await visit(page, `/${lang}/legal/cookies`, 200, t.cookies);
  expect((await page.reload({ waitUntil: 'domcontentloaded' })).status()).toBe(200);
  await expect(page.locator('main h1')).toHaveText(t.cookies);
  await expect(page.locator('main article')).toBeVisible();
  const other = lang === 'en' ? 'pl' : 'en';
  const opposite = page.locator(`a[hreflang="${other}"][href="/${other}/legal/cookies"]`);
  expect(await opposite.count()).toBeGreaterThan(0);
  await follow(page, `/${other}/legal/cookies`, copy[other].cookies);
  await expect(page.locator('html')).toHaveAttribute('lang', other);
  const secondTab = await page.context().newPage();
  try {
    await visit(secondTab, `/${lang}/legal/cookies`, 200, t.cookies);
    await expect(page.locator('main h1')).toHaveText(copy[other].cookies);
  } finally {
    await secondTab.close();
  }
  await page.goBack({ waitUntil: 'domcontentloaded' });
  await expect(page.locator('main h1')).toHaveText(t.cookies);

  await visit(page, `/${lang}/pages/${missing}`, 404, t.unavailable);
  for (const path of [`/${lang}/pages/Invalid_Slug`, `/${lang}/pages/${'a'.repeat(161)}`,
    `/${lang}/pages/terms-of-service`, '/xx/pages/example', '/xx/legal/terms']) {
    await status(request, 'GET', path, 404);
  }
});

test('Today and the announcement ticker show localized publication state', async ({ page, request }, info) => {
  const lang = info.project.metadata.locale;
  const t = copy[lang];
  await visit(page, `/${lang}/`, 200);
  await follow(page, `/${lang}/today`, t.today);
  const announcements = page.getByRole('region', { name: t.announcements, exact: true });
  await expect(announcements).toBeVisible();
  const titles = announcements.locator('article h3');
  const firstAnnouncement = await titles.count() ? await titles.first().innerText() : null;
  await visit(page, `/today?lang=${lang}`, 200, t.today);
  await expect(page.getByRole('region', { name: t.announcements, exact: true })).toBeVisible();

  for (const path of [`/${lang}/announcements/ticker`, `/announcements/ticker?lang=${lang}`]) {
    const response = await status(request, 'GET', path, 200);
    expect.soft(response.headers()['cache-control']).toContain('no-store');
    const content = await response.text();
    if (firstAnnouncement) {
      await expect.soft(page.locator('main h2#announcements')).toHaveText(t.announcements);
      const rendered = await page.evaluate(markup => {
        const fragment = new DOMParser().parseFromString(markup, 'text/html');
        return { label: fragment.querySelector('[aria-label]')?.getAttribute('aria-label'),
          titles: [...fragment.querySelectorAll('h3')].map(heading => heading.textContent) };
      }, content);
      expect.soft(rendered.label).toBe(t.announcements);
      expect.soft(rendered.titles).toContain(firstAnnouncement);
    } else {
      expect.soft(content).toBe('');
    }
    await response.dispose();
  }
  for (const path of ['/today?lang=xx', '/xx/today', '/announcements/ticker?lang=xx', '/xx/announcements/ticker']) {
    await status(request, 'GET', path, 404);
  }
});

test('Wiki search, history navigation and unavailable world data', async ({ page, request }, info) => {
  const lang = info.project.metadata.locale;
  const t = copy[lang];
  const base = `/${lang}/wiki`;
  const unprefixed = { headers: { 'Accept-Language': lang } };
  await visit(page, `/${lang}/`, 200);
  const unavailable = process.env.STAGING_WIKI_CATALOG === 'unavailable';
  const link = page.locator(`a[href="${base}"]`);
  await expect(link.first()).toHaveAttribute('href', base);
  await follow(page, base, unavailable ? t.worldUnavailable : 'Wiki', unavailable ? 503 : 200);
  if (!unavailable) {
    const guides = page.locator('main article h2 a');
    if (await guides.count()) {
      const guide = guides.first();
      await follow(page, await guide.getAttribute('href'), (await guide.innerText()).trim());
      await page.goBack({ waitUntil: 'domcontentloaded' });
    } else {
      await expect(page.locator('main')).toContainText(t.wikiEmpty);
    }

    const form = page.locator(`main form[action="${base}/search"]`);
    await form.locator('input[name=q]').fill(missing);
    await form.getByRole('button').click();
    await expect(page).toHaveURL(url => url.pathname === `${base}/search` && url.searchParams.get('q') === missing);
    await expect(page.locator('main')).toContainText(t.wikiEmpty);
  } else {
    await visit(page, `${base}/search?q=${missing}`, 503, t.worldUnavailable);
  }
  await page.goBack({ waitUntil: 'domcontentloaded' });
  await expect(page).toHaveURL(url => url.pathname === base);
  for (const path of [base, `${base}/search`]) {
    await visit(page, `${path}?q=x`, 400, unavailable ? undefined : t.wikiInvalid);
  }
  await visit(page, `${base}/search?q=${'a'.repeat(81)}`, 400, unavailable ? undefined : t.wikiInvalid);
  for (const path of ['/wiki', '/wiki/search']) {
    const response = await status(request, 'GET', `${path}?q=${missing}`, unavailable ? 503 : 200, unprefixed);
    expect.soft(await response.text()).toContain(unavailable ? t.worldUnavailable : t.wikiEmpty);
    await response.dispose();
    await status(request, 'GET', `${path}?page=0`, 400, unprefixed);
  }
  await visit(page, `${base}/articles/${missing}`, 404, t.wikiMissing);
  const article = await status(request, 'GET', `/wiki/articles/${missing}`, 404, unprefixed);
  expect.soft(await article.text()).toContain(t.wikiMissing);

  for (const path of [`${base}/calculators`, `${base}/calculators?calculator=loot&total=101&members=4`]) {
    const response = await status(request, 'GET', path, process.env.STAGING_WIKI_CALCULATORS === 'enabled' ? 200 : 404);
    if (process.env.STAGING_WIKI_CALCULATORS === 'enabled') {
      expect.soft(await response.text()).toContain('id="loot-total"');
    }
    await response.dispose();
  }
  await visit(page, `${base}/places?purpose=hunt&sort=experience&party=1`, 503, t.places);
  await expect(page.locator('main')).toContainText(t.placesEmpty);
  await status(request, 'GET', `${base}/places?sort=invalid`, 400);
  await status(request, 'GET', `${base}/places?party=text`, 400);

  for (const prefix of [base, '/wiki']) {
    for (const kind of kinds) {
      for (const suffix of [kind, `${kind}/${missing}`]) {
        const path = `${prefix}/${suffix}`;
        const response = await status(request, 'GET', path, unavailable ? 503 : 404, unprefixed);
        expect.soft(await response.text(), path).toContain(unavailable ? t.worldUnavailable : t.entityMissing);
        await response.dispose();
      }
    }
    await status(request, 'GET', `${prefix}/items?page=text`, 400, unprefixed);
    await status(request, 'GET', `${prefix}/unknown-kind`, 404, unprefixed);
  }
});
