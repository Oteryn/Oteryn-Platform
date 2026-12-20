import { expect, test } from '@playwright/test';
import { Secret, TOTP } from 'otpauth';
import { setTimeout as delay } from 'node:timers/promises';
import { ActorSessionLost, capture, crawl, save, summary } from './audit.mjs';
import {
  fill, goto, origin, password, protectContext, ready, submit, unique,
} from './helpers.mjs';

test.beforeAll(ready);
test.beforeEach(async ({ context }) => protectContext(context));

const text = {
  pl: {
    inbox: 'Sprawdź skrzynkę odbiorczą. Jeśli możemy wysłać wiadomość, znajdziesz w niej dalsze kroki.',
    badRegistration: 'Popraw poniższe pola.',
    invalidName: 'Sprawdź reguły imion i wybierz prawidłowy świat, płeć oraz profesję przed ponownym wysłaniem.',
    reserved: 'To imię jest zastrzeżone. Wybierz inne.',
    unavailable: 'Tworzenie postaci jest chwilowo niedostępne.',
    pending: 'Trwa przetwarzanie prośby. Bez wyniku z gry rezultat pozostaje nieznany.',
    created: 'Gra potwierdziła utworzenie postaci.',
  },
  en: {
    inbox: 'Check your inbox for an e-mail with the next steps.',
    badRegistration: 'Please correct the fields below.',
    invalidName: 'Check the name rules and choose a valid world, sex and vocation before submitting again.',
    reserved: 'This character name is reserved. Choose another name.',
    unavailable: 'Character creation is temporarily unavailable.',
    pending: 'Your request is being processed. Without a result from Game, its outcome is still unknown.',
    created: 'Game confirmed that your character was created.',
  },
};

function playerAccount() {
  return { email: `sim-visual-${unique()}-1@example.test`, password: password() };
}

async function register(page, lang, account, info) {
  const path = `/${lang}/register`;
  expect((await goto(page, path)).status()).toBe(200);
  const form = page.locator('main form');
  const values = {
    email: account.email, password: account.password, password_confirmation: account.password,
    terms: true, privacy: true,
  };
  const character = form.locator('[name=character_name]');
  if (await character.count()) {
    Object.assign(values, { character_name: characterName(), ...await characterChoices(form) });
  }
  async function send(fields, invalid = false) {
    for (const wait of [0, 65_000, 120_000]) {
      if (wait) {
        await delay(wait);
        await ready();
        expect((await goto(page, path)).status()).toBe(200);
      }
      let challengeStatus;
      const observe = response => {
        if (new URL(response.url()).pathname === '/register/abuse/challenge') challengeStatus = response.status();
      };
      page.on('response', observe);
      let posted;
      try {
        [posted] = await Promise.all([
          page.waitForResponse(response => response.url() === origin + path
            && response.request().method() === 'POST', { timeout: 100_000 }),
          page.waitForEvent('framenavigated', {
            predicate: frame => frame === page.mainFrame(), timeout: 100_000,
          }),
          submit(form, fields),
        ]);
      } finally {
        page.off('response', observe);
      }
      const http = posted.status();
      if (http === 429 || (!invalid && http === 422 && challengeStatus === 429)) continue;
      await page.waitForLoadState('domcontentloaded');
      if (http >= 500 || (!invalid && http !== 303)) {
        const notice = await page.locator('main h1, main [role=alert], main [role=status]')
          .allTextContents();
        await save(info, 'registration-result.json', { http, challengeStatus, notice });
        await capture(page, info, 'form-states', '/registration-unavailable', { states: false });
      }
      return http;
    }
    throw new Error('Registration remained rate-limited after backoff');
  }
  await submit(form, { ...values, email: 'bad-address' });
  expect(await form.locator('[name=email]').evaluate(el => el.validity.typeMismatch)).toBe(true);
  await expect(page.locator('main h1 + [role=alert]')).toHaveCount(0);
  expect(await send({ ...values, password_confirmation: password() }, true)).toBe(422);
  await expect(page.locator('main h1 + [role=alert]')).toHaveText(text[lang].badRegistration);
  await expect(form.locator('[name=password_confirmation]')).toHaveAttribute('aria-invalid', 'true');
  expect(await send(values)).toBe(303);
  await expect(page).toHaveURL(new RegExp(`/${lang}/register/check-inbox$`));
  await expect(page.locator('main')).toContainText(text[lang].inbox);
}

