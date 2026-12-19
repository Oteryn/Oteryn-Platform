import {readFileSync} from 'node:fs';
import AxeBuilder from '@axe-core/playwright';
import {test, expect} from '../fixtures.mjs';
import {csrfRejected, ratePolicyWindow, submit, waitForRateWindow} from '../helpers.mjs';
import {action, query, seededAccount, seededLogin, seededStaff, unique} from '../staff-rbac-helpers.mjs';

const enforcement = '/admin/moderation/enforcement';

async function issueRestriction(staff, account, reason, notes, now) {
  expect((await staff.goto(`${enforcement}/create`)).status()).toBe(200);
  const [issued] = await Promise.all([
    staff.waitForResponse(response => response.request().isNavigationRequest()
      && response.request().method() === 'POST'),
    action(staff, 'form:has(input[value=sanction])', {
      target: account.id, category: 'restriction', status: 'active',
      public_reason: reason, moderator_notes: notes,
      effective_at: String(now - 60), expires_at: String(now + 3600),
    }),
  ]);
  expect(issued.status()).toBe(303);
  await expect(staff).toHaveURL(/enforcement\/[a-f0-9-]+$/);
  const staffPath = new URL(staff.url()).pathname;
  return {staffPath, id: staffPath.split('/').at(-1)};
}

