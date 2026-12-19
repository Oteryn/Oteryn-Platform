import crypto from 'node:crypto';
import {spawnSync} from 'node:child_process';
import {readFile} from 'node:fs/promises';
import {test, expect} from '../fixtures.mjs';
import * as OTPAuth from 'otpauth';
import {csrfRejected, login, password, submit, pool, waitForLoginBudget} from '../helpers.mjs';
import {query, seededAccount, seededLogin, seededMfaAccount, sudoFields} from '../staff-rbac-helpers.mjs';

for (const localized of [true, false]) {
  test(`password confirmation persists through the ${localized ? 'localized' : 'unprefixed'} account sudo route`, async ({page}, info) => {
    const lang = info.project.metadata.locale;
    const account = await seededAccount(lang);
    await seededLogin(page, lang, account);
    const route = localized ? `/${lang}/account/sudo` : '/account/sudo';
    const opened = await page.goto(route);
    expect(opened.status()).toBe(200);
    expect(new URL(opened.url()).pathname).toBe(route);
    await expect(page.locator('html')).toHaveAttribute('lang', lang);
    const current_password = account.password;
    const _csrf = await page.locator('main input[name=_csrf]').inputValue();
    const write = fields => page.request.post(route, {
      form: fields,
      headers: {origin: new URL(page.url()).origin, 'accept-language': lang},
      maxRedirects: 0,
    });
    const confirmations = () => query(
      "SELECT 1 AS confirmed FROM credential_security_events WHERE account_id=$1 AND kind='sudo_confirmed'",
      [account.id],
    );
    await csrfRejected(page, route, {current_password});
    const wrong = await write({_csrf, current_password: current_password + 'wrong'});
    expect(wrong.status()).toBe(302);
    expect(wrong.headers().location).toBe(`/${lang}/account/sudo`);
    expect(await confirmations()).toEqual([]);
    const confirmed = await write({_csrf, current_password});
    expect(confirmed.status()).toBe(302);
    expect(confirmed.headers().location).toBe(`/${lang}/account/security`);
    expect(await confirmations()).toEqual([{confirmed: 1}]);
    expect(await query('SELECT 1 FROM web_sessions WHERE account_id=$1 AND sudo_until>now()', [account.id])).toHaveLength(1);
  });
}

test('staff role confirmation requires grant access and persists sudo', async ({page, browser}, info) => {
  const lang = info.project.metadata.locale;
  const staff = await seededMfaAccount(lang);
  await query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'", [staff.id]);
  await seededLogin(page, lang, staff);
  const route = `/${lang}/admin/roles/confirm`;
  expect((await page.goto(route)).status()).toBe(200);
  const origin = new URL(page.url()).origin;
  const write = (screen, form) => screen.request.post(route, {
    form, headers: {origin}, maxRedirects: 0,
  });
  const context = await browser.newContext({
    baseURL: origin, locale: lang, viewport: info.project.use.viewport, ignoreHTTPSErrors: true,
  });
  try {
    const player = await context.newPage();
    const account = await seededAccount(lang);
    await seededLogin(player, lang, account);
    expect((await player.request.get(route, {maxRedirects: 0})).status()).toBe(403);
    expect((await player.goto(`/${lang}/account/sudo`)).status()).toBe(200);
    const playerToken = await player.locator('main input[name=_csrf]').inputValue();
    expect((await write(player, {_csrf: playerToken, current_password: account.password})).status()).toBe(403);
  } finally {
    await context.close();
  }
  const confirmations = () => query(
    "SELECT 1 AS confirmed FROM credential_security_events WHERE account_id=$1 AND kind='sudo_confirmed'",
    [staff.id],
  );
  const _csrf = await page.locator('main input[name=_csrf]').inputValue();
  await csrfRejected(page, route, {current_password: staff.password});
  const wrong = await write(page, {_csrf, current_password: staff.password + 'wrong'});
  expect(wrong.status()).toBe(302);
  expect(wrong.headers().location).toBe(route);
  expect(await confirmations()).toEqual([]);
  // Staff accounts have a confirmed authenticator, so sudo also needs a fresh TOTP code.
  const confirmed = await write(page, {_csrf, ...await sudoFields(staff)});
  expect(confirmed.status()).toBe(302);
  expect(confirmed.headers().location).toBe('/admin/roles');
  expect(await confirmations()).toEqual([{confirmed: 1}]);
  expect((await page.goto(confirmed.headers().location)).status()).toBe(200);
});

function seedAccount(lang) {
  const account = {email: `account-actions-${crypto.randomUUID()}@example.invalid`, password: password(), locale: lang};
  const seed = spawnSync(process.env.PORTAL_E2E_BINARY, ['seed', 'account', JSON.stringify(account)]);
  expect(seed.status, 'create verified local account').toBe(0);
  return account;
}

