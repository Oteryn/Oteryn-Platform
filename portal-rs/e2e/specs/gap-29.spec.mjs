import {readFileSync} from 'node:fs';
import {randomUUID} from 'node:crypto';
import {test, expect} from '../fixtures.mjs';
import {csrfRejected, submit} from '../helpers.mjs';
import {assertShell} from '../shell.mjs';
import {query, seededStaff} from '../staff-rbac-helpers.mjs';

const schedule = 'button[value="schedule"]';

async function scheduleForm(page, selector, fields, status) {
 fields = { reason: 'Exercise bilingual publication window', ...fields };
 const form = page.locator(selector);
 const values = await form.evaluate(el => Object.fromEntries(new FormData(el)));
 const target = new URL(await form.getAttribute('action') || page.url(), page.url());
 const payload = {...values, ...fields, action: 'schedule'};
 if (status !== undefined) {
   const response = await page.request.post(target.href, {
     form: payload, headers: {origin: target.origin}, maxRedirects: 0,
   });
   expect(response.status()).toBe(status);
   return response;
 }
 await csrfRejected(page, target.href, payload);
 for (const [name, value] of Object.entries(fields)) {
   await form.locator(`[name="${name}"]`).fill(value);
 }
 await form.locator(schedule).click();
}

async function assertEditorialShell(page, lang) {
 await assertShell(page);
 // The shared link check visits the language switch, which updates the preference cookie.
 const response = await page.request.get(`/language/${lang}`, {maxRedirects: 0});
 expect(response.status()).toBe(303);
}

async function expectPublic(page, key, status) {
 const responses = await Promise.all(['en', 'pl'].flatMap(lang =>
   ['news', 'pages'].map(async section => {
     const response = await page.request.get(`/${lang}/${section}/${key}`);
     return {response, title: `${lang.toUpperCase()} ${section} ${key}`};
   })));
 for (const {response, title} of responses) {
   expect(response.status()).toBe(status);
   if (status === 200) expect(await response.text()).toContain(title);
 }
}

test('i18n-parity for editorial publication controls', ({}, info) => {
 const {locale: lang} = info.project.metadata;
 for (const [file, prefix] of [['pages', 'publication-'], ['admin', 'editorial-']]) {
   const messages = locale => {
     const source = readFileSync(new URL(`../../templates/${file}/${locale}.ftl`, import.meta.url), 'utf8');
     return Object.fromEntries([...source.matchAll(/^([\w-]+) = (\S.*)$/gm)]
       .filter(([, key]) => key.startsWith(prefix))
       .map(([, key, value]) => [key, value]));
   };
   const current = messages(lang);
   const other = messages(lang === 'pl' ? 'en' : 'pl');
   expect(Object.keys(current).length).toBeGreaterThan(0);
   expect(Object.keys(current).sort()).toEqual(Object.keys(other).sort());
   for (const key of Object.keys(current)) expect(current[key], key).not.toBe(other[key]);
 }
});