test('player acknowledges a restriction and sees the staff appeal decision', async ({page, browser}, info) => {
  test.setTimeout(180_000);
  const lang = info.project.metadata.locale;
  const account = await seededAccount(lang);
  await seededLogin(page, lang, account);
  const history = `/${lang}/account/sanctions`;
  await page.goto(`/${lang}/`);
  await expect(page.locator('.om-mast.is-enhanced')).toBeVisible();
  if (info.project.use.viewport.width === 390) {
    await page.locator('#portal-menu-toggle').click();
  }
  await page.locator('[data-account-link]').click();
  const link = page.locator(`#podglad-konta a[href="${history}"]`);
  await expect(link).toHaveText(lang === 'pl' ? 'Historia kar' : 'Sanction history');
  const [historyResponse] = await Promise.all([
    page.waitForResponse(response => new URL(response.url()).pathname === history),
    link.click(),
  ]);
  expect(historyResponse.status()).toBe(200);
  expect(historyResponse.headers()['cache-control'].split(',').map(value => value.trim())).toContain('no-store');
  await expect(page).toHaveURL(new RegExp(`/${lang}/account/sanctions$`));
  await expect(page.getByRole('heading', {name: lang === 'pl' ? 'Historia kar' : 'Sanction history'})).toBeVisible();
  for (const path of [`${history}?page=0`, `${history}?page=invalid`, `${history}/invalid`]) {
    const response = await page.request.get(path);
    expect(response.status()).toBe(400);
    expect(response.headers()['content-language']).toBe(lang);
  }

  const moderator = await browser.newContext({
    baseURL: new URL(page.url()).origin,
    ignoreHTTPSErrors: true,
    locale: lang,
    viewport: info.project.use.viewport,
  });
  try {
    const staffPage = await moderator.newPage();
    await seededStaff(staffPage, lang, 'moderator');
    const reason = unique() + 'x'.repeat(280);
    const notes = unique();
    const now = Math.floor(Date.now() / 1000);
    const {staffPath, id} = await issueRestriction(staffPage, account, reason, notes, now);
    const detail = `${history}/${id}`;
    const [{missing}] = await query('SELECT uuidv7() AS missing');
    const absent = await page.request.get(`${history}/${missing}`);
    expect(absent.status()).toBe(404);
    expect(absent.headers()['content-language']).toBe(lang);
    expect(absent.headers()['cache-control']).toContain('no-store');
    expect((await staffPage.request.get(detail)).status()).toBe(404);

    await page.reload();
    await page.getByRole('link', {name: reason}).click();
    await expect(page).toHaveURL(new RegExp(`/sanctions/${id}$`));
    const main = page.locator('main');
    await expect(main).toContainText(lang === 'pl' ? 'Aktywna' : 'Active');
    const dates = await main.locator('time[datetime]').evaluateAll(nodes =>
      nodes.map(node => Date.parse(node.dateTime)));
    expect(dates).toEqual([(now - 60) * 1000, (now + 3600) * 1000]);
    await expect(main).not.toContainText(notes);
    await expect(page.locator('header#portal-header.om-interior')).toHaveCount(1);
    await expect(page.locator('footer.foot-interior')).toHaveCount(1);
    await expect(page.locator(`#podglad-konta a[href="${history}"]`)).toHaveAttribute('aria-current', 'page');
    await page.locator('a[href="#main"]').first().focus();
    await page.keyboard.press('Enter');
    await expect(main).toBeFocused();
    expect(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth)).toBe(false);
    const accessibility = await new AxeBuilder({page}).analyze();
    expect(accessibility.violations.filter(({impact}) => ['serious', 'critical'].includes(impact))).toEqual([]);

    await action(page, 'main form:has(input[name=action][value=acknowledge])');
    await expect(main).toContainText(lang === 'pl' ? 'Potwierdzono zapoznanie się' : 'Acknowledged');
    const appealForm = main.locator('form:has(input[name=action][value=submit])');
    const fields = await appealForm.evaluate(form => Object.fromEntries(new FormData(form)));
    const submitAppeal = message => page.request.post(detail, {
      form: {...fields, message},
      maxRedirects: 0,
    });
    await waitForRateWindow(ratePolicyWindow('support-enforcement-appeal'), 50);
    const invalid = await submitAppeal('  ');
    expect(invalid.status()).toBe(422);
    expect(invalid.headers()['content-language']).toBe(lang);

    const message = `Please review ${unique()} <example>`;
    await action(page, 'main form:has(input[name=action][value=submit])', {message});
    const requested = lang === 'pl' ? 'Odwołanie złożone' : 'Appeal submitted';
    await expect(main).toContainText(requested);
    await expect(main).toContainText(message);
    await expect(main.locator('example')).toHaveCount(0);
    await expect(main.locator('form:has(input[name=action][value=submit])')).toHaveCount(0);

    const stale = await submitAppeal(message);
    expect(stale.status()).toBe(409);
    expect(await stale.text()).toContain(`href="${detail}"`);
    let limited;
    for (let attempt = 0; attempt < 5; attempt++) {
      const response = await submitAppeal(message);
      if (response.status() === 429) {
        limited = response;
        break;
      }
      expect(response.status()).toBe(409);
    }
    expect(limited, 'appeal submissions are subject to the portal budget').toBeDefined();
    expect(Number(limited.headers()['retry-after'])).toBeGreaterThan(0);

    expect((await staffPage.goto(enforcement)).status()).toBe(200);
    const listItem = staffPage.locator('li').filter({has: staffPage.locator(`a[href="${staffPath}"]`)});
    await expect(listItem).toContainText(requested);
    const queue = `${enforcement}/appeals`;
    expect((await page.request.get(queue)).status()).toBe(403);
    const [queueResponse] = await Promise.all([
      staffPage.waitForResponse(response => response.request().method() === 'GET'
        && new URL(response.url()).pathname === queue),
      staffPage.locator(`main a[href="${queue}"]`).click(),
    ]);
    expect(queueResponse.status()).toBe(200);
    const queueItem = staffPage.locator('li').filter({has: staffPage.locator(`a[href="${staffPath}"]`)});
    await expect(queueItem).toContainText(requested);
    await queueItem.getByRole('link').click();
    await expect(staffPage.locator('main')).toContainText(message);
    const decision = `Restriction lifted ${unique()}`;
    await action(staffPage, 'form:has(input[value=appeal])', {
      appeal_status: 'accepted', appeal_outcome: decision,
    });
    await expect(staffPage.locator('main')).toContainText(decision);

    expect((await page.goto(detail)).status()).toBe(200);
    await expect(main).toContainText(lang === 'pl' ? 'Odwołanie uwzględnione' : 'Appeal accepted');
    await expect(main).toContainText(lang === 'pl' ? 'Uchylona' : 'Revoked');
    await expect(main).toContainText(decision);
    await expect(main.locator('form:has(input[name=action][value=submit])')).toHaveCount(0);
    expect(await query(
      'SELECT status, outcome FROM support_appeal_workflows WHERE sanction_id=$1 AND owner_id=$2',
      [id, account.id],
    )).toEqual([{status: 'accepted', outcome: decision}]);
    expect(await query('SELECT status FROM sanctions WHERE id=$1', [id])).toEqual([{status: 'revoked'}]);
    expect((await staffPage.goto(queue)).status()).toBe(200);
    await expect(staffPage.locator(`main a[href="${staffPath}"]`)).toHaveCount(0);
  } finally {
    await moderator.close();
  }
});

