import {
 test, expect, formFor, key, mainForm, png, refuse, request, send, stamp, submitForm, visit,
} from '../content-helpers.mjs';

const reason = 'Verify the editorial workflow';

test('event edit submits POST and unpublishing hides the event', async ({content}) => {
 const {page} = content.admin;
 const slug = key('panel-event');
 await visit(page, '/admin/events/create');
 await submitForm(mainForm(page), {
  starts_at: stamp(-30).slice(0, 16), ends_at: stamp(60).slice(0, 16),
  en_title: 'Editorial event', en_slug: slug, en_summary: 'Event summary',
  en_body: 'Event details', reason,
 });
 const row = new URL(page.url()).pathname.replace(/\/edit$/, '');
 const editor = mainForm(page);
 const edit = page.waitForResponse(response =>
  new URL(response.url()).pathname === row && response.request().method() === 'POST');
 await submitForm(editor, {en_title: 'Revised editorial event', reason});
 expect((await edit).status()).toBe(303);
 await expect(mainForm(page).locator('[name=en_title]')).toHaveValue('Revised editorial event');

 const status = formFor(page, '/status');
 await refuse(content, row + '/status', 'POST', {status: 'published', reason});
 await send(status, {status: 'published', reason: ' '}, 422);
 await submitForm(status, {status: 'published', reason});
 await visit(content.anonymous.page, `/en/events/${slug}`);
 await submitForm(status, {status: 'draft', reason});
 await visit(content.anonymous.page, `/en/events/${slug}`, 404);
});

test('wiki article edit, archive and version restore require a reason for transitions', async ({content}) => {
 const {page} = content.admin;
 const slug = key('panel-wiki');
 await visit(page, '/admin/wiki/articles/create');
 await submitForm(mainForm(page), {
  en_title: 'Original guide', en_slug: slug, en_summary: 'Guide summary',
  en_markdown: 'Original guide body', pl_title: 'Poradnik', pl_slug: slug,
  pl_summary: 'Streszczenie poradnika', pl_markdown: 'Treść poradnika', note: reason,
 });
 const row = new URL(page.url()).pathname.replace(/\/edit$/, '');
 await refuse(content, row, 'POST');
 await submitForm(formFor(page, row), {en_title: 'Revised guide', note: reason});
 await expect(formFor(page, row).locator('[name=en_title]')).toHaveValue('Revised guide');
 for (const action of ['submit-review', 'return-draft', 'submit-review', 'publish', 'unpublish',
  'submit-review', 'publish', 'archive']) {
  const transition = formFor(page, '/' + action);
  await send(transition, {reason: ' '}, 422);
  await submitForm(transition, {reason});
  if (action === 'publish') await visit(content.anonymous.page, `/en/wiki/articles/${slug}`);
 }
 await visit(content.anonymous.page, `/en/wiki/articles/${slug}`, 404);
 await visit(page, row + '/revisions');
 const restorePath = row + '/revisions/1/restore';
 await refuse(content, restorePath, 'POST', {reason});
 const restore = formFor(page, restorePath).first();
 await send(restore, {reason: ' '}, 422);
 await submitForm(restore, {reason});
 await expect(formFor(page, row).locator('[name=en_title]')).toHaveValue('Original guide');
});

test('page edit forms require a reason for save and delete', async ({content}) => {
 const {page} = content.admin;
 const slug = key('panel-article');
 await visit(page, `/admin/pages/${slug}/en`);
 const fields = {title: 'Editorial page', body: 'Editorial page source', reason};
 await refuse(content, `/admin/pages/${slug}/en`, 'POST', {...fields, action: 'save'});
 await send(mainForm(page), {...fields, action: 'save', reason: ' '}, 422);
 await submitForm(mainForm(page), fields, 'button[value=save]');
 await visit(page, `/admin/pages/${slug}/en`);
 await expect(mainForm(page).locator('[name=title]')).toHaveValue(fields.title);
 await submitForm(mainForm(page), {reason}, 'button[value=delete]');
});

test('news forms require a reason for create, update and delete', async ({content}) => {
 const {page} = content.admin;
 const slug = key('panel-news');
 await refuse(content, '/admin/news', 'POST');
 await visit(page, '/admin/news/create');
 const news = {slug, title: 'Editorial news', body: 'News source', reason};
 await send(mainForm(page), {...news, reason: ' '}, 422);
 await submitForm(mainForm(page), news, 'button[value=save]');
 await send(mainForm(page), {title: 'Revised news', reason: ' '}, 422);
 await submitForm(mainForm(page), {title: 'Revised news', reason}, 'button[value=save]');
 const remove = formFor(page, '/delete');
 await send(remove, {reason: ' '}, 422);
 await submitForm(remove, {reason});
});

test('media forms require reasons for upload, alt text and deletion', async ({content}, {project}) => {
 const {page} = content.admin;
 const lang = project.metadata.locale;
 const alt = key('panel-media');
 await visit(page, `/admin/media?lang=${lang}`);
 const upload = formFor(page, '/admin/media', 'post');
 await refuse(content, '/admin/media', 'POST', {}, {alt_text: alt, reason, image: png});
 await request(page, '/admin/media', 'POST', 422, {
  multipart: {_csrf: content.admin.csrf, alt_text: alt, image: png},
 });
 await upload.locator('[name=image]').setInputFiles(png);
 await upload.locator('[name=alt_text]').fill(alt);
 await upload.locator('[name=reason]').fill(reason);
 await upload.locator('button').click();
 const item = page.locator('article').filter({hasText: alt});
 await expect(item).toHaveCount(1);
 await item.locator('summary').click();
 const edit = item.locator('details form');
 await send(edit, {reason: ' '}, 422);
 await submitForm(edit, {alt_text: alt + ' revised', reason});
 const remove = item.locator('form[action*="/delete"]');
 await send(remove, {reason: ' '}, 422);
 await submitForm(remove, {reason});
 await expect(item).toHaveCount(0);
});