test('account actions are reachable and return to the correct account page', async ({page}, info) => {
  const lang = info.project.metadata.locale;
  const account = seedAccount(lang);
  await login(page, lang, account);
  await page.goto(`/${lang}/`);

  const prefix = `/${lang}`;
  const overview = '/account';
  const exportPath = `${prefix}/account/privacy/export`;
  const exportAction = `${exportPath}?start=true`;
  const sudo = destination => `${prefix}/account/sudo?return_to=${destination}`;
  const closurePath = `${prefix}/account/privacy/delete`;
  const sessions = `${prefix}/account/sessions`;
  const settings = `${prefix}/mfa`;
  const paths = [settings, `${settings}#remembered-devices`, `${prefix}/account/security/email`,
    `${prefix}/account/passkeys/manage`, sessions, exportAction, closurePath];
  const overviewLink = page.locator('main a[href="/account"]');
  const action = path => page.locator(`main a[href="${path}"]`);
  const navigate = async (link, path) => {
    await link.click();
    await expect(page).toHaveURL(url => url.pathname + url.search + url.hash === path);
    await expect(page.locator('html')).toHaveAttribute('lang', lang);
    await expect(page.locator('header#portal-header')).toHaveCount(1);
    await expect(page.locator('footer.foot')).toHaveCount(1);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  };

  const menuToggle = page.locator('#portal-menu-toggle');
  if (await menuToggle.isVisible()) await menuToggle.click();
  await page.locator('#portal-header [data-account-link]').click();
  const menu = page.locator('#podglad-konta');
  await expect(menu).toBeVisible();
  for (const route of paths) {
    await expect(menu.locator(`a[href="${route}"]`)).toBeVisible();
  }
  await navigate(menu.locator('a[href="/account"]'), overview);
  const securityShortcut = page.locator('main nav').getByRole('link', {
    name: lang === 'pl' ? 'Bezpieczeństwo' : 'Security',
    exact: true,
  });
  await expect(securityShortcut).toHaveAttribute('href', `${prefix}/account/security`);
  await navigate(securityShortcut, `${prefix}/password/change`);
  await navigate(overviewLink, overview);
  for (const route of paths.slice(0, -2)) {
    await navigate(action(route), route);
    if (route === sessions) {
      await submit(page, 'main form[action$="/others"]');
      await expect(page).toHaveURL(url => url.pathname === sessions);
    }
    await navigate(overviewLink, overview);
  }

  const confirmation = await page.request.get(exportPath, {maxRedirects: 0});
  expect(confirmation.status()).toBe(303);
  expect(confirmation.headers().location).toBe(sudo('export'));
  expect(confirmation.headers()['cache-control']).toContain('no-store');
  expect(confirmation.headers()['content-disposition']).toBeUndefined();
  expect(await confirmation.text()).not.toContain('<form');
  await navigate(action(exportAction), sudo('export'));
  const invalid = await page.request.get(`${prefix}/account/sudo?return_to=https://example.invalid`, {maxRedirects: 0});
  expect(invalid.status()).toBe(400);
  await submit(page, 'main form', {current_password: account.password});
  await expect(page).toHaveURL(url => url.pathname === exportPath);
  await navigate(overviewLink, overview);
  await navigate(action(exportAction), exportAction);
  const downloadEvent = page.waitForEvent('download');
  await page.locator('main form button[type=submit]:not([formaction])').click();
  const download = await downloadEvent;
  expect(download.suggestedFilename()).toBe('account-data.json');
  expect(await readFile(await download.path(), 'utf8')).toContain(account.email);
  await navigate(overviewLink, overview);

  await navigate(action(closurePath), closurePath);
  await action(sudo('closure')).click();
  await submit(page, 'main form', {current_password: account.password});
  await expect(page).toHaveURL(url => url.pathname === closurePath);
  await submit(page, 'main form', {current_password: account.password, confirmation: 'TERMINATE'});
  await expect(page).toHaveURL(url => url.pathname === `${prefix}/login`);
  await login(page, lang, account);
  await page.goto(overview);
  await expect(action(closurePath)).toHaveText(lang === 'pl'
    ? 'Oczekujące zamknięcie konta' : 'Pending account closure');
  await navigate(action(closurePath), closurePath);
  await action(sudo('closure')).click();
  await submit(page, 'main form', {current_password: account.password});
  await expect(page).toHaveURL(url => url.pathname === closurePath);
  await submit(page, 'main form[action$="/cancel"]', {current_password: account.password});
  await expect(page).toHaveURL(url => url.pathname === closurePath);
  await expect(page.locator('main input[name="confirmation"]')).toBeVisible();
  await navigate(overviewLink, overview);
});

