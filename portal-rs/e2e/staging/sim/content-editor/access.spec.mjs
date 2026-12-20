import { setTimeout as delay } from 'node:timers/promises';
import {
  expect, get, login, playerAccount, staffLogin, staffOrigin, staging, submitResponse, test, unique,
  verifyPlayer, visit,
} from './helpers.mjs';

const copy = {
  en: {
    news: 'News',
    missing: 'This page is currently unavailable.',
    login: 'Sign in',
    staffLogin: 'Admin panel sign-in',
    inbox: 'Check your inbox for an e-mail with the next steps.',
    mfa: 'Multi-factor authentication required',
  },
  pl: {
    news: 'Aktualności',
    missing: 'Ta strona jest obecnie niedostępna.',
    login: 'Zaloguj się',
    staffLogin: 'Logowanie do panelu administracyjnego',
    inbox: 'Sprawdź skrzynkę odbiorczą. Jeśli możemy wysłać wiadomość, znajdziesz w niej dalsze kroki.',
    mfa: 'Wymagane uwierzytelnianie wieloskładnikowe',
  },
};
const editors = ['/admin/news/create', '/admin/pages', '/admin/wiki/articles/create'];
const staffUrl = path => new URL(path, staffOrigin()).href;
const heading = page => page.getByRole('heading', { level: 1 });

test('anonymous visitor switches news language and finds missing content', async ({ page }, info) => {
  const { locale } = info.project.metadata;
  const other = locale === 'pl' ? 'en' : 'pl';
  await visit(page, `/${locale}/news`);
  await expect(page.locator('html')).toHaveAttribute('lang', locale);
  await expect(heading(page)).toHaveText(copy[locale].news);
  await visit(page, `/${other}/news`);
  await expect(heading(page)).toHaveText(copy[other].news);
  expect((await page.goBack({ waitUntil: 'domcontentloaded' }))?.status()).toBe(200);
  await expect(heading(page)).toHaveText(copy[locale].news);
  await visit(page, `/${locale}/news/Bad--Slug`, 404);
  await visit(page, `/${locale}/pages/missing-${unique()}`, 404);
  expect((await page.reload({ waitUntil: 'domcontentloaded' }))?.status()).toBe(404);
  await expect(heading(page)).toHaveText(copy[locale].missing);
  await visit(page, '/rules');
  await expect(page).toHaveURL(/\/pl\/rules$/);
});

test('anonymous visitor cannot open an editor', async ({ page }, info) => {
  const { locale } = info.project.metadata;
  const split = staffOrigin() !== staging();
  for (const path of editors) {
    if (split) await visit(page, path, 404);
    const response = await get(page.request, path, staffOrigin());
    expect(response.status(), path).toBe(303);
    const signIn = staffLogin('GET', path);
    expect(response.headers().location).toBe(signIn);
    await visit(page, staffUrl(path));
    await expect(page).toHaveURL(staffUrl(signIn));
    const formLanguage = await page.locator('html').getAttribute('lang');
    await expect(heading(page)).toHaveText(copy[formLanguage][split ? 'staffLogin' : 'login']);
    await expect(page.locator('main [name=slug], main [name=en_slug]')).toHaveCount(0);
  }
  await visit(page, `/${locale}/login`);
  await expect(heading(page)).toHaveText(copy[locale].login);
});

async function register(page, locale, account) {
  const since = Date.now() - 1_000;
  const send = () => submitResponse(page, 'main form', {
    ...account, password_confirmation: account.password, terms: true, privacy: true,
  }, 'button[type=submit]', 325_000);
  let response = await send();
  if (response.status() === 429) {
    const seconds = Number(response.headers()['retry-after']);
    expect(seconds, 'Registration retry interval').toBeGreaterThan(0);
    expect(seconds, 'Registration retry interval').toBeLessThanOrEqual(65);
    await delay(seconds * 1_000 + 500);
    await visit(page, `/${locale}/register`);
    response = await send();
  }
  expect(response.status(), 'Registration response').toBe(303);
  await expect(page).toHaveURL(new RegExp(`/${locale}/register/check-inbox$`));
  await expect(page.getByRole('status')).toHaveText(copy[locale].inbox);
  return since;
}

test('fresh player sees registration validation and a localized submission outcome', async ({ page }, info) => {
  const { locale } = info.project.metadata;
  await visit(page, `/${locale}/register`);
  const form = page.locator('main form');
  const email = form.locator('[name=email]');
  await email.fill('not-an-email');
  await form.locator('button[type=submit]').click();
  await expect(page).toHaveURL(new RegExp(`/${locale}/register$`));
  expect(await email.evaluate(input => input.validity.typeMismatch)).toBe(true);
  expect(await email.evaluate(input => input.validationMessage.length)).toBeGreaterThan(0);
  await expect(email).toBeFocused();
  await register(page, locale, playerAccount());
  expect((await page.reload({ waitUntil: 'domcontentloaded' }))?.status()).toBe(200);
  await expect(page.getByRole('status')).toHaveText(copy[locale].inbox);
});

test('verified player account cannot enter the CMS', async ({ page }, info) => {
  const { locale } = info.project.metadata;
  const account = playerAccount();
  await visit(page, `/${locale}/register`);
  const since = await register(page, locale, account);
  await verifyPlayer(page, account, since);
  await login(page, `/${locale}/login`, account);
  await expect(page).toHaveURL(new RegExp(`/${locale}/$`));
  await expect(page.locator('form[action$="/logout"]')).toBeAttached();
  if (staffOrigin() !== staging()) {
    await login(page, staffUrl(staffLogin('GET', '/admin')), account);
    await expect(page).toHaveURL(staffUrl('/admin'));
  }
  for (const path of editors) {
    await visit(page, staffUrl(`${path}?lang=${locale}`), 403);
    await expect(heading(page)).toHaveText(copy[locale].mfa);
    await expect(page.locator('main form')).toHaveCount(0);
  }
});

test('editor can recover access and open localized account controls', async ({ staffPage }, info) => {
  const { locale } = info.project.metadata;
  const { context, page } = await staffPage('editor');
  try {
    const publicPath = path => new URL(`/${locale}${path}`, staging()).href;
    await visit(page, publicPath('/'));
    await expect(page.locator('html')).toHaveAttribute('lang', locale);
    await expect(page.locator('form[action$="/logout"]')).toBeAttached();
    await visit(page, publicPath('/mfa'));
    await expect(page).toHaveURL(publicPath('/mfa'));
    for (const path of editors) await visit(page, path);
  } finally {
    await context.close();
  }
});

test('MFA-authenticated support staff cannot enter the CMS', async ({ staffPage }, info) => {
  const { locale } = info.project.metadata;
  const { context, page } = await staffPage('support');
  try {
    await visit(page, '/admin');
    await expect(page.locator('html')).toHaveAttribute('lang', locale);
    await expect(page.locator('nav[data-panel="admin"]')).toBeVisible();
    for (const path of editors) {
      await visit(page, path, 403);
      await expect(page.locator('main form')).toHaveCount(0);
    }
    await visit(page, '/admin');
  } finally {
    await context.close();
  }
});
