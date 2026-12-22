import { randomUUID } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { expect, test } from '../fixtures.mjs';
import { isolatedClientSourceHeaders, mailLink, seedPasswordRange, submit } from '../helpers.mjs';
import { messages } from '../public-depth-helpers.mjs';
import { query } from '../staff-rbac-helpers.mjs';
import { escapeRegex } from '../regex.mjs';
import { heading, openPage, quality, refusal, ui } from './checks.mjs';

const draftDirectory = new URL('../../crates/content/src/pages/legal/drafts/', import.meta.url);
const draftNotice = 'DRAFT - requires legal review';
const draftSignatures = [draftNotice, '[OPERATOR NAME/ADDRESS]', '{{LEGAL CONTACT}}', '{{PRIVACY CONTACT}}'];
const documents = [
  { name: 'terms', slug: 'terms-of-service' },
  { name: 'privacy', slug: 'privacy-policy' },
  { name: 'cookies', slug: 'cookie-policy' },
  { name: 'bazaar', slug: 'bazaar' },
  { name: 'virtual-currency-refunds', slug: 'virtual-currency-refunds' },
];

function draft(name, lang) {
  const filename = `${name}.${lang}.md`;
  const source = readFileSync(new URL(filename, draftDirectory), 'utf8');
  const [title, ...paragraphs] = source.trim().split('\n\n');
  const clause = paragraphs.find(part => !part.startsWith('*') && !part.startsWith('#'));
  expect(title, filename).toMatch(/^# \S/);
  expect(source, filename).toContain(draftNotice);
  expect(clause, filename).toBeTruthy();
  return { filename, title: title.slice(2), body: paragraphs.join('\n\n'), clause };
}

test('launch drafts stay out of public legal routes, static assets and published snapshots', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const drafts = documents.map(({ name }) => draft(name, lang));
  const signatures = [...draftSignatures, ...drafts.map(({ clause }) => clause)];
  const published = await query(
    `SELECT p.slug, e.title, e.body, concat_ws(' ', v.version, e.legal_effective_date) AS edition
       FROM pages p JOIN editorial_pages e ON e.page_id=p.id
       JOIN page_legal_versions v ON (v.page_id,v.locale,v.version)=(p.id,e.locale,e.legal_version)
       AND v.content->>'body'=e.body AND v.content->>'title'=e.title
       WHERE e.locale=$1 AND e.published_at<=now() AND e.legal_effective_date IS NOT NULL
         AND p.slug=ANY($2::text[]) ORDER BY p.slug`,
    [lang, documents.map(({ slug }) => slug)],
  );
  expect(published.map(({ slug }) => slug)).toEqual(['cookie-policy', 'privacy-policy', 'terms-of-service']);
  expect(await query(
    `SELECT v.version FROM page_legal_versions v
       WHERE v.locale=$1 AND EXISTS (
         SELECT FROM unnest($2::text[]) AS signature WHERE strpos(v.content->>'body',signature)>0
       )`,
    [lang, signatures],
  )).toEqual([]);

  for (const [index, { name, slug }] of documents.entries()) {
    const edition = published.find(row => row.slug === slug);
    for (const suffix of [`legal/${name}`, `pages/${slug}`]) {
      const path = `/${lang}/${suffix}`;
      const visibleEdition = suffix.startsWith('legal/') ? edition : undefined;
      const response = await openPage(page, lang, path, visibleEdition ? 200 : 404);
      const body = await response.text();
      for (const signature of signatures) expect.soft(body, path).not.toContain(signature);
      if (visibleEdition) {
        await heading(page, visibleEdition.title);
        await expect(page.getByRole('main').getByText(visibleEdition.edition, { exact: true })).toBeVisible();
        await expect(page.locator('main article').getByRole('heading', { level: 2 }).first()).toBeVisible();
        for (const signature of signatures) expect.soft(visibleEdition.body, slug).not.toContain(signature);
      } else if (suffix.startsWith('pages/') && !edition) {
        await heading(page, messages('templates/pages', lang).unavailable);
        await expect(page.locator('main article')).toBeEmpty();
      } else {
        await refusal(page, lang, 404);
      }
    }

    const path = `/static/legal/drafts/${drafts[index].filename}`;
    const response = await page.request.get(path, { maxRedirects: 0 });
    expect.soft(response.status(), path).toBe(404);
    const body = await response.text();
    for (const signature of signatures) expect.soft(body, path).not.toContain(signature);
  }

  const search = messages('crates/web/src/search', lang);
  await openPage(page, lang, `/${lang}/search?${new URLSearchParams({ q: 'legal review', kind: 'pages' })}`);
  await heading(page, search.title);
  await expect(page.getByRole('main')).toContainText(search.empty);
  await expect(page.getByRole('article')).toHaveCount(0);
});

