import { randomUUID } from 'node:crypto';
import { expect, testWithIsolatedSource as test } from '../fixtures.mjs';
import { submit } from '../helpers.mjs';
import { messages } from '../public-depth-helpers.mjs';
import { query, seededStaff } from '../staff-rbac-helpers.mjs';
import { heading, openPage, quality, refusal, ui } from './checks.mjs';

test('published bilingual news reaches the archive and article, then disappears after deletion', async ({ page, browser }, info) => {
  const lang = info.project.metadata.locale;
  const other = lang === 'pl' ? 'en' : 'pl';
  const slug = `public-news-${randomUUID()}`;
  const title = { pl: `Wiadomości z wyprawy ${slug}`, en: `Expedition news ${slug}` };
  const body = { pl: 'Wyprawa dotarła do miasta.', en: 'The expedition reached the city.' };
  const published = new Date(Date.now() - 60_000).toISOString();
  const staff = await browser.newContext({
    baseURL: info.project.use.baseURL, ignoreHTTPSErrors: true,
    locale: lang, viewport: info.project.use.viewport,
  });
  try {
    const editor = await staff.newPage();
    await seededStaff(editor, lang, 'platform_admin');
    await editor.goto('/admin/news/create');
    await submit(editor, 'main form', {
      reason: 'Publish public news fixture',
      slug, title: title.en, body: body.en, published_at: published,
      title_pl: title.pl, body_pl: body.pl, translation_published_at: published,
    });
    await expect(editor).toHaveURL(url => /^\/admin\/news\/[\da-f-]+\/edit$/.test(url.pathname));
    const edit = editor.url();
    expect(await query('SELECT title, title_pl, body, body_pl FROM news WHERE slug=$1', [slug]))
      .toEqual([{ title: title.en, title_pl: title.pl, body: body.en, body_pl: body.pl }]);

    await openPage(page, lang, `/${lang}/news`);
    await heading(page, messages('templates/content', lang).news);
    const item = page.getByRole('article').filter({ has: page.getByRole('link', { name: title[lang], exact: true }) });
    await expect(item).toContainText(body[lang]);
    const feedPath = await page.getByRole('main').locator('a[type="application/rss+xml"]').getAttribute('href');
    const feed = await page.request.get(feedPath);
    expect(feed.headers()['content-type']).toContain('application/rss+xml');
    const entry = await page.evaluate(({ xml, path }) => {
      const rss = new DOMParser().parseFromString(xml, 'application/xml');
      const item = [...rss.querySelectorAll('item')].find(node => node.querySelector('link')?.textContent.endsWith(path));
      return { language: rss.querySelector('channel > language')?.textContent, title: item?.querySelector('title')?.textContent };
    }, { xml: await feed.text(), path: `/${lang}/news/${slug}` });
    expect(entry).toEqual({ language: lang, title: title[lang] });
    await item.getByRole('link', { name: title[lang], exact: true }).click();
    await expect(page).toHaveURL(`/${lang}/news/${slug}`);
    await heading(page, title[lang]);
    await expect(page.getByRole('main')).toContainText(body[lang]);
    await quality(page, lang);

    await test.step('Switch language on the published article', async () => {
      const alternate = page.locator(`footer a[hreflang="${other}"]`);
      await expect.soft(alternate).toHaveAttribute('href', `/${other}/news/${slug}`);
      await alternate.click();
      await expect(page).toHaveURL(`/${other}/news/${slug}`);
      await heading(page, title[other]);
      await expect(page.getByRole('main')).toContainText(body[other]);
      await quality(page, other);
    });

    await openPage(page, lang, `/${lang}/today`);
    await heading(page, ui(lang)['thais-home-today']);
    const digest = page.locator('section[aria-labelledby=news] article').filter({ hasText: title[lang] });
    await expect(digest).toContainText(body[lang]);
    await expect(digest.getByRole('link')).toHaveAttribute('href', `/${lang}/news/${slug}`);

    await editor.goto(edit);
    await submit(editor, 'main form[action$="/delete"]', { reason: 'Exercise public editorial publication' });
    await expect(editor).toHaveURL(url => url.pathname === '/admin/news');
    expect(await query('SELECT id FROM news WHERE slug=$1', [slug])).toEqual([]);
    await openPage(page, lang, `/${lang}/news/${slug}`, 404);
    await refusal(page, lang, 404);
    await openPage(page, lang, `/${lang}/news`);
    await expect(page.getByRole('link', { name: title[lang], exact: true })).toHaveCount(0);
  } finally {
    await staff.close();
  }
});