test('sanction action aliases require the owner and persist acknowledgment and appeal', async ({page, browser}, info) => {
  const lang = info.project.metadata.locale;
  const owner = await seededAccount(lang);
  await seededLogin(page, lang, owner);
  const staffContext = await browser.newContext({
    baseURL: new URL(page.url()).origin, ignoreHTTPSErrors: true, locale: lang,
    viewport: info.project.use.viewport,
  });
  try {
    const staff = await staffContext.newPage();
    await seededStaff(staff, lang, 'moderator');
    const {id, staffPath} = await issueRestriction(staff, owner, unique(), unique(), Math.floor(Date.now() / 1000));
    const detail = `/${lang}/account/sanctions/${id}`;
    const workflow = () => query(
      'SELECT acknowledged, status, message FROM support_appeal_workflows WHERE sanction_id=$1 AND owner_id=$2',
      [id, owner.id],
    );
    expect((await page.goto(detail)).status()).toBe(200);
    const fields = action => page.locator(`main form:has(input[name=action][value=${action}])`)
      .evaluate(form => {
        const data = new FormData(form);
        return {_csrf: data.get('_csrf'), version: data.get('version')};
      });
    const post = (screen, suffix, form) => screen.request.post(`${detail}/${suffix}`, {
      form, headers: {origin: new URL(screen.url()).origin}, maxRedirects: 0,
    });
    const ack = await fields('acknowledge');
    const message = `Review requested ${unique()}`;
    const foreignCsrf = await staff.locator('input[name=_csrf]').first().inputValue();
    expect((await post(staff, 'acknowledge', {...ack, _csrf: foreignCsrf})).status()).toBe(404);
    expect((await post(staff, 'appeal', {...ack, message, _csrf: foreignCsrf})).status()).toBe(404);
    await csrfRejected(page, `${detail}/acknowledge`, ack);
    expect(await workflow()).toEqual([{acknowledged: false, status: 'none', message: null}]);
    const acknowledged = await post(page, 'acknowledge', ack);
    expect(acknowledged.status()).toBe(303);
    expect(acknowledged.headers().location).toBe(detail);
    expect((await post(page, 'acknowledge', ack)).status()).toBe(303);
    expect(await workflow()).toEqual([{acknowledged: true, status: 'none', message: null}]);

    expect((await page.reload()).status()).toBe(200);
    const appeal = await fields('submit');
    await csrfRejected(page, `${detail}/appeal`, {...appeal, message});
    expect((await post(page, 'appeal', {...appeal, version: 'invalid', message})).status()).toBe(422);
    expect(await workflow()).toEqual([{acknowledged: true, status: 'none', message: null}]);
    const submitted = await post(page, 'appeal', {...appeal, message});
    expect(submitted.status()).toBe(303);
    expect(submitted.headers().location).toBe(detail);
    expect((await post(page, 'appeal', {...appeal, message})).status()).toBe(409);
    expect(await workflow()).toEqual([{acknowledged: true, status: 'requested', message}]);
    expect((await page.reload()).status()).toBe(200);
    await expect(page.locator('main')).toContainText(message);

    expect((await staff.goto(staffPath)).status()).toBe(200);
    const decision = `Restriction upheld ${unique()}`;
    const decisionForm = 'form:has(input[value=appeal])';
    const decisionFields = await staff.locator(decisionForm).evaluate(form => Object.fromEntries(new FormData(form)));
    const reject = appeal_outcome => staff.request.post(staffPath, {
      form: {...decisionFields, appeal_status: 'rejected', appeal_outcome},
      headers: {origin: new URL(staff.url()).origin},
      maxRedirects: 0,
    });
    expect((await reject('  ')).status()).toBe(422);
    expect(await workflow()).toEqual([{acknowledged: true, status: 'requested', message}]);
    await action(staff, decisionForm, {appeal_status: 'rejected', appeal_outcome: decision});
    expect((await reject(decision)).status()).toBe(409);
    expect(await workflow()).toEqual([{acknowledged: true, status: 'rejected', message}]);
    expect(await query('SELECT status FROM sanctions WHERE id=$1', [id])).toEqual([{status: 'active'}]);

    const legacyAppeal = `/${lang}/support/appeals/${id}`;
    expect((await page.goto(legacyAppeal)).status()).toBe(200);
    await expect(page.locator('main')).toContainText(decision);
    const revision = `Appeal with further evidence ${unique()}`;
    const [resubmitted] = await Promise.all([
      page.waitForResponse(response => response.request().isNavigationRequest()
        && response.request().method() === 'POST' && new URL(response.url()).pathname === legacyAppeal),
      submit(page, 'main form', {message: revision}),
    ]);
    expect(resubmitted.status()).toBe(303);
    await expect(page.locator('main')).toContainText(revision);
    expect(await workflow()).toEqual([{acknowledged: true, status: 'requested', message: revision}]);
  } finally {
    await staffContext.close();
  }
});

