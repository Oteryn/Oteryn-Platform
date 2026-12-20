import {execFileSync} from 'node:child_process';
import {test, expect} from '../fixtures.mjs';
import {csrfRejected, mailLink, submit, ratePolicyWindow, waitForRateWindow} from '../helpers.mjs';
import {action, query, seededAccount, seededLogin, seededMfaAccount} from '../staff-rbac-helpers.mjs';

const invitationPath = '/admin/roles/invitations';

test('operator grants a role and the invited account accepts it from email', async ({page, browser}, info) => {
  test.setTimeout(240_000);
  const lang = info.project.metadata.locale;
  const projectOffset = (lang === 'en' ? 2 : 0) + Number(info.project.use.viewport.width === 390);
  const browserHeaders = {'x-forwarded-for': `192.0.2.${20 + projectOffset}`};
  await page.context().setExtraHTTPHeaders(browserHeaders);
  const inviter = await seededMfaAccount(lang);
  const invitee = await seededAccount(lang);
  const {recoveryCodes} = JSON.parse(execFileSync(process.env.PORTAL_E2E_BINARY, [
    'seed', 'account-mfa', JSON.stringify({accountId: invitee.id, password: invitee.password}),
  ], {encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe']}));
  invitee.recoveryCode = recoveryCodes[0];
  const secondRecipient = await seededAccount(lang);
  const grant = role => execFileSync(process.env.PORTAL_E2E_BINARY, [
    'admin-cli', 'staff', 'grant-role', '--email', inviter.email, '--role', role,
  ], {encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe']}).trim();

  expect(() => grant('platform_admin')).toThrow('access denied');
  expect(grant('support')).toBe('Role granted');
  expect(grant('support')).toBe('Role already assigned');
  expect(await query(
    "SELECT actor_source FROM audit_log WHERE action='rbac.role.granted' AND target=$1",
    [inviter.id],
  )).toEqual([{actor_source: 'operator-cli'}]);

  // Provision the privileged inviter independently of the operator CLI under test.
  await query("INSERT INTO account_roles(account_id, role_id) SELECT $1,id FROM roles WHERE key='platform_admin'", [inviter.id]);
  const context = await browser.newContext({
    baseURL: process.env.PORTAL_E2E_ORIGIN || 'https://localhost:18443', ignoreHTTPSErrors: true,
    locale: lang, viewport: info.project.use.viewport, extraHTTPHeaders: browserHeaders,
  });
  try {
    const staff = await context.newPage();
    await seededLogin(staff, lang, inviter);
    expect((await staff.goto('/admin/roles')).status()).toBe(200);
    await staff.locator(`a[href="${invitationPath}"]`).click();
    await expect(staff).toHaveURL(new RegExp(invitationPath + '$'));
    const form = `form[action="${invitationPath}"]`;
    const role = await staff.locator(`${form} select option`).filter({hasText: /^support$/}).getAttribute('value');
    const csrf = await staff.locator(`${form} input[name="_csrf"]`).inputValue();
    const requestKey = await staff.locator(`${form} input[name="request_key"]`).inputValue();
    const invalid = await staff.request.post(invitationPath, {
      form: {_csrf: csrf, request_key: requestKey, email: invitee.email, role: 'invalid', days: '7'},
      headers: {origin: new URL(staff.url()).origin, 'accept-language': lang}, maxRedirects: 0,
    });
    expect(invalid.status()).toBe(400);
    expect(await invalid.text()).toContain(lang === 'pl' ? 'Podaj prawidłowy adres' : 'Enter a valid email');
    expect(await query('SELECT count(*)::int AS count FROM staff_invitations WHERE inviter=$1', [
      inviter.id,
    ])).toEqual([{count: 0}]);

    await action(staff, form, {email: invitee.email, role, days: '7'});
    await expect(staff.getByText(invitee.email, {exact: true})).toBeVisible();
    expect(await staff.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(info.project.use.viewport.width);

    await action(staff, form, {email: secondRecipient.email, role, days: '1'});
    const second = staff.locator('article').filter({hasText: secondRecipient.email});
    const revoked = await second.locator('form').getAttribute('action');
    await csrfRejected(staff, revoked, {});
    await second.getByRole('button').click();
    await expect(second).toHaveCount(0);

    const link = await mailLink(page, invitee.email, /https:\/\/[^\s/]+\/(?:pl|en)\/staff-invitation\?token(?:=3D|=)[A-Za-z0-9_-]+/, 60_000);
    expect((await staff.request.get(link)).status()).toBe(404);
    const signedOut = await page.goto(link);
    expect(signedOut.status()).toBe(200);
    expect(signedOut.headers()['cache-control']).toContain('no-store');
    expect(signedOut.headers()['content-security-policy']).toContain("frame-ancestors 'none'");
    await expect(page.locator(`main a[href="/${lang}/login"]`)).toBeVisible();
    await seededLogin(page, lang, invitee);
    expect((await page.goto(link)).status()).toBe(200);
    await expect(page.locator('main')).toContainText('support');
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(info.project.use.viewport.width);
    await submit(page, 'main form[method=post]', {});
    await expect(page.locator('main')).toContainText(lang === 'pl' ? 'Przyjęto zaproszenie' : 'Invitation accepted');

    expect(await query(
      'SELECT r.key FROM account_roles ar JOIN roles r ON r.id=ar.role_id WHERE ar.account_id=$1',
      [invitee.id],
    )).toEqual([{key: 'support'}]);
    expect(await query(
      "SELECT action FROM audit_log WHERE actor=$1 AND action LIKE 'rbac.invitation.%' ORDER BY created_at",
      [inviter.id],
    )).toEqual([{action: 'rbac.invitation.created'}, {action: 'rbac.invitation.created'}, {action: 'rbac.invitation.revoked'}]);
    expect(await query(
      "SELECT count(*)::int AS count FROM audit_log WHERE actor=$1 AND action='rbac.invitation.accepted'",
      [invitee.id],
    )).toEqual([{count: 1}]);

    await seededLogin(page, lang, {...invitee, recoveryCode: recoveryCodes[1]});
    expect((await page.goto('/admin')).status()).toBe(200);
    expect((await page.request.get(invitationPath)).status()).toBe(403);
    expect((await page.goto(link)).status()).toBe(404);

    const source = `192.0.2.${40 + projectOffset}`;
    await waitForRateWindow(ratePolicyWindow('identity-email-token'), 30);
    let status;
    for (let attempt = 0; attempt < 21; attempt++) {
      const response = await page.request.get(link, {headers: {'x-forwarded-for': source}});
      status = response.status();
      if (status === 429) {
        expect(Number(response.headers()['retry-after'])).toBeGreaterThan(0);
        break;
      }
      expect(status).toBe(404);
    }
    expect(status).toBe(429);
  } finally {
    await context.close();
  }
});

test('i18n-parity for staff invitation confirmation', async ({request}, info) => {
  const lang = info.project.metadata.locale;
  const response = await request.get(`/${lang}/staff-invitation?token=invalid`);
  expect(response.status()).toBe(404);
  const html = await response.text();
  expect(html).toMatch(new RegExp(`<html lang="${lang}"[ >]`));
  expect(html).toContain(lang === 'pl' ? 'Zaproszenie do zespołu' : 'Staff invitation');
});
