import { escapeRegex } from '../regex.mjs';
import { waitForWikiBudget } from '../helpers.mjs';
import { query } from '../staff-rbac-helpers.mjs';
import {
 test, expect, editPath, formFor, key, labels, link, locales, localized as t,
 mainForm, refuse, send, submitForm, title, visit,
} from '../content-helpers.mjs';

// The public Wiki index is cold only while no guide is published, which later
// specs (world-read) rely on. Archive this guide even when an assertion fails.
let guideId;
test.afterEach(async () => {
 if (!guideId) return;
 await query(
  "UPDATE wiki_guides SET status='archived', published_at=NULL WHERE id=$1 AND status<>'archived'",
  [guideId]);
 guideId = undefined;
});

test('wiki draft, preview, review, search, publish, revision restore and archive', async ({content}, {project}) => {
 const { anonymous, editor } = content;
 const page = editor.page;
 const lang = project.metadata.locale;
 const list = '/admin/wiki';
 const root = `${list}/articles`;
 const slug = key('guide');
 const itemBinding = 'items:100';
 const values = {
  en_title: `Guide ${slug}`, en_slug: slug, en_summary: 'English summary.',
  en_markdown: '## Original guide',
  pl_title: `Poradnik ${slug}`, pl_slug: slug, pl_summary: 'Polskie streszczenie.',
  pl_markdown: '## Pierwotny poradnik', note: 'Initial revision',
 };
 await refuse(content, list);
 await refuse(content, root);
 await refuse(content, `${root}/create`);
 await refuse(content, root, 'POST', values);
 await visit(page, list);
 await title(page, 'Wiki', lang);
 await link(page, `${root}/create?lang=${lang}`, t(lang, 'Nowy poradnik', 'New guide'));
 for (const locale of locales) {
  await labels(mainForm(page).getByRole('group', {name: locale, exact: true}), lang, [
   [`${locale}_title`, 'Tytuł', 'Title'], [`${locale}_slug`, 'Adres', 'Slug'],
   [`${locale}_summary`, 'Streszczenie', 'Summary'], [`${locale}_markdown`, 'Markdown', 'Markdown'],
  ]);
 }
 await labels(mainForm(page), lang, [['note', 'Opis zmiany', 'Change note']]);
 await expect(mainForm(page).getByRole('button')).toHaveText(t(lang, 'Zapisz szkic', 'Save draft'));
 await send(mainForm(page), { ...values, en_slug: 'bad slug' }, 422);
 await submitForm(mainForm(page), values);
 await expect(page).toHaveURL(/\/admin\/wiki\/articles\/[a-f0-9-]+\/edit\?lang=(?:en|pl)$/);
 const edit = editPath(page);
 const row = edit.slice(0, -5);
 const transition = action => formFor(page, `${row}/${action}`);
 await refuse(content, edit);
 await refuse(content, row, 'POST', values);
 await visit(page, root);
 await link(page, `${edit}?lang=${lang}`);
 const id = row.split('/').at(-1);
 guideId = id;
 // Give history a full first page while keeping the original revision created
 // above available to restore from the continuation page.
 await query(`
  INSERT INTO wiki_revisions(id,guide_id,version,locale,title,slug,summary,markdown,editor,change_note)
  SELECT uuidv7(),guide_id,n,locale,title,slug,summary,'Older draft '||n,editor,'Historical fixture'
  FROM wiki_revisions CROSS JOIN generate_series(2,11) n
  WHERE guide_id=$1 AND version=1`, [id]);
 await query('UPDATE wiki_guides SET version=11,revision_version=11 WHERE id=$1', [id]);
 await page.reload();
 await send(mainForm(page), { en_slug: '' }, 422);
 await send(mainForm(page), { entity_key: 'x'.repeat(257) }, 422);
 await labels(mainForm(page), lang, [['entity_key', 'Powiązanie z encją', 'Entity binding']]);
 await submitForm(mainForm(page), {
  en_markdown: '## Edited guide', pl_markdown: '## Zmieniony poradnik', note: 'Draft edit', entity_key: itemBinding,
 });
 await expect(mainForm(page).locator('[name="entity_key"]')).toHaveValue(itemBinding);
 for (const locale of locales) {
  await waitForWikiBudget(`/${locale}/wiki`);
  await visit(anonymous.page, `/${locale}/wiki/articles/${slug}`, 404);
  await refuse(content, `${row}/preview/${locale}`);
  await link(page, `${row}/preview/${locale}?lang=${lang}`, `${t(lang, 'Podgląd', 'Preview')} (${locale.toUpperCase()})`);
  await title(page, values[`${locale}_title`], lang);
  await expect(page.getByRole('heading', { name: t(locale, 'Zmieniony poradnik', 'Edited guide') })).toBeVisible();
  await page.goBack();
 }
 await visit(page, `${row}/preview/de`, 404);
 await visit(page, edit);
 for (const action of ['submit-review', 'return-draft', 'publish', 'unpublish', 'archive']) {
  await refuse(content, `${row}/${action}`, 'POST', { lock_version: '1' });
 }
 await send(transition('submit-review'), { reason: 'Exercise guide review and revision history', lock_version: 'bad' }, 422);
 await send(transition('submit-review'), { reason: 'Exercise guide review and revision history' }, 404, 'POST', `${row}/unknown`);
 await send(transition('submit-review'), { reason: 'Exercise guide review and revision history' }, 409, 'POST', `${row}/publish`);
 await submitForm(transition('submit-review'), { reason: 'Exercise guide review and revision history' });
 await expect(page.locator('main > p').first()).toContainText(t(lang, 'W przeglądzie', 'In review'));
 await send(transition('return-draft'), { reason: 'Exercise guide review and revision history', lock_version: 'bad' }, 422);
 await submitForm(transition('return-draft'), { reason: 'Exercise guide review and revision history' });
 await expect(page.locator('main > p').first()).toContainText(t(lang, 'Szkic', 'Draft'));
 await submitForm(transition('submit-review'), { reason: 'Exercise guide review and revision history' });
 await send(transition('publish'), { reason: 'Exercise guide review and revision history', lock_version: 'bad' }, 422);
 await submitForm(transition('publish'), { reason: 'Exercise guide review and revision history' });
 await expect(page.locator('main > p').first()).toContainText(t(lang, 'Opublikowany', 'Published'));
 const catalogEnabled = process.env.PORTAL_WIKI_ENTITIES_ENABLED === 'true';
 const unavailable = async (target, locale) => {
  const response = await visit(anonymous.page, target, 503);
  expect(response.headers()['cache-control'].split(/,\s*/)).toContain('no-store');
  await expect(anonymous.page.locator('header#portal-header')).toBeVisible();
  await title(anonymous.page, t(locale,
   'Dane świata są obecnie niedostępne.', 'World data is currently unavailable.'), locale);
  await expect(anonymous.page.locator('main')).not.toContainText(slug);
 };
 for (const locale of locales) {
  const home = `/${locale}/wiki`;
  const article = `${home}/articles/${slug}`;
  await waitForWikiBudget(home, 5);
  if (catalogEnabled) {
   // Entity-only requests stay closed without accepted Game data. The same
   // mixed index still serves the independently published editorial guide.
   await unavailable(`${home}?kind=items`, locale);
   await unavailable(`${home}/search?kind=items&q=${slug}`, locale);
   await visit(anonymous.page, home);
   await title(anonymous.page, t(locale, 'Wiki świata', 'World wiki'), locale);
   await expect(anonymous.page.locator('main')).toContainText(t(locale,
    'Dane świata są obecnie niedostępne.', 'World data is currently unavailable.'));
   await visit(anonymous.page, `${home}/search?q=${slug}`);
   await link(anonymous.page, article, values[`${locale}_title`]);
  } else {
   await visit(anonymous.page, home);
   const search = formFor(anonymous.page, '/wiki/search');
   await search.getByLabel(t(locale, 'Szukane słowa', 'Search terms')).fill(slug);
   await search.getByRole('button', { name: t(locale, 'Szukaj poradników', 'Search guides') }).click();
   await expect(anonymous.page).toHaveURL(/\/wiki\/search\?q=guide-/);
   await link(anonymous.page, article, values[`${locale}_title`]);
  }
  await title(anonymous.page, values[`${locale}_title`], locale);
  await expect(anonymous.page.locator('main')).toContainText(values[`${locale}_summary`]);
  await expect(anonymous.page.locator('main')).toContainText(t(locale, 'Zmieniony poradnik', 'Edited guide'));
  // The article header links the other edition through hreflang and returns
  // to this locale's Wiki home through the plain "Oteryn Wiki" link.
  const other = locale === 'pl' ? 'en' : 'pl';
  await expect(anonymous.page.locator(`nav.op-card a[hreflang="${other}"]`))
   .toHaveAttribute('href', `/${other}/wiki/articles/${slug}`);
  const wikiHome = anonymous.page.getByRole('link', { name: 'Oteryn Wiki', exact: true });
  await expect(wikiHome).toHaveAttribute('href', home);
  await wikiHome.click();
  await expect(anonymous.page).toHaveURL(new RegExp(`${escapeRegex(home)}$`));
  await title(anonymous.page, catalogEnabled
   ? t(locale, 'Wiki świata', 'World wiki')
   : 'Wiki', locale);
 }
 await waitForWikiBudget('/wiki', 4);
 if (catalogEnabled) {
  await unavailable('/wiki?kind=items', lang);
  await unavailable(`/wiki/search?kind=items&q=${slug}`, lang);
  await visit(anonymous.page, '/wiki');
  await visit(anonymous.page, `/wiki/search?q=${slug}`);
  await link(anonymous.page, `/${lang}/wiki/articles/${slug}`, values[`${lang}_title`]);
 } else {
  await visit(anonymous.page, '/wiki');
  await visit(anonymous.page, `/wiki/search?q=${slug}`);
  await link(anonymous.page, `/${lang}/wiki/articles/${slug}`, values[`${lang}_title`]);
 }
 await visit(anonymous.page, '/wiki/search?q=x', 400);
 await visit(anonymous.page, `/wiki/articles/${slug}`);
 await title(anonymous.page, values[`${lang}_title`], lang);
 await send(transition('unpublish'), { reason: 'Exercise guide review and revision history', lock_version: 'bad' }, 422);
 await submitForm(transition('unpublish'), { reason: 'Exercise guide review and revision history' });
 for (const locale of locales) {
  await waitForWikiBudget(`/${locale}/wiki`);
  await visit(anonymous.page, `/${locale}/wiki/articles/${slug}`, 404);
  await expect(anonymous.page.locator('main')).toContainText(t(locale, 'Nie znaleziono artykułu.', 'Article not found.'));
 }
 await refuse(content, `${row}/revisions`);
 await link(page, `${row}/revisions?lang=${lang}`, t(lang, 'Historia wersji', 'Revision history'));
 await title(page, t(lang, 'Historia wersji', 'Revision history'), lang);
 const older = page.getByRole('link', {name: t(lang, 'Starsze wersje', 'Older revisions')});
 await older.click();
 await expect(page).toHaveURL(new RegExp(`/revisions\\?lang=${lang}&before=\\d+$`));
 const original = page.locator('main article').filter({ hasText: 'Original guide' });
 await expect(original).toContainText('Initial revision');
 const restore = original.locator('form');
 await refuse(content, await restore.getAttribute('action'), 'POST', { lock_version: '1' });
 await send(restore, { reason: 'Exercise guide review and revision history', lock_version: 'bad' }, 422);
 await send(restore, { reason: 'Exercise guide review and revision history' }, 422, 'POST', `${row}/revisions/999999/restore`);
 await submitForm(restore, { reason: 'Exercise guide review and revision history' });
 await expect(mainForm(page).locator('[name="en_markdown"]')).toHaveValue(values.en_markdown);
 await expect(mainForm(page).locator('[name="pl_markdown"]')).toHaveValue(values.pl_markdown);
 await expect(mainForm(page).locator('[name="entity_key"]')).toHaveValue('');
 await link(page, `${row}/revisions?lang=${lang}`, t(lang, 'Historia wersji', 'Revision history'));
 const historical = formFor(page, `${row}/revisions/11/restore`).first();
 await send(historical, { reason: 'Exercise guide review and revision history', historical_entity_key: itemBinding }, 422);
 await submitForm(historical, { reason: 'Exercise guide review and revision history', historical_entity_key: itemBinding, confirm_binding: true });
 await expect(mainForm(page).locator('[name="en_markdown"]')).toHaveValue('Older draft 11');
 await expect(mainForm(page).locator('[name="entity_key"]')).toHaveValue(itemBinding);
 await submitForm(mainForm(page), { note: 'Clear the guide entity binding', entity_key: '' });
 await expect(mainForm(page).locator('[name="entity_key"]')).toHaveValue('');
 await send(transition('archive'), { reason: 'Exercise guide review and revision history', lock_version: 'bad' }, 422);
 await submitForm(transition('archive'), { reason: 'Exercise guide review and revision history' });
 await expect(page.locator('main > p').first()).toContainText(t(lang, 'Zarchiwizowany', 'Archived'));
 await expect(page.locator('main button')).toHaveCount(0);
 for (const locale of locales) {
  await waitForWikiBudget(`/${locale}/wiki`);
  await visit(anonymous.page, `/${locale}/wiki/articles/${slug}`, 404);
 }
});