test('staff schedules bilingual news and pages through publication and expiry', async ({page, browser}, info) => {
 const {locale: lang} = info.project.metadata;
 const key = `launch-${randomUUID()}`;
 await seededStaff(page, lang, 'platform_admin');

 const readRole = `reader_${randomUUID().replaceAll('-', '')}`;
 await query(
   "WITH role AS (INSERT INTO roles(key) VALUES($1) RETURNING id) INSERT INTO role_permissions(role_id,permission) SELECT id,'admin.access' FROM role",
   [readRole],
 );
 const reader = await browser.newContext({locale: lang, ignoreHTTPSErrors: true, baseURL: new URL(page.url()).origin});
 try {
   const readerPage = await reader.newPage();
   await seededStaff(readerPage, lang, readRole);
   expect((await readerPage.goto('/admin')).status()).toBe(200);
   await expect(readerPage.locator('main nav a:is([href="/admin/news"], [href="/admin/pages"])')).toHaveCount(0);
   await readerPage.goto(`/${lang}/account/sudo`);
   const token = await readerPage.locator('form[method="post"] input[name="_csrf"]').first().inputValue();
   for (const path of ['/admin/news', `/admin/pages/${key}/en`]) {
     const denied = await readerPage.request.post(path, {
       form: {
         _csrf: token, action: 'schedule', slug: key, title: 'Launch', body: 'Launch details',
         title_pl: 'Publikacja', body_pl: 'Szczegóły publikacji',
         schedule_at: '2030-05-10T12:00:00Z', schedule_until: '2030-05-10T13:00:00Z',
       },
       headers: {origin: new URL(readerPage.url()).origin},
       maxRedirects: 0,
     });
     expect(denied.status()).toBe(403);
   }
 } finally {
   await reader.close();
 }

 expect((await page.goto('/admin')).status()).toBe(200);
 await expect(page.locator('main nav a[href="/admin/news"]')).toHaveText(lang === 'pl' ? 'Aktualności' : 'News');
 const pagesLink = page.locator('main nav a[href="/admin/pages"]');
 await expect(pagesLink).toHaveText(lang === 'pl' ? 'Strony' : 'Pages');
 await pagesLink.click();
 await expect(page).toHaveURL(/\/admin\/pages$/);
 for (const locale of ['en', 'pl']) {
   expect((await page.goto(`/admin/pages/${key}/${locale}`)).status()).toBe(200);
   await submit(page, 'main form:has([name="title"])', {reason: 'Save publication fixture', title: `${locale.toUpperCase()} pages ${key}`, body: 'Launch details'});
   await expect(page).toHaveURL(/\/admin\/pages(?:#main)?$/);
 }
 await page.goto('/admin');
 await page.locator('main nav a[href="/admin/news"]').click();
 await expect(page).toHaveURL(/\/admin\/news$/);
 await page.locator('main a[href^="/admin/news/create"]').click();
 const newsForm = 'main form:has([name="slug"])';
 const pageForm = 'main form:has([name="schedule_at"])';
 const newsFields = {
   slug: key, title: `EN news ${key}`, body: 'Launch announcement',
   title_pl: `PL news ${key}`, body_pl: 'Ogłoszenie',
 };
 await expect(page.locator(newsForm).locator(schedule)).toHaveText(lang === 'pl' ? 'Zaplanuj w obu językach' : 'Schedule both languages');
 await assertEditorialShell(page, lang);
 for (const [schedule_at, schedule_until] of [
   ['2030-05-10T12:00:00+25:00', ''],
   ['2030-05-10T12:00:00+02:00', '2030-05-10T09:00:00Z'],
 ]) {
   const refusal = await scheduleForm(page, newsForm, {...newsFields, schedule_at, schedule_until}, 422);
   const markup = await refusal.text();
   expect(markup).toContain(lang === 'pl' ? 'Uzupełnij obie wersje językowe' : 'Complete both editions');
   expect(markup).toContain(`/admin/news/create?lang=${lang}`);
 }
 await page.goto(`/admin/pages/${key}/en`);
 const invalidPage = await scheduleForm(page, pageForm, {schedule_at: '2030-05-10T12:00:00', schedule_until: ''}, 422);
 expect(await invalidPage.text()).toContain(lang === 'pl' ? 'Podaj poprawny czas publikacji' : 'Enter a valid publication time');
 await page.goto(`/admin/news/create?lang=${lang}`);
 const starts = Date.now() + 30_000;
 const ends = starts + 18_000;
 const window = {
   schedule_at: new Date(starts + 2 * 3_600_000).toISOString().replace('Z', '+02:00'),
   schedule_until: new Date(ends).toISOString(),
 };
 await scheduleForm(page, newsForm, {...newsFields, ...window});
 await expect(page).toHaveURL(/\/admin\/news\/[a-f0-9-]+\/edit/);
 expect(new URL(page.url()).searchParams.get('lang')).toBe(lang);
 const newsEdit = new URL(page.url()).pathname;
 await page.goto(`/admin/pages/${key}/en`);
 await expect(page.locator(pageForm).locator(schedule)).toHaveText(lang === 'pl' ? 'Zaplanuj w obu językach' : 'Schedule both languages');
 await assertEditorialShell(page, lang);
 await scheduleForm(page, pageForm, window);
 await expect(page).toHaveURL(/\/admin\/pages(?:#main)?$/);
 await expectPublic(page, key, 404);

 const queued = lang === 'pl' ? 'Zaplanowano' : 'Scheduled';
 const expired = lang === 'pl' ? 'Wygasło' : 'Expired';
 await expect(page.locator('main li').filter({hasText: key}).filter({hasText: queued})).toHaveCount(2);
 await page.goto(`/admin/news?lang=${lang}`);
 const newsRow = page.locator('main li').filter({has: page.locator(`a[href^="${newsEdit}"]`)});
 await expect(newsRow.locator('div', {hasText: queued})).toHaveCount(2);
 await assertEditorialShell(page, lang);

 await expect.poll(async () => (await page.request.get(`/en/pages/${key}`)).status(), {timeout: 45_000}).toBe(200);
 await expectPublic(page, key, 200);
 await page.reload();
 await expect(newsRow).toContainText(lang === 'pl' ? 'Opublikowano' : 'Published');
 const publicList = await page.request.get(`/${lang}/news`);
 expect(await publicList.text()).toContain(`/${lang}/news/${key}`);
 await expect.poll(async () => (await page.request.get(`/en/pages/${key}`)).status(), {timeout: 30_000}).toBe(404);
 await expectPublic(page, key, 404);
 const expiredList = await page.request.get(`/${lang}/news`);
 expect(await expiredList.text()).not.toContain(`/${lang}/news/${key}`);
 await page.reload();
 await expect(newsRow.locator('div', {hasText: expired})).toHaveCount(2);
 await page.goto('/admin/pages');
 await expect(page.locator('main li').filter({hasText: key}).filter({hasText: expired})).toHaveCount(2);

 const earlier = new Date(starts - 60_000).toISOString();
 await page.goto(`${newsEdit}?lang=${lang}`);
 await submit(page, newsForm, {reason: 'Save publication fixture', published_at: earlier, translation_published_at: earlier});
 await expect(page).toHaveURL(new RegExp(`${newsEdit}\\?lang=${lang}$`));
 await page.goto(`/admin/pages/${key}/en`);
 await submit(page, 'main form:has([name="title"])', {reason: 'Save publication fixture', published_at: earlier});
 await expect(page).toHaveURL(/\/admin\/pages(?:#main)?$/);
 await expectPublic(page, key, 404);
});
