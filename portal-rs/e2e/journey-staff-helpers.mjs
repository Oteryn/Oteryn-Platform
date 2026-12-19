import { staffLogin } from './staff-login.mjs';
import { spawnSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import * as OTPAuth from 'otpauth';
import { expect } from '@playwright/test';
import { action, loginWithRecoveryCode, membership, query } from './staff-rbac-helpers.mjs';
import { login, password, submit } from './helpers.mjs';
import { fixtureDatabase, fixtureProcessEnv } from './staff-fixture-database.mjs';
import { gamePost, publishFixturePortfolio } from './game-sim-helpers.mjs';

export function actorContext(browser, info) {
  return browser.newContext({
    baseURL: info.project.use.baseURL,
    locale: info.project.metadata.locale,
    viewport: info.project.use.viewport,
  });
}

export function portalCommand(args) {
  const binary = process.env.PORTAL_E2E_BINARY
    || new URL('../target/debug/oteryn-portal', import.meta.url).pathname;
  return spawnSync(binary, args, {
    env: fixtureProcessEnv(),
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'ignore'],
  });
}

export async function signInWithMfa(page, lang, credentials, checkInvalidPassword = false) {
  await login(page, lang, credentials);
  await expect(page).toHaveURL(new RegExp(`/${lang}/$`));
  const protectedPage = await page.request.get('/admin', { headers: { 'Accept-Language': lang } });
  expect(protectedPage.status()).toBe(403);
  const required = lang === 'pl'
    ? 'Wymagane uwierzytelnianie wieloskładnikowe' : 'Multi-factor authentication required';
  expect((await protectedPage.text()).includes(required), required).toBe(true);
  await open(page, `/${lang}/mfa`);
  const enrollment = 'main form[action$="/mfa/enroll"]';
  if (checkInvalidPassword) {
    await submit(page, enrollment, { password: 'Invalid fixture password!' });
    await expect(page.locator('main [role=alert]')).toContainText(lang === 'pl'
      ? 'Nie udało się zweryfikować żądania.' : 'The request could not be verified.');
  }
  await submit(page, enrollment, { password: credentials.password });
  const confirmation = 'main form[action$="/mfa/confirm"]';
  await expect(page.locator(confirmation)).toBeVisible();
  credentials.totpSecret = (await page.locator('main .op-prose').innerText()).trim();
  const authenticator = new OTPAuth.TOTP({
    secret: credentials.totpSecret, algorithm: 'SHA1', digits: 6, period: 30,
  });
  await submit(page, confirmation, { password: credentials.password, code: authenticator.generate() });
  const recovery = page.locator('main textarea[readonly]').first();
  await expect(recovery).toBeVisible();
  const codes = await page.locator('main textarea[readonly]').allTextContents();
  expect(codes.length).toBeGreaterThan(1);
  await loginWithRecoveryCode(page, lang, credentials, codes[0]);
  await expect(page).toHaveURL(new RegExp(`/${lang}/$`));
  return codes[1];
}

export async function staffActor(browser, info, admin, roles, contexts) {
  const context = await actorContext(browser, info);
  contexts.push(context);
  const page = await context.newPage();
  const lang = info.project.metadata.locale;
  const credentials = { email: `staff-${randomUUID()}@example.invalid`, password: password() };
  const seeded = portalCommand(['seed', 'account', JSON.stringify({ ...credentials, locale: lang })]);
  expect(seeded.status, 'the harness creates a verified fixture account').toBe(0);
  const { accountId: id } = JSON.parse(seeded.stdout);
  if (admin) {
    for (const role of roles) await membership(admin, id, role, 'grant');
  } else {
    // Same disposable first-staff fixture as isolatedAdmin and admin.spec.
    await query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'", [id]);
  }
  return { id, page, credentials };
}

export async function open(page, path) {
  expect((await page.goto(path, { waitUntil: 'domcontentloaded' })).status(), path).toBe(200);
}

