import { createHash, randomBytes, randomUUID } from 'node:crypto';
import { test, expect } from '../fixtures.mjs';
import { login, waitForLoginBudget } from '../helpers.mjs';
import { query } from '../staff-rbac-helpers.mjs';
import { cookie, expectSession, otherBrowser, seedAccount, sessionCookie } from './auth-fixtures.mjs';

test.use({ trace: 'off', screenshot: 'off' });

async function addAuthenticator(context, page) {
  const cdp = await context.newCDPSession(page);
  await cdp.send('WebAuthn.enable');
  const { authenticatorId } = await cdp.send('WebAuthn.addVirtualAuthenticator', {
    options: {
      protocol: 'ctap2',
      transport: 'internal',
      hasResidentKey: true,
      hasUserVerification: true,
      isUserVerified: true,
      automaticPresenceSimulation: true,
    },
  });
  return async () => {
    await cdp.send('WebAuthn.removeVirtualAuthenticator', { authenticatorId });
    await cdp.detach();
  };
}

test('Chromium WebAuthn registers, signs in with, and removes a discoverable passkey', async ({ page, context, browser }, info) => {
  const lang = info.project.metadata.locale;
  const account = await seedAccount(lang);
  const route = `/${lang}/account/passkeys`;
  const removeAuthenticator = await addAuthenticator(context, page);

  async function checkCsrf(endpoint, values = {}) {
    const response = await page.request.post(route + endpoint, {
      data: values,
      headers: { origin: new URL(page.url()).origin },
      maxRedirects: 0,
    });
    expect(response.status(), `passkey POST ${endpoint} requires CSRF`).toBe(403);
  }
  async function removePasskey(button, endpoint) {
    const request = page.waitForResponse(response => response.request().method() === 'POST' &&
      new URL(response.url()).pathname === route + endpoint);
    await button.click();
    const response = await request;
    expect(response.status()).toBe(303);
    expect(response.headers().location).toBe(`/${lang}/login`);
  }

  async function finish(button, endpoint) {
    let refusal;
    // The browser supplies the real in-flight WebAuthn credential and challenge.
    // Send that same body without CSRF before letting its original request through.
    await page.route(url => url.pathname === route + endpoint, async intercepted => {
      const headers = await intercepted.request().allHeaders();
      delete headers['x-csrf-token'];
      const response = await intercepted.fetch({ headers, maxRedirects: 0 });
      refusal = response.status();
      await response.dispose();
      await intercepted.continue();
    }, { times: 1 });
    const response = page.waitForResponse(result => result.request().method() === 'POST' &&
      new URL(result.url()).pathname === route + endpoint);
    await button.click();
    const completed = await response;
    expect(refusal, `valid ${endpoint} requires CSRF`).toBe(403);
    expect(completed.status()).toBe(200);
  }

  try {
    await waitForLoginBudget(9);
    await login(page, lang, account);
    expect((await page.goto(route)).status()).toBe(200);
    await checkCsrf('/register/start', { password: account.password });
    await page.locator('#passkey-password').fill(account.password);
    await finish(page.locator('[data-passkey=register]'), '/register/finish');
    await expect(page).toHaveURL(`/${lang}/login`);
    const signIn = page.locator(`main a[href="${route}"]`);
    await expect(signIn).toBeVisible();
    await signIn.click();
    await expect(page.locator('[data-passkey=authenticate]')).toBeVisible();

    const [{ id }] = await query('SELECT id FROM account_passkeys WHERE account_id=$1', [account.id]);
    const guest = await cookie(context);
    await checkCsrf('/authenticate/start');
    await finish(page.locator('[data-passkey=authenticate]'), '/authenticate/finish');
    const remove = page.locator('[data-remove]');
    await expect(remove).toHaveCount(1);
    const authenticated = await cookie(context);
    expect(authenticated !== guest, 'passkey sign-in rotated the session').toBe(true);
    await expectSession(guest);
    await expectSession(authenticated, account.id);

    const outsider = await seedAccount(lang);
    const second = await otherBrowser(browser, info);
    try {
      const foreign = await second.newPage();
      await login(foreign, lang, outsider);
      await expectSession(await cookie(second), outsider.id);
      expect((await foreign.goto(route)).status()).toBe(200);
      const csrf = await foreign.locator('#passkeys').getAttribute('data-csrf');
      expect(Boolean(csrf), 'the other account has its own CSRF token').toBe(true);
      const refused = await foreign.request.post(`${route}/${id}/remove`, {
        data: { password: outsider.password },
        headers: { origin: new URL(foreign.url()).origin, 'x-csrf-token': csrf },
        maxRedirects: 0,
      });
      expect(refused.status()).toBe(403);
      expect(await query('SELECT id FROM account_passkeys WHERE account_id=$1', [account.id]))
        .toEqual([{ id }]);
      await expectSession(authenticated, account.id);
    } finally {
      await second.close();
    }

    await checkCsrf(`/${id}/remove`, { password: account.password });
    await page.locator('#passkey-password').fill(account.password);
    await removePasskey(remove, `/${id}/remove`);
    await expect(page).toHaveURL(`/${lang}/login`);
    await expect(signIn).toBeVisible();
    await signIn.click();
    await expect(page.locator('[data-passkey=authenticate]')).toBeVisible();
    expect((await query('SELECT id FROM account_passkeys WHERE account_id=$1', [account.id])).length).toBe(0);
    await expectSession(authenticated);
  } finally {
    await removeAuthenticator();
  }
});

