import { randomBytes } from 'node:crypto';
import { expect, test, waitUntilReady } from './helpers.mjs';

const copy = {
  en: {
    login: 'Sign in',
    rejected: 'The provided credentials are invalid.',
    register: 'Create an account',
    inbox: 'Check your inbox for an e-mail with the next steps.',
    paused: 'Registration is temporarily unavailable.',
    unavailable: 'Temporarily unavailable',
  },
  pl: {
    login: 'Zaloguj się',
    rejected: 'Podane dane logowania są nieprawidłowe.',
    register: 'Utwórz konto',
    inbox: 'Sprawdź skrzynkę odbiorczą. Jeśli możemy wysłać wiadomość, znajdziesz w niej dalsze kroki.',
    paused: 'Rejestracja jest tymczasowo niedostępna.',
    unavailable: 'Usługa chwilowo niedostępna',
  },
};

function heading(page, name) {
  return page.getByRole('heading', { level: 1, name, exact: true });
}

function postResponse(page, url, options) {
  return page.waitForResponse(
    (response) => response.url() === url && response.request().method() === 'POST',
    options,
  );
}

test.beforeEach(async ({ request, origin }) => waitUntilReady(request, origin));

test('signed-out browser reaches login and both tabs see the staff host boundary', async ({
  page, context, origin,
}, testInfo) => {
  const lang = testInfo.project.metadata.language;
  const login = origin + `/${lang}/login`;
  expect((await page.goto(login)).status()).toBe(200);
  await expect(heading(page, copy[lang].login)).toBeVisible();

  const otherTab = await context.newPage();
  expect((await otherTab.goto(origin + '/admin')).status()).toBe(404);
  await expect(otherTab).toHaveURL(origin + '/admin');
  expect((await otherTab.reload()).status()).toBe(404);

  expect((await page.goto(origin + `/admin/${lang}/party`)).status()).toBe(404);
  await page.goBack();
  await expect(page).toHaveURL(login);
  await expect(heading(page, copy[lang].login)).toBeVisible();
});

test('localized registration validates empty input and reports admission outcome', async ({
  page, origin,
}, testInfo) => {
  const lang = testInfo.project.metadata.language;
  const alternate = lang === 'en' ? 'pl' : 'en';
  const register = `/${lang}/register`;
  const registerUrl = origin + register;
  const loginUrl = origin + `/${lang}/login`;
  expect((await page.goto(loginUrl)).status()).toBe(200);
  const signupLink = page.locator(`main a[href="${register}"]`);
  const hasSignupLink = await signupLink.isVisible();
  let opened;
  if (hasSignupLink) {
    [opened] = await Promise.all([page.waitForResponse(registerUrl), signupLink.click()]);
  } else {
    opened = await page.goto(registerUrl);
  }
  await expect(page).toHaveURL(registerUrl);

  if (opened.status() === 503) {
    await expect(heading(page, copy[lang].paused)).toBeVisible();
    expect((await page.goto(origin + `/${alternate}/register`)).status()).toBe(503);
    await expect(heading(page, copy[alternate].paused)).toBeVisible();
    return;
  }
  expect(opened.status()).toBe(200);
  expect(hasSignupLink).toBe(true);
  await expect(heading(page, copy[lang].register)).toBeVisible();

  const form = page.locator(`form[action="${register}"]`);
  const submit = form.locator('button[type=submit]');
  const emailInput = form.locator('[name=email]');
  await submit.click();
  await expect(emailInput).toBeFocused();
  expect(await emailInput.evaluate((input) => input.validity.valueMissing)).toBe(true);
  await expect(page).toHaveURL(registerUrl);
  await emailInput.fill('missing-domain');
  await submit.click();
  await expect(emailInput).toBeFocused();
  expect(await emailInput.evaluate((input) => input.validity.typeMismatch)).toBe(true);

  expect((await page.goto(origin + `/${alternate}/register`)).status()).toBe(200);
  await expect(heading(page, copy[alternate].register)).toBeVisible();
  await page.goBack();
  await expect(page).toHaveURL(registerUrl);

  const email = `sim-m-admin-${randomBytes(8).toString('hex')}@example.test`;
  const password = randomBytes(27).toString('base64url');
  await emailInput.fill(email);
  await form.locator('[name=password]').fill(password);
  await form.locator('[name=password_confirmation]').fill(password);
  await form.locator('[name=terms]').check();
  await form.locator('[name=privacy]').check();
  if (await form.locator('[name=character_name]').count()) {
    for (const name of ['world', 'sex', 'vocation']) {
      const select = form.locator(`select[name="${name}"]`);
      const value = await select.locator('option:not([value=""])').first().getAttribute('value');
      await select.selectOption(value);
    }
  }

  const [admission] = await Promise.all([
    page.waitForResponse(
      (response) => response.request().method() === 'POST' &&
        (response.url() === registerUrl ||
          (response.url() === registerUrl + '/abuse/challenge' && !response.ok())),
      { timeout: 90_000 },
    ),
    submit.click(),
  ]);
  expect(admission.url(), `registration challenge returned ${admission.status()}`).toBe(registerUrl);
  const status = admission.status();
  if (status === 503) {
    await expect(page).toHaveURL(registerUrl);
    await expect(heading(page, copy[lang].paused).or(heading(page, copy[lang].unavailable)))
      .toBeVisible();
    expect((await page.goto(registerUrl)).status()).toBe(200);
    expect((await page.reload()).status()).toBe(200);
    await expect(heading(page, copy[lang].register)).toBeVisible();
    return;
  }
  expect(status).toBe(303);
  await expect(page).toHaveURL(registerUrl + '/check-inbox');
  const inbox = page.getByText(copy[lang].inbox, { exact: true });
  await expect(inbox).toBeVisible();
  expect((await page.reload()).status()).toBe(200);
  await expect(inbox).toBeVisible();

  expect((await page.goto(loginUrl)).status()).toBe(200);
  const login = page.locator(`form[action="/${lang}/login"]`);
  await login.locator('[name=email]').fill(email);
  await login.locator('[name=password]').fill(password);
  const [response] = await Promise.all([
    postResponse(page, loginUrl),
    login.locator('button[type=submit]').click(),
  ]);
  expect(response.status()).toBe(302);
  await expect(page.locator('#login-error')).toHaveText(copy[lang].rejected);
  expect((await page.goto(origin + '/admin')).status()).toBe(404);
});