export async function responseForForm(page, locator, values, identity = page, button) {
  const form = page.locator(locator).first();
  const target = new URL(await form.getAttribute('action') || page.url(), page.url());
  const fields = await form.evaluate(node => Object.fromEntries(new FormData(node)));
  if (button) fields.action = button;
  if (identity !== page) {
    delete fields._csrf;
    const token = await identity.locator('input[name="_csrf"]').first().inputValue();
    fields._csrf = token;
  }
  return identity.request.post(target.href, {
    form: { ...fields, ...values },
    headers: { origin: target.origin },
    maxRedirects: 0,
  });
}

export async function denied(page, locator, values, player, anonymous, button) {
  const wrong = await responseForForm(page, locator, values, player, button);
  expect(wrong.status()).toBe(403);
  const locale = await page.locator('html').getAttribute('lang');
  await open(anonymous, `/${locale}/login`);
  const guest = await responseForForm(page, locator, values, anonymous, button);
  expect(guest.status()).toBe(303);
  expect(guest.headers().location).toBe(staffLogin('POST', '/admin'));
}

const legalPolicies = [
  ['terms-of-service', 'terms', 'Journey terms', 'Regulamin wyprawy'],
  ['privacy-policy', 'privacy', 'Journey privacy policy', 'Polityka prywatności wyprawy'],
  ['cookie-policy', 'cookies', 'Journey cookie policy', 'Polityka plików cookie wyprawy'],
];

export async function seedPartyCharacter(account) {
  const { character, name, world } = await publishFixturePortfolio(account);
  const baseline = await query(`INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,
    character_revision,from_projection_revision,to_projection_revision,projection_epoch,recovery_generation)
    SELECT $1,$2,$3,1,1,s.projection_revision::numeric,s.projection_epoch::numeric,1
    FROM account_character_snapshots s WHERE s.account_id=$2 AND NOT s.invalid
    RETURNING character_id`, [character, account, world]);
  expect(baseline).toEqual([{ character_id: character }]);

  const [{ epoch }] = await query('SELECT COALESCE(highest_epoch,1)::text AS epoch FROM public_projection_state WHERE id=1');
  const evidence = { contract_version: 1, source_authority: process.env.PORTAL_PUBLIC_PROJECTIONS_AUTHORITY, projection_epoch: epoch };
  const now = () => String(Math.floor(Date.now() / 1000));
  const snapshot = await gamePost('/internal/v1/game-public/character-profile', {
    ...evidence, operation: 'PublishCharacterProfileV1', character_id: character,
    projection_revision: '1', source_observed_at: now(),
    profile: [{ world_id: world, name, vocation: 4, level: '100', guild: [], guild_visible: false }],
  }, 'panel-public-projections');
  expect(snapshot.status, 'party character profile publication').toBe(200);

  const refresh = async () => {
    await publishFixturePortfolio(account, character, world);
    const observed = now();
    const watermark = await gamePost('/internal/v1/game-public/watermark', {
      ...evidence, operation: 'PublishPublicProjectionWatermarkV1', family: 'character_profile',
      complete_through: observed, observed_at: observed,
    }, 'panel-public-projections');
    expect(watermark.status, 'party character profile watermark').toBe(200);
  };
  return { character, refresh };
}

export async function publishEditorial(editor, visitor, player, lang, evidence) {
  const key = `staff-${randomUUID()}`;
  const database = fixtureDatabase().href;
  const preserved = await query(`
    SELECT to_jsonb(e) AS publication
      FROM editorial_pages e JOIN pages p ON p.id=e.page_id
     WHERE p.slug=ANY($1::text[]) AND e.locale IN ('en','pl')
  `, [legalPolicies.map(([slug]) => slug)], database);
  expect(preserved).toHaveLength(2 * legalPolicies.length);
  try {
    await publishEditorialFixtures(editor, visitor, player, lang, evidence, key);
  } finally {
    // A published guide makes the otherwise cold Wiki index available to every
    // later spec sharing this project database. Retain its revision and audit
    // history, but remove the publication state owned by this journey fixture.
    await query(`
      UPDATE wiki_guides g
         SET status='archived', published_at=NULL
       WHERE g.id IN (
         SELECT guide_id FROM wiki_revisions WHERE slug=$1
       ) AND g.status<>'archived'
    `, [key], database);
    // Restore the editions ordinary registration requires. Keep audit and version history.
    await query(`
      UPDATE editorial_pages e
         SET title=prior.title, body=prior.body, published_at=prior.published_at,
             legal_version=prior.legal_version, legal_effective_date=prior.legal_effective_date,
             revision=prior.revision, source_revision=prior.source_revision, updated_at=prior.updated_at
        FROM jsonb_populate_recordset(NULL::editorial_pages,$1::jsonb) AS prior
       WHERE e.page_id=prior.page_id AND e.locale=prior.locale AND e.legal_version=$2
    `, [JSON.stringify(preserved.map(row => row.publication)), key], database);
  }
}