test('first-use native passkey sign-in completes with only an attempt cookie', async ({ page, context }, info) => {
  const lang = info.project.metadata.locale;
  const account = await seedAccount(lang);
  const route = `/${lang}/account/passkeys`;
  const removeAuthenticator = await addAuthenticator(context, page);
  const options = {
    response_type: 'code', client_id: 'e2e-local', scope: 'game:ticket',
    redirect_uri: 'https://localhost:18443/__oauth/callback', state: randomUUID(),
    code_challenge: createHash('sha256').update(randomBytes(32).toString('base64url')).digest('base64url'),
    code_challenge_method: 'S256',
  };
  const target = `/oauth/authorize?${new URLSearchParams(options)}`;
  try {
    // One password POST, four WebAuthn POSTs, and both OAuth authorize GETs.
    await waitForLoginBudget(7);
    await login(page, lang, account);
    expect((await page.goto(route)).status()).toBe(200);
    await page.locator('#passkey-password').fill(account.password);
    await page.locator('[data-passkey=register]').click();
    await expect(page).toHaveURL(`/${lang}/login`);
    await context.clearCookies();

    expect((await page.goto(target)).status()).toBe(200);
    const loginUrl = new URL(page.url());
    expect(loginUrl.pathname).toBe(`/${lang}/login`);
    const selector = loginUrl.searchParams.get('native_login');
    expect(selector).toBeTruthy();
    const attempt = await cookie(context, `__Host-oteryn_native_${selector}`);
    await expectSession(attempt, null);
    await page.locator(`main a[href="${route}${loginUrl.search}"]`).click();
    expect((await context.cookies()).some(entry => entry.name === sessionCookie)).toBe(false);

    const csrf = await page.locator('#passkeys').getAttribute('data-csrf');
    expect(Boolean(csrf)).toBe(true);
    const startPath = `${route}/authenticate/start`;
    const finishPath = `${route}/authenticate/finish`;
    const post = (path, data, token) => page.request.post(path, {
      data, headers: { origin: loginUrl.origin, 'x-csrf-token': token }, maxRedirects: 0,
    });
    expect((await post(`${startPath}?native_login=${randomUUID()}`, {}, csrf)).status()).toBe(403);
    expect((await post(startPath + loginUrl.search, {}, 'wrong')).status()).toBe(403);

    const targetUrl = new URL(target, loginUrl).href;
    let completed;
    let resumed;
    page.on('response', response => {
      if (response.request().method() === 'POST' && new URL(response.url()).pathname === finishPath) completed = response;
      if (response.request().isNavigationRequest() && response.request().method() === 'GET' &&
        response.url() === targetUrl) resumed = response;
    });
    const [started] = await Promise.all([
      page.waitForResponse(response => response.request().method() === 'POST' &&
        new URL(response.url()).pathname === startPath),
      page.locator('[data-passkey=authenticate]').click(),
    ]);
    expect(started.status(), 'native attempt start reaches WebAuthn').toBe(200);
    expect(new URL(started.url()).search).toBe(loginUrl.search);
    await expect.poll(() => completed?.status(), { message: 'native attempt finish accepts the assertion' }).toBe(200);
    const finish = completed.request();
    await expect.poll(() => resumed?.status(), { message: 'resumed OAuth authorization returns HTTP 200' }).toBe(200);
    await expect(page).toHaveURL(target);
    expect(new URL(finish.url()).search).toBe(loginUrl.search);
    expect((await finish.headerValue('x-csrf-token')) === csrf).toBe(true);

    const authenticated = await cookie(context);
    await expectSession(attempt);
    await expectSession(authenticated, account.id);
    expect((await post(finishPath + loginUrl.search, finish.postDataJSON(), csrf)).status()).toBe(403);
    await expectSession(authenticated, account.id);
  } finally {
    await removeAuthenticator();
  }
});