test('disabled Game enforcement exposes neither confirmation nor console actions', async ({page}, info) => {
  const lang = info.project.metadata.locale;
  const staff = await seededStaff(page, lang, 'game_master_senior');
  await query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='moderator'", [staff]);

  const consolePath = '/admin/console/enforcement';
  const confirmation = `/${lang}/admin/moderation/enforcement/confirm`;
  expect((await page.goto(`/admin/console/players?lang=${lang}`)).status()).toBe(200);
  await expect(page.locator(`a[href^="${consolePath}"]`)).toHaveCount(0);
  expect((await page.goto(`${enforcement}/create`)).status()).toBe(200);
  await expect(page.locator('form:has(input[value=sanction])')).toBeVisible();
  await expect(page.locator('main input[value=issue_game_sanction]')).toHaveCount(0);
  await expect(page.locator(`main a[href="${confirmation}"]`)).toHaveCount(0);
  const _csrf = await page.locator('main input[name=_csrf]').first().inputValue();
  const headers = {origin: new URL(page.url()).origin};
  for (const path of [confirmation, consolePath]) {
    expect((await page.request.get(path, {maxRedirects: 0})).status()).toBe(404);
  }
  for (const path of [confirmation, consolePath, `${consolePath}/step-up`]) {
    const response = await page.request.post(path, {form: {_csrf}, headers, maxRedirects: 0});
    expect([404, 405]).toContain(response.status());
  }
});

test('i18n-parity for the sanction history and staff appeal labels', () => {
  const messages = (path, select = () => true) => {
    const ftl = readFileSync(new URL(path, import.meta.url), 'utf8');
    return Object.fromEntries([...ftl.matchAll(/^([a-z][a-z-]*) = (.+)$/gm)]
      .filter(([, key]) => select(key))
      .map(([, key, value]) => [key, value]));
  };
  const player = lang => messages(`../../crates/support/src/appeals/${lang}.ftl`);
  const staffAppeals = lang => messages(`../../crates/admin/src/support_${lang}.ftl`,
    key => key.startsWith('appeal-'));
  const navigation = lang => messages(`../../crates/ui/i18n/${lang}.ftl`,
    key => key === 'shell-sanctions');
  expect(Object.keys(player('pl')).sort()).toEqual(Object.keys(player('en')).sort());
  expect(Object.keys(staffAppeals('pl')).sort()).toEqual(Object.keys(staffAppeals('en')).sort());
  for (const lang of ['pl', 'en']) {
    expect(navigation(lang)['shell-sanctions']).toBe(player(lang).title);
    for (const status of ['requested', 'reviewing', 'accepted', 'rejected']) {
      expect(player(lang)[status]).toBeTruthy();
      expect(staffAppeals(lang)[`appeal-${status}`]).toBe(player(lang)[status]);
    }
  }
});