test('signup fails with draft terms and records only the restored published editions', async ({ page }, info) => {
  test.setTimeout(240_000);
  const lang = info.project.metadata.locale;
  const words = ui(lang);
  const registerPath = `/${lang}/register`;
  const termsPath = `/${lang}/legal/terms`;
  const email = `public-legal-${randomUUID()}@local.test`;
  const pass = await seedPasswordRange('signup');
  const editions = await query(
    `SELECT p.slug, e.page_id, e.title, e.body, e.published_at::text, e.legal_version AS version
       FROM pages p JOIN editorial_pages e ON e.page_id=p.id
       WHERE p.slug IN ('terms-of-service','privacy-policy') AND e.locale=$1
         AND e.published_at<=now() ORDER BY p.slug`,
    [lang],
  );
  expect(editions.map(({ slug }) => slug)).toEqual(['privacy-policy', 'terms-of-service']);
  const [privacy, terms] = editions;
  await page.setExtraHTTPHeaders(isolatedClientSourceHeaders());
  await openPage(page, lang, registerPath);
  await heading(page, words['register-title']);
  await expect(page.locator('main input[name=terms]')).toHaveValue(terms.version);
  await expect(page.locator('main input[name=privacy]')).toHaveValue(privacy.version);

  async function submitSignup() {
    const selector = 'main form[action$="/register"]';
    const form = page.locator(selector);
    const world = form.locator('select[name=world]');
    if (await world.count()) {
      await world.selectOption({ label: 'Local Bazaar World' });
      await form.locator('select[name=sex]').selectOption('Female');
      await form.locator('select[name=vocation]').selectOption('Knight');
    }
    await submit(page, selector, { email, password: pass, password_confirmation: pass, terms: true, privacy: true });
  }

  // Keep the original form open to exercise the server's publication check on submit.
  // Replace only the mutable projection in this disposable database.
  const launch = draft('terms', lang);
  const changed = await query(
    `UPDATE editorial_pages SET title=$3, body=$4, published_at=NULL
       WHERE page_id=$1 AND locale=$2 AND published_at=$5::timestamptz
       RETURNING title, published_at`,
    [terms.page_id, lang, launch.title, launch.body, terms.published_at],
  );
  async function expectPaused(screen) {
    await heading(screen, words['register-paused-title']);
    await expect(screen.getByRole('main')).toContainText(words['register-paused-description']);
    await expect(screen.locator('main form')).toHaveCount(0);
  }

  try {
    expect(changed).toEqual([{ title: launch.title, published_at: null }]);
    const reader = await page.context().newPage();
    try {
      const response = await openPage(reader, lang, termsPath);
      for (const signature of [draftNotice, launch.clause]) {
        expect(await response.text()).not.toContain(signature);
      }
      await heading(reader, words['shell-terms']);
      await expect(reader.getByRole('status')).toHaveText(messages('templates/pages', lang)['not-published']);
      await expect(reader.locator('main article')).toBeEmpty();
      await openPage(reader, lang, registerPath, 503);
      await expectPaused(reader);
    } finally {
      await reader.close();
    }

    const [refused] = await Promise.all([
      page.waitForResponse(reply => reply.request().method() === 'POST'
        && reply.request().isNavigationRequest() && new URL(reply.url()).pathname === registerPath,
      { timeout: 90_000 }),
      submitSignup(),
    ]);
    expect(refused.status()).toBe(503);
    expect(refused.headers()['cache-control']).toContain('no-store');
    await expect(page).toHaveURL(registerPath);
    await expectPaused(page);
    await quality(page, lang);
    expect(await query('SELECT id FROM accounts WHERE email=$1', [email])).toEqual([]);
    const mail = await page.request.get('/__mail');
    expect((await mail.json()).filter(message => message.to.includes(email))).toEqual([]);
  } finally {
    expect(await query(
      `UPDATE editorial_pages SET title=$3, body=$4, published_at=$5::timestamptz
         WHERE page_id=$1 AND locale=$2 AND published_at IS NULL AND title=$6 AND body=$7
         RETURNING legal_version AS version`,
      [terms.page_id, lang, terms.title, terms.body, terms.published_at, launch.title, launch.body],
    )).toEqual([{ version: terms.version }]);
  }

  await openPage(page, lang, registerPath);
  await page.locator(`main a[href="${termsPath}"]`).click();
  await expect(page).toHaveURL(termsPath);
  await heading(page, terms.title);
  await quality(page, lang);
  await page.goto(registerPath);
  await submitSignup();
  await expect(page).toHaveURL(`${registerPath}/check-inbox`, { timeout: 90_000 });
  await expect(page.getByRole('main').getByRole('status')).toHaveText(words['verify-inbox']);
  await quality(page, lang);
  const origin = new URL(page.url()).origin;
  const verify = await mailLink(page, email,
    new RegExp(`${escapeRegex(origin)}/${lang}/verify-email\\?token=[a-f0-9]+`));
  expect(new URL(verify).pathname).toBe(`/${lang}/verify-email`);
  await openPage(page, lang, verify);
  await heading(page, words['verify-title']);
  await expect(page.getByRole('main').getByRole('button', {
    name: lang === 'pl' ? 'Potwierdź adres e-mail' : 'Verify e-mail address',
    exact: true,
  })).toBeEnabled();

  expect(await query(
    `SELECT c.document_kind, v.version, v.locale, p.slug
       FROM account_consents c JOIN accounts a ON a.id=c.account_id
       JOIN page_legal_versions v
         ON (v.page_id,v.locale,v.version)=(c.legal_page_id,c.legal_locale,c.document_version)
       JOIN pages p ON p.id=v.page_id
       WHERE a.email=$1 AND v.content->>'body' NOT LIKE $2 ORDER BY c.document_kind`,
    [email, `%${draftNotice}%`],
  )).toEqual([
    { document_kind: 'privacy', version: privacy.version, locale: lang, slug: privacy.slug },
    { document_kind: 'terms', version: terms.version, locale: lang, slug: terms.slug },
  ]);
});