test('security actions update the signed-in account and provide a way back', async ({page, context}, info) => {
  const lang = info.project.metadata.locale;
  const account = seedAccount(lang);
  await login(page, lang, account);
  await page.goto('/account');
  const clickAction = path => page.locator(`main a[href="${path}"]`).click();
  const overview = () => clickAction('/account');
  const passkeys = `/${lang}/account/passkeys/manage`;
  const loginPath = `/${lang}/login`;
  const mfa = `/${lang}/mfa`;

  const cdp = await context.newCDPSession(page);
  await cdp.send('WebAuthn.enable');
  const {authenticatorId} = await cdp.send('WebAuthn.addVirtualAuthenticator', {
    options: {
      protocol: 'ctap2', transport: 'internal', hasResidentKey: true,
      hasUserVerification: true, isUserVerified: true, automaticPresenceSimulation: true,
    },
  });
  try {
    await clickAction(passkeys);
    await waitForLoginBudget(2);
    await page.locator('#passkey-password').fill(account.password);
    await page.locator('[data-passkey="register"]').click();
    await expect(page).toHaveURL(url => url.pathname === loginPath);
    await login(page, lang, account);
    await page.goto('/account');
    await clickAction(passkeys);
    const remove = page.locator('[data-remove]');
    await expect(remove).toHaveCount(1);
    const endpoint = await remove.getAttribute('formaction');
    await csrfRejected(page, endpoint, {password: account.password});
    await waitForLoginBudget(2);
    const token = await page.locator('#passkey-removal input[name="_csrf"]').inputValue();
    const refused = await page.request.post(endpoint, {
      form: {_csrf: token, password: 'incorrect password'},
      headers: {origin: new URL(page.url()).origin},
      maxRedirects: 0,
    });
    expect(refused.status()).toBe(403);
    await page.reload();
    await expect(remove).toHaveCount(1);
    await page.locator('#passkey-password').fill(account.password);
    await page.locator('[data-remove]').click();
    await expect(page).toHaveURL(url => url.pathname === loginPath);
    await login(page, lang, account);
    await page.goto('/account');
    await clickAction(passkeys);
    await expect(page.locator('[data-remove]')).toHaveCount(0);
    await overview();
  } finally {
    await cdp.send('WebAuthn.removeVirtualAuthenticator', {authenticatorId});
    await cdp.detach();
  }

  await clickAction(mfa);
  await submit(page, 'main form[action$="/mfa/enroll"]', {password: account.password});
  const provisioning = await page.locator('main .op-prose').innerText();
  const totp = provisioning.startsWith('otpauth:')
    ? OTPAuth.URI.parse(provisioning) : new OTPAuth.TOTP({secret: provisioning});
  const enrollmentCode = totp.generate();
  await submit(page, 'main form[action$="/mfa/confirm"]', {password: account.password, code: enrollmentCode});
  const code = page.locator('main textarea[readonly]').first();
  await expect(code).toBeVisible();
  const recovery = await code.inputValue();
  await clickAction(loginPath);
  await login(page, lang, account);
  await page.waitForURL(url => url.pathname.endsWith('/mfa/challenge'));
  await submit(page, 'main form[action$="/mfa/challenge"]', {code: recovery, remember: true});
  await page.goto('/account');
  await clickAction(`${mfa}#remembered-devices`);
  const devices = 'main form[action$="/mfa/devices"]';
  await expect(page.locator(devices)).toHaveCount(1);
  await submit(page, devices);
  await expect(page).toHaveURL(url => url.pathname === mfa && url.hash === '#remembered-devices');
  await expect(page.locator(devices)).toHaveCount(0);
  await overview();

  const email = `changed-${crypto.randomUUID()}@example.invalid`;
  const emailPath = `/${lang}/account/security/email`;
  await clickAction(emailPath);
  // Enrollment consumed its TOTP. Wait for the next code before requesting a change.
  await expect.poll(() => totp.generate(), {timeout: 32_000}).not.toBe(enrollmentCode);
  await submit(page, 'main form', {email, email_confirmation: email, current_password: account.password, proof: totp.generate()});
  await expect(page).toHaveURL(url => url.pathname === emailPath);
  const db = pool();
  try {
    const result = await db.query(
      'SELECT new_email FROM account_email_changes WHERE old_email=$1 AND new_email=$2',
      [account.email, email],
    );
    expect(result.rowCount).toBe(1);
  } finally {
    await db.end();
  }
  await overview();
});

test('i18n-parity for account action catalogues', async () => {
  const keys = source => [...source.matchAll(/^([a-z][\w-]*)\s*=/gm)].map(([, key]) => key).sort();
  for (const file of [
    'crates/ui/i18n/{}.ftl', 'crates/identity/src/credentials_{}.ftl',
    'templates/account/mfa/{}.ftl', 'templates/account/overview.{}.ftl',
  ]) {
    const [pl, en] = await Promise.all(['pl', 'en'].map(lang =>
      readFile(new URL(`../../${file.replace('{}', lang)}`, import.meta.url), 'utf8'),
    ));
    const scope = file.startsWith('crates/ui') ? key => key.startsWith('shell-account-') : () => true;
    expect(keys(pl).filter(scope), file).toEqual(keys(en).filter(scope));
  }
});