async function login(page, lang, actor) {
  const [email, password] = ['EMAIL', 'PASSWORD'].map(key => process.env[`STAGING_${actor}_${key}`]);
  if (!email || !password) throw new Error(`Set STAGING_${actor}_EMAIL and STAGING_${actor}_PASSWORD`);
  const path = `/${lang}/login`;
  expect((await goto(page, path)).status()).toBe(200);
  try {
    await submit(page.locator('main form:has([name=password])'), { email, password });
    await expect(page).toHaveURL(url => url.origin === origin
      && [`/${lang}/`, `/${lang}/mfa/challenge`, '/account', '/admin'].includes(url.pathname));
    if (new URL(page.url()).pathname.endsWith('/mfa/challenge')) {
      const secret = process.env[`STAGING_${actor}_TOTP_SECRET`];
      if (!secret) throw new Error('Authenticator provisioning is required');
      if (Date.now() % 30_000 > 25_000) await delay(5_000);
      const code = new TOTP({ secret: Secret.fromBase32(secret) }).generate();
      await submit(page.locator('main form[action$="/mfa/challenge"]'), { code });
      await expect(page).not.toHaveURL(/mfa\/challenge/);
    }
  } catch {
    throw new Error(`Sign-in failed for ${actor}. Check the staging account and its authenticator settings`);
  }
}

test('staff menus and bilingual editorial publication @staff', async ({ page, browser }, info) => {
  const results = [];
  for (const [actor, credentials] of [['content-editor', 'EDITOR'], ['moderator', 'MODERATOR']]) {
    await login(page, 'en', credentials);
    try {
      expect((await goto(page, '/admin?lang=en')).status()).toBe(200);
      for (const language of ['en', 'pl']) {
        const localized = await browser.newContext({
          baseURL: origin, serviceWorkers: 'block', proxy: info.project.use.proxy,
          locale: language === 'pl' ? 'pl-PL' : 'en-GB',
        });
        try {
          await protectContext(localized);
          await localized.addCookies(await page.context().cookies(origin));
          const screen = await localized.newPage();
          for (const width of [1440, 768, 390]) results.push(await crawl(screen, info, actor, language, width));
        } finally {
          await localized.close();
        }
      }
      if (actor === 'content-editor') await editorial(page, info);
    } finally {
      await page.context().clearCookies();
    }
  }
  expect(summary(results)).toEqual([]);
});

test('registration shows inline validation and confirms the inbox handoff', async ({ page }, info) => {
  const lang = info.project.metadata.language;
  await register(page, lang, playerAccount(), info);
  await page.reload({ waitUntil: 'domcontentloaded' });
  await expect(page.locator('main')).toContainText(text[lang].inbox);
  await capture(page, info, 'form-states', '/registration-inbox');
});

test('verified player and character views stay consistent', async ({ page, context }, info) => {
  const lang = info.project.metadata.language;
  const width = info.project.use.viewport.width;
  for (let attempt = 0; attempt < 2; attempt++) {
    try {
      await login(page, lang, 'PLAYER');
      expect((await goto(page, '/account')).status()).toBe(200);
      await expect(page.locator('main')).toContainText(lang === 'pl' ? 'Aktywne' : 'Active');
      const results = [await crawl(page, info, 'player', lang, width)];
      const character = await createCharacter(page, info, lang);
      if (character.state === 'created') {
        results.push(await crawl(page, info, 'player-with-character', lang, width));
      }
      await save(info, 'entities.json', character.matrix);
      expect(summary(results)).toEqual([]);
      return;
    } catch (error) {
      if (!(error instanceof ActorSessionLost) || attempt) throw error;
      info.annotations.push({ type: 'redeploy retry', description: error.message });
      await ready();
      await context.clearCookies();
    }
  }
});

function characterName() {
  const letters = unique().replace(/\d/g, digit => String.fromCharCode(103 + Number(digit)));
  return `Visual ${letters[0].toUpperCase()}${letters.slice(1)}`;
}

async function characterChoices(form) {
  return Object.fromEntries(await Promise.all(['world', 'sex', 'vocation'].map(async name => [
    name, await form.locator(`select[name=${name}] option[value]:not([value=""])`).first().getAttribute('value'),
  ])));
}

async function createCharacter(page, info, lang) {
  const path = `/${lang}/account/characters/new`;
  const response = await goto(page, path);
  const posted = page.locator('main form[method=post]');
  const status = page.getByRole('status');
  if (response.status() === 404) {
    expect(await page.locator(`a[href="${path}"]`).count()).toBe(0);
    return { state: 'unmounted', matrix: { character: 'Character creation route unmounted' } };
  }
  expect([200, 503]).toContain(response.status());
  if (!await posted.count()) {
    await expect(status).toHaveText(text[lang].unavailable);
    return { state: 'unavailable', matrix: { character: 'Game unavailable (localized notice)' } };
  }
  const name = characterName();
  await posted.locator('[name=world] option[value]:not([value=""])').first().waitFor({ state: 'attached' });
  const world = await posted.locator('[name=world] option[value]:not([value=""])').first().getAttribute('value');
  async function send(value) {
    await posted.locator('[name=vocation]').first().check();
    await posted.locator('[name=sex]').first().check();
    await submit(posted, { name: value, world });
  }
  await send('1');
  await expect(status).toHaveText(text[lang].invalidName);
  await send('Admin');
  await expect(status).toHaveText(text[lang].reserved);
  await send(name);
  await expect(page).toHaveURL(/\/account\/characters\/requests\/[^/]+$/);
  await expect(status).toBeVisible();
  await page.reload({ waitUntil: 'domcontentloaded' });
  const result = await status.innerText();
  if (result.includes(text[lang].pending) || result === text[lang].unavailable) {
    await capture(page, info, 'character', '/request-pending');
    return { state: 'pending', matrix: { character: 'Request accepted; no completed Game projection' } };
  }
  await expect(status).toContainText(text[lang].created);
  expect((await goto(page, '/account')).status()).toBe(200);
  await expect(page.locator('main')).toContainText(name, { timeout: 20_000 });
  await goto(page, `/${lang}/characters`);
  await submit(page.locator('main form').first(), { name });
  await expect(page.locator('main h2').filter({ hasText: name })).toBeVisible();
  const levelValue = await page.locator('main dl dd').first().innerText();
  expect(levelValue).toMatch(/^\d+$/);
  return { state: 'created', matrix: { character: 'Account overview and public character search both show the new name',
    level: 'Public character search shows a numeric level' } };
}