async function publishEditorialFixtures(editor, visitor, player, lang, evidence, key) {
  const now = Date.now();
  const date = new Date(now - 60_000).toISOString();
  const translated = {
    en: { news: 'Journey dispatch', event: 'Journey gathering', wiki: 'Journey guide', body: 'Published by the staff journey.' },
    pl: { news: 'Wiadomości z wyprawy', event: 'Spotkanie podróżników', wiki: 'Poradnik wyprawy', body: 'Treść opublikowana przez redakcję.' },
  };
  const { en, pl } = translated;

  await open(editor, '/admin/news');
  await editor.locator('main a[href^="/admin/news/create"]').click();
  const news = {
    reason: 'Publish staff journey news',
    slug: key, title: en.news, body: en.body, published_at: date,
    title_pl: pl.news, body_pl: pl.body, translation_published_at: date,
  };
  await denied(editor, 'main form', news, player, visitor);
  expect((await responseForForm(editor, 'main form', { ...news, slug: 'not a slug' })).status()).toBe(422);
  await submit(editor, 'main form', news);
  // The news form posts with the staff language, which the redirect keeps.
  await expect(editor).toHaveURL(new RegExp(`/admin/news/[a-f0-9-]+/edit\\?lang=${lang}$`));
  evidence.push(['cms.news_created', new URL(editor.url()).pathname.split('/')[3]]);

  await open(editor, '/admin/events');
  await editor.locator('main a[href="/admin/events/create"]').click();
  const eventFields = {
    starts_at: new Date(now - 3_600_000).toISOString().slice(0, 16),
    ends_at: new Date(now + 86_400_000).toISOString().slice(0, 16),
    en_title: en.event, en_slug: key, en_summary: en.body, en_body: en.body,
    pl_title: pl.event, pl_slug: key, pl_summary: pl.body, pl_body: pl.body,
    reason: lang === 'pl' ? 'Utworzenie wydarzenia redakcyjnego' : 'Create an editorial event',
  };
  await denied(editor, 'main form', eventFields, player, visitor);
  expect((await responseForForm(editor, 'main form', { ...eventFields, ends_at: eventFields.starts_at })).status()).toBe(422);
  await submit(editor, 'main form', eventFields);
  await expect(editor).toHaveURL(/\/admin\/events\/[a-f0-9-]+\/edit$/);
  const event = new URL(editor.url()).pathname.split('/')[3];
  await action(editor, 'main form[action$="/status"]', {
    status: 'published',
    reason: lang === 'pl' ? 'Publikacja wydarzenia redakcyjnego' : 'Publish an editorial event',
  });
  await expect(editor.locator('main')).toContainText(lang === 'pl' ? 'Opublikowane' : 'Published');
  evidence.push(['events.event_created', event], ['events.status_changed', event]);

  await open(editor, '/admin/wiki');
  await editor.locator('main a[href^="/admin/wiki/articles/create?lang="]').click();
  const wiki = {
    en_title: en.wiki, en_slug: key, en_summary: en.body, en_markdown: en.body,
    pl_title: pl.wiki, pl_slug: key, pl_summary: pl.body, pl_markdown: pl.body,
    note: 'Create bilingual guide for the staff journey',
  };
  await denied(editor, 'main form', wiki, player, visitor);
  expect((await responseForForm(editor, 'main form', { ...wiki, en_slug: 'not a slug' })).status()).toBe(422);
  await submit(editor, 'main form', wiki);
  await expect(editor).toHaveURL(/\/admin\/wiki\/articles\/[a-f0-9-]+\/edit\?lang=(?:en|pl)$/);
  const guide = new URL(editor.url()).pathname.split('/')[4];
  await submit(editor, 'main form[action*="/submit-review?lang="]', { reason: 'Review staff journey guide' });
  await submit(editor, 'main form[action*="/publish?lang="]', { reason: 'Publish staff journey guide' });
  await expect(editor.locator('main form[action*="/unpublish?lang="]')).toBeVisible();
  evidence.push(['wiki.created', guide], ['wiki.submit-review', guide], ['wiki.publish', guide]);

  for (const [slug, , enTitle, plTitle] of legalPolicies) {
    for (const [locale, title] of [['en', enTitle], ['pl', plTitle]]) {
      await open(editor, '/admin/pages');
      const form = editor.locator('main form[method=get]');
      await form.locator('[name=slug]').fill(slug);
      await form.locator('[name=locale]').selectOption(locale);
      await form.locator('button').click();
      await expect(editor).toHaveURL(new RegExp(`/admin/pages/${slug}/${locale}$`));
      const edit = editor.locator('main form[method=post]');
      const fields = {
        reason: 'Publish staff journey legal fixture',
        title, body: translated[locale].body, published_at: date,
        legal_version: key, legal_effective_date: date.slice(0, 10),
      };
      if (locale === 'en') {
        await denied(editor, 'main form[method=post]', fields, player, visitor, 'save');
        expect((await responseForForm(editor, 'main form[method=post]', {
          ...fields, legal_version: '',
        }, editor, 'save')).status()).toBe(400);
      }
      for (const [name, value] of Object.entries(fields)) await edit.locator(`[name=${name}]`).fill(value);
      await submit(editor, 'main form[method=post]');
      await expect(editor).toHaveURL(/\/admin\/pages$/);
      await editor.locator(`main a[href="/admin/pages/${slug}/${locale}"]`).click();
      await expect(edit.locator('[name=title]')).toHaveValue(title);
    }
    evidence.push(['cms.page.saved', slug]);
  }

  for (const locale of [lang, lang === 'pl' ? 'en' : 'pl']) {
    const start = `/${locale}/start`;
    const copy = translated[locale];
    const verify = async heading => {
      await expect(visitor.locator('html')).toHaveAttribute('lang', locale);
      await expect(visitor.locator('main')).toContainText(heading);
      await expect(visitor.locator('main')).toContainText(copy.body);
    };

    for (const [section, route, title] of [
      ['news', `news/${key}`, copy.news],
      ['events', `events/${key}`, copy.event],
    ]) {
      await open(visitor, start);
      await visitor.locator(`footer a[href="/${locale}/${section}"]`).click();
      await visitor.locator(`main a[href="/${locale}/${route}"]`).click();
      await verify(title);
    }

    await open(visitor, start);
    const wikiIndex = `/${locale}/wiki`;
    expect((await visitor.request.get(`${wikiIndex}?kind=items`)).status()).toBe(503);
    const indexResponse = visitor.waitForResponse(response =>
      response.request().isNavigationRequest() && new URL(response.url()).pathname === wikiIndex);
    await visitor.locator(`footer a[href="${wikiIndex}"]`).click();
    expect((await indexResponse).status()).toBe(200);
    await visitor.locator(`main a[href="/${locale}/wiki/articles/${key}"]`).click();
    await verify(copy.wiki);

    for (const [, policy, english, polish] of legalPolicies) {
      const path = `/${locale}/legal/${policy}`;
      if (policy === 'cookies') await open(visitor, path);
      else {
        await open(visitor, start);
        await visitor.locator(`footer a[href="${path}"]`).click();
      }
      await verify(locale === 'pl' ? polish : english);
    }
    if (locale === lang) {
      await open(visitor, start);
      const alternate = lang === 'pl' ? 'en' : 'pl';
      await visitor.locator(`footer a[hreflang="${alternate}"]`).click();
      await expect(visitor.locator('html')).toHaveAttribute('lang', alternate);
    }
  }
}