test('an editorial wiki article is publicly readable only while published', async ({ page, browser }, info) => {
  const lang = info.project.metadata.locale;
  const slug = `public-guide-${randomUUID()}`;
  const title = { pl: 'Poradnik wędrowca', en: 'Wayfarer guide' };
  const body = { pl: 'Zabierz linę na wyprawę.', en: 'Bring a rope on the expedition.' };
  const staff = await browser.newContext({
    baseURL: info.project.use.baseURL, ignoreHTTPSErrors: true,
    locale: lang, viewport: info.project.use.viewport,
  });
  try {
    const editor = await staff.newPage();
    await seededStaff(editor, lang, 'platform_admin');
    await editor.goto('/admin/wiki/articles/create');
    await submit(editor, 'main form', {
      en_slug: slug, en_title: title.en, en_summary: body.en, en_markdown: body.en,
      pl_slug: slug, pl_title: title.pl, pl_summary: body.pl, pl_markdown: body.pl,
      note: 'Prepare the public browser guide.',
    });
    await expect(editor).toHaveURL(/\/admin\/wiki\/articles\/[\da-f-]+\/edit\?lang=(?:en|pl)$/);
    const path = `/${lang}/wiki/articles/${slug}`;
    await openPage(page, lang, path, 404);
    await expect(page.getByRole('main')).not.toContainText(body[lang]);

    await submit(editor, 'main form[action*="/submit-review?lang="]', { reason: 'Exercise public editorial publication' });
    await submit(editor, 'main form[action*="/publish?lang="]', { reason: 'Exercise public editorial publication' });
    await openPage(page, lang, path);
    await heading(page, title[lang]);
    await expect(page.getByRole('main')).toContainText(body[lang]);

    await submit(editor, 'main form[action*="/unpublish?lang="]', { reason: 'Exercise public editorial publication' });
    await openPage(page, lang, path, 404);
    await expect(page.getByRole('main')).not.toContainText(body[lang]);
  } finally {
    await staff.close();
  }
});

for (const [path, plTitle, enTitle, linkedPage] of [
  ['/rules', 'Zasady społeczności', 'Community rules', '/legal/terms'],
  ['/server-information', 'Informacje o serwerach', 'Server information', '/worlds'],
  ['/support', 'Pomoc dla graczy', 'Player support', '/support/report-a-bug'],
  ['/help', 'Pomoc dla graczy', 'Player support', '/forgot-password'],
  ['/support/report-a-bug', 'Zgłoś błąd', 'Report a bug', '/support/tickets/create'],
]) {
  test(`${path} displays the installed localized CMS edition`, async ({ page }, info) => {
    const lang = info.project.metadata.locale;
    await openPage(page, lang, `/${lang}${path}`);
    await heading(page, lang === 'pl' ? plTitle : enTitle);
    const guidance = page.locator(`main article a[href="/${lang}${linkedPage}"]`);
    await expect(guidance).toBeVisible();
    await expect(guidance).toHaveText(/\S+/);
  });
}

test('FAQ opens an installed question and shows the localized recovery guidance', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const path = `/${lang}/faq/account-access`;
  const question = lang === 'pl' ? 'Jak odzyskać dostęp do konta?' : 'How do I recover access to my account?';
  await openPage(page, lang, `/${lang}/faq`);
  await heading(page, messages('templates/pages', lang)['faq-title']);
  await page.getByRole('main').getByRole('link', { name: question, exact: true }).click();
  await expect(page).toHaveURL(path);
  await heading(page, question);
  await expect(page.locator(`main article a[href="/${lang}/forgot-password"]`)).toHaveText(
    lang === 'pl' ? 'Nie pamiętam hasła' : 'Forgot password',
  );
  await quality(page, lang);
});

test('events index and month view show the localized empty schedule', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const words = messages('templates/events', lang);
  await openPage(page, lang, `/${lang}/events`);
  await heading(page, words.events);
  await expect(page.getByRole('main')).toContainText(words.empty);
  await page.getByRole('main').getByRole('link', { name: words.calendar, exact: true }).click();
  await expect(page).toHaveURL(/\/events\/calendar\/month(?:\?|$)/);
  await expect(page.getByRole('main')).toContainText(words['empty-month']);
  await quality(page, lang);
});

test('changelog is reachable from the news archive and shows the localized empty result', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const words = messages('templates/content', lang);
  await openPage(page, lang, `/${lang}/news`);
  await page.getByRole('main').getByRole('link', { name: words.changelog, exact: true }).click();
  await expect(page).toHaveURL(`/${lang}/changelog`);
  await heading(page, words.changelog);
  await expect(page.getByRole('main')).toContainText(words['no-results']);
  await expect(page.getByRole('searchbox')).toHaveAccessibleName(words.search);
  await quality(page, lang);
});