async function editorial(staff, info) {
  const path = '/admin/news/create?lang=en';
  const slug = `visual-${unique()}`;
  const time = new Date(Date.now() - 60_000).toISOString();
  const date = time.slice(0, 10);
  const titles = { en: 'Staging visual audit', pl: 'Audyt wyglądu portalu testowego' };
  const body = { en: 'The current visual check uses this test entry.', pl: 'Tego wpisu używa bieżąca kontrola wyglądu.' };
  const reason = 'Check bilingual staging publication';
  const input = { reason, slug, title: titles.en, title_pl: titles.pl, body: body.en,
    body_pl: body.pl, published_at: time, translation_published_at: time };
  await goto(staff, path);
  const form = staff.locator('main form:has([name=title])');
  await fill(form, { ...input, title: '' });
  const [bad] = await Promise.all([
    staff.waitForResponse(response => new URL(response.url()).pathname === '/admin/news'
      && response.request().method() === 'POST'),
    form.locator('button[name=action][value=schedule]').click(),
  ]);
  expect(bad.status()).toBe(422);
  await capture(staff, info, 'editorial', '/invalid-input');
  await expect.soft(staff.locator('main [role=alert]'), 'An editorial validation refusal explains what to fix')
    .toBeVisible({ timeout: 2_000 });
  await goto(staff, path);
  await submit(form, { ...input, published_at: '', translation_published_at: '' });
  await expect(staff).toHaveURL(/\/admin\/news\/[^/]+\/edit/);
  const edit = new URL(staff.url()).pathname + '?lang=en';
  const article = lang => `/${lang}/news/${slug}`;
  const anonymous = await staff.context().browser().newContext({ baseURL: origin, serviceWorkers: 'block',
    proxy: info.project.use.proxy });
  await protectContext(anonymous);
  const publicPage = await anonymous.newPage();
  try {
    expect((await goto(publicPage, article('en'))).status()).toBe(404); // Draft is hidden.
    await goto(staff, edit);
    await fill(form, input);
    await submit(form);
    await expect(form.locator('[name=title]')).toHaveValue(titles.en);
    await staff.reload({ waitUntil: 'domcontentloaded' });
    await expect(form.locator('[name=body_pl]')).toHaveValue(body.pl);
    const matrix = [];
    for (const lang of ['en', 'pl']) {
      expect((await goto(publicPage, article(lang))).status()).toBe(200);
      await expect(publicPage.locator('main h1')).toHaveText(titles[lang]);
      await expect(publicPage.locator('main article')).toHaveText(body[lang]);
      const detailTime = await publicPage.locator('main time').allTextContents();
      await goto(publicPage, `/${lang}/news`);
      await expect(publicPage.locator(`main a[href="${article(lang)}"]`)).toHaveText(titles[lang]);
      const listTime = await publicPage.locator(`main a[href="${article(lang)}"]`).locator('..').locator('time').allTextContents();
      await goto(publicPage, `/${lang}/`);
      const story = publicPage.locator('.hero-story').filter({ hasText: titles[lang] });
      await expect(story.locator('.hero-story-title')).toHaveText(titles[lang]);
      await expect(story.locator('time')).toHaveAttribute('datetime', date);
      await story.locator('summary').click();
      await expect(story).toContainText(body[lang]);
      matrix.push({ locale: lang, edit: 'title/body persisted', list: 'title present',
        detail: 'title/body match', home: 'title/date/body match', listTime, detailTime });
    }
    await save(info, 'editorial-matrix.json', matrix);
  } finally {
    await anonymous.close();
    await goto(staff, edit);
    const remove = staff.locator('main form[action*="/delete"]');
    const deleted = staff.waitForResponse(response => new URL(response.url()).pathname.endsWith('/delete')
      && response.request().method() === 'POST');
    await submit(remove, { reason });
    expect((await deleted).status()).toBe(302);
  }
}
