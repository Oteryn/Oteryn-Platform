import { randomBytes } from 'node:crypto';
import { expect, test } from '../fixtures.mjs';
import { login, mailLink, submit } from '../helpers.mjs';
import { messages } from '../public-depth-helpers.mjs';
import { action, query, seededAccount, seededStaff } from '../staff-rbac-helpers.mjs';
import { escapeRegex } from '../regex.mjs';
import { heading, openPage, quality } from './checks.mjs';

const form = command => `main form:is([action$="/actions/${command}"], [action*="/actions/${command}?"])`;

test('public forum readers see the thread and reply posted by signed-in players', async ({ page, browser }, info) => {
  test.setTimeout(240_000);
  const lang = info.project.metadata.locale;
  const root = `/${lang}/forum`;
  const marker = randomBytes(5).toString('hex');
  const boardName = { pl: `Wyprawy ${marker}`, en: `Expeditions ${marker}` };
  const title = lang === 'pl' ? 'Wyprawa do miasta' : 'Expedition to the city';
  const opening = lang === 'pl' ? 'Zbiórka przy bramie.' : 'Meet at the gate.';
  const reply = lang === 'pl' ? 'Przyniosę zapasy.' : 'I will bring supplies.';
  const contexts = [];

  async function actorPage() {
    const context = await browser.newContext({
      baseURL: info.project.use.baseURL, ignoreHTTPSErrors: true,
      locale: lang, viewport: info.project.use.viewport,
    });
    contexts.push(context);
    return context.newPage();
  }

  async function member(screen, handle) {
    const account = await seededAccount(lang);
    // Meet the real account age rule using only this disposable account.
    await query("UPDATE accounts SET created_at=now()-interval '2 days' WHERE id=$1", [account.id]);
    await login(screen, lang, account);
    await screen.goto(`${root}/preferences`);
    await submit(screen, form('name'), { handle });
    await expect(screen.locator('input[name=handle]')).toHaveValue(handle);
    await quality(screen, lang);
    return account;
  }

  try {
    const staff = await actorPage();
    await seededStaff(staff, lang, 'platform_admin');
    await staff.goto('/admin/forum');
    await action(staff, form('create-board'), {
      name_en: boardName.en, name_pl: boardName.pl, visibility: 'public', position: '100',
    });
    await expect(staff).toHaveURL(url => /^\/admin\/forum\/boards\/[\da-f-]+$/.test(url.pathname));
    const board = new URL(staff.url()).pathname.split('/').at(-1);
    const boardPath = `${root}/boards/${board}`;
    const words = messages('templates/forum', lang);

    await openPage(page, lang, root);
    await heading(page, words.forum);
    await page.getByRole('link', { name: boardName[lang], exact: true }).click();
    await expect(page).toHaveURL(boardPath);
    await heading(page, boardName[lang]);
    await expect(page.getByRole('main')).toContainText(words['no-threads']);
    await expect(page.locator(form('new-thread'))).toHaveCount(0);
    await quality(page, lang);

    const authorPage = await actorPage();
    const authorHandle = `Wayfarer_${marker}`;
    const author = await member(authorPage, authorHandle);
    await openPage(authorPage, lang, boardPath);
    await expect(authorPage.locator(form('new-thread')).getByRole('button')).toHaveText(words.publish);
    await submit(authorPage, form('new-thread'), { title, body: `**${opening}**` });
    await expect(authorPage).toHaveURL(/\/forum\/threads\/[\da-f-]+$/);
    const threadPath = new URL(authorPage.url()).pathname;
    const thread = threadPath.split('/').at(-1);
    await heading(authorPage, title);
    await expect(authorPage.locator('article.forum-post strong')).toHaveText(opening);
    await submit(authorPage, form('subscribe'));
    await expect(authorPage.locator(form('subscribe')).getByRole('button')).toHaveText(words.unsubscribe);

    await page.reload();
    await page.getByRole('link', { name: title, exact: true }).click();
    await expect(page).toHaveURL(threadPath);
    await heading(page, title);
    await expect(page.locator('article.forum-post strong')).toHaveText(opening);
    await expect(page.getByRole('link', { name: authorHandle, exact: true })).toBeVisible();
    await expect(page.locator(form('reply'))).toHaveCount(0);
    await quality(page, lang);

    const responderPage = await actorPage();
    const responderHandle = `Scout_${marker}`;
    const responder = await member(responderPage, responderHandle);
    await openPage(responderPage, lang, threadPath);
    await submit(responderPage, form('reply'), { body: reply });
    await expect(responderPage).toHaveURL(/#post-[\da-f-]+$/);
    const anchor = new URL(responderPage.url()).hash;
    await expect(responderPage.locator(anchor)).toContainText(reply);
    expect(await query(
      'SELECT author_id, position::int, body FROM forum_posts WHERE thread_id=$1 ORDER BY position',
      [thread],
    )).toEqual([
      { author_id: author.id, position: 1, body: `**${opening}**` },
      { author_id: responder.id, position: 2, body: reply },
    ]);

    await page.reload();
    await expect(page.locator(anchor)).toContainText(reply);
    await expect(page.locator(anchor).getByRole('link', { name: responderHandle, exact: true })).toBeVisible();
    await quality(page, lang);

    const notification = new URL(threadPath, page.url());
    const link = await mailLink(page, author.email, new RegExp(escapeRegex(notification.href)), 90_000);
    expect(link).toBe(notification.href);
  } finally {
    await Promise.all(contexts.map(context => context.close()));
  }
});
