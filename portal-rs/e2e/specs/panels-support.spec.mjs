import { createHash } from 'node:crypto';
import { expect, test } from '../fixtures.mjs';
import { login, submit } from '../helpers.mjs';
import { otherBrowser, postForm, seedAccount } from '../security/auth-fixtures.mjs';
import { action, query, seededStaff, unique } from '../staff-rbac-helpers.mjs';

const commandForm = name => `form:has(input[name=action][value=${name}])`;
const digest = text => text ? createHash('sha256').update(text).digest('hex') : null;

async function openSupportRecord(page, lang, kind, fields) {
  await page.goto(`/${lang}/support/${kind}/create`);
  await submit(page, 'main form', fields);
  await expect(page).toHaveURL(new RegExp(`/support/${kind}/[a-f0-9-]+$`));
  const path = new URL(page.url()).pathname;
  return { path, id: path.split('/').at(-1) };
}

async function openStaffRecord(page, path, lang) {
  expect((await page.goto(path)).status()).toBe(200);
  await expect(page.locator('html')).toHaveAttribute('lang', lang);
  const { content, viewport } = await page.locator('body').evaluate(body => ({
    content: body.scrollWidth, viewport: document.documentElement.clientWidth,
  }));
  expect(content).toBeLessThanOrEqual(viewport);
}

test('staff ticket transitions require a reason @layout @i18n', async ({ page, browser }, info) => {
  const lang = info.project.metadata.locale;
  await login(page, lang, await seedAccount(lang));
  const { id } = await openSupportRecord(page, lang, 'tickets', {
    subject: unique(), body: 'Account question',
  });
  const context = await otherBrowser(browser, info);
  try {
    const staffPage = await context.newPage();
    const staffId = await seededStaff(staffPage, lang, 'support');
    const path = `/admin/support/tickets/${id}`;
    await openStaffRecord(staffPage, path, lang);
    for (const [command, values] of [
      ['assign_ticket', { assignee: '' }],
      ['reply', { body: 'Public reply' }],
      ['reply', { body: 'Internal note', internal: 'true' }],
      ['ticket_status', { status: 'resolved' }],
    ]) {
      const selector = commandForm(command);
      await expect(staffPage.locator(`${selector} [name=reason]`)).toHaveAttribute('required', '');
      for (const reason of ['', '   ', 'short', 'x'.repeat(501)]) {
        expect((await postForm(staffPage, selector, { ...values, reason })).status()).toBe(422);
      }
    }
    expect(await query('SELECT lock_version::int FROM tickets WHERE id=$1', [id]))
      .toEqual([{ lock_version: 1 }]);
    const reason = unique();
    await action(staffPage, commandForm('ticket_status'), { status: 'resolved', reason });
    await expect(staffPage).toHaveURL(new RegExp(`${path}$`));
    expect(await query(
      "SELECT actor,before,after,staff_reason FROM audit_log WHERE target=$1 AND action LIKE 'support.ticket_%'",
      [id],
    )).toEqual([{
      actor: staffId,
      before: { status: 'open', lock_version: 1 },
      after: { status: 'resolved', lock_version: 2 },
      staff_reason: reason,
    }]);
  } finally {
    await context.close();
  }
});

test('report outcomes are scoped, versioned and redacted in audit @layout @i18n', async ({ page, browser }, info) => {
  const lang = info.project.metadata.locale;
  const reporter = await seedAccount(lang);
  await login(page, lang, reporter);
  const context = await otherBrowser(browser, info);
  try {
    const staffPage = await context.newPage();
    const staffId = await seededStaff(staffPage, lang, 'support');
    for (const finalStatus of ['actioned', 'rejected']) {
      const evidence = unique();
      const { path, id } = await openSupportRecord(page, lang, 'reports', {
        target_reference: reporter.id, evidence_summary: evidence,
      });
      const staffPath = `/admin/moderation/reports/${id}`;
      const selector = commandForm('moderate');
      await openStaffRecord(staffPage, staffPath, lang);
      const token = await staffPage.locator(`${selector} [name=_csrf]`).inputValue();
      let previous = {
        status: 'submitted', lock_version: 1, assigned_to: null, sanction_id: null,
        verified_target_account_id: null, public_outcome_sha256: null, moderator_notes_sha256: null,
      };
      const readAudit = () => query(
        'SELECT actor,action,before,after FROM audit_log WHERE target=$1 ORDER BY id', [id],
      );
      const history = [];
      for (const status of ['submitted', 'reviewing', 'reviewing', finalStatus, 'closed']) {
        const publicOutcome = ['submitted', 'reviewing'].includes(status) ? '' : unique();
        const privateNotes = unique();
        const values = { status, public_outcome: publicOutcome, moderator_notes: privateNotes };
        expect((await postForm(staffPage, selector, { ...values, status: 'invalid' })).status()).toBe(422);
        if (publicOutcome) {
          expect((await postForm(staffPage, selector, { ...values, public_outcome: ' ' })).status()).toBe(422);
        }
        expect((await postForm(staffPage, selector, { ...values, _csrf: 'invalid' })).status()).toBe(403);
        expect((await postForm(staffPage, selector, {
          ...values, lock_version: previous.lock_version + 1,
        })).status()).toBe(409);
        await page.goto(`/${lang}/support/reports/create`);
        expect((await postForm(page, 'main form', {
          ...values, action: 'moderate', lock_version: previous.lock_version,
        }, { action: staffPath })).status()).toBe(403);
        expect(await readAudit()).toEqual(history);

        const [response] = await Promise.all([
          staffPage.waitForResponse(response =>
            new URL(response.url()).pathname === staffPath &&
            response.request().method() === 'POST' && response.request().isNavigationRequest()),
          action(staffPage, selector, values),
        ]);
        expect(response.status()).toBe(303);
        await expect(staffPage).toHaveURL(new RegExp(`${staffPath}$`));
        const next = {
          ...previous, status, lock_version: previous.lock_version + 1, assigned_to: staffId,
          public_outcome_sha256: digest(publicOutcome), moderator_notes_sha256: digest(privateNotes),
        };
        history.push({
          actor: staffId, action: 'support.report_status_changed', before: previous, after: next,
        });
        expect(await readAudit()).toEqual(history);
        previous = next;
        if (publicOutcome) {
          await page.goto(path);
          await expect(page.locator('main')).toContainText(publicOutcome);
          await expect(page.locator('main')).not.toContainText(privateNotes);
        }
      }
      await expect(staffPage.locator(selector)).toHaveCount(0);
      const replay = await staffPage.request.post(staffPath, {
        form: {
          action: 'moderate', status: 'closed', public_outcome: unique(),
          lock_version: previous.lock_version, _csrf: token,
        },
        headers: { origin: new URL(staffPage.url()).origin },
        maxRedirects: 0,
      });
      expect(replay.status()).toBe(409);
      expect(await readAudit()).toEqual(history);
    }
  } finally {
    await context.close();
  }
});
