import { test, expect } from '../fixtures.mjs';
import { login, submit } from '../helpers.mjs';
import { cookie, expectSession, seedAccount } from '../security/auth-fixtures.mjs';
import { query } from '../staff-rbac-helpers.mjs';
import { enqueue, waitForJob } from '../worker-jobs/worker.mjs';
import { createAccountTicket, enableSudo, expectSignedIn, route } from './helpers.mjs';

test.use({ trace: 'off', screenshot: 'off' });

const kind = 'identity.platform-retention';

async function runRetention() {
  await waitForJob(await enqueue(kind), 'done', 1);
}

async function personalRows(accountId) {
  const [rows] = await query(`
    SELECT (SELECT count(*)::int FROM tickets WHERE account_id=$1) AS tickets,
           (SELECT count(*)::int FROM ticket_messages WHERE author_account_id=$1) AS messages,
           (SELECT count(*)::int FROM notifications WHERE account_id=$1) AS notifications,
           (SELECT count(*)::int FROM security_events WHERE account_id=$1) AS security_events,
           (SELECT count(*)::int FROM account_consents WHERE account_id=$1) AS consents
  `, [accountId]);
  return rows;
}

test('verified closure retains personal rows before 30 days and the worker disposes them when due', async ({ page }, info) => {
  test.setTimeout(150_000);
  const lang = info.project.metadata.locale;
  const account = await seedAccount(lang);
  const other = await seedAccount(lang);
  await login(page, lang, account);
  await expectSignedIn(page, lang, account);
  await createAccountTicket(page, lang, 'Retention qualification', 'Personal support message for retention.');
  await query(`
    INSERT INTO notifications(account_id,category,subject,body)
    VALUES ($1,'support','Owner message','Personal notice'), ($2,'support','Other message','Unrelated notice')
  `, [account.id, other.id]);
  await query(`
    INSERT INTO account_consents(account_id,document_kind,document_version,ip)
    VALUES ($1,'play_session','retention-e2e','192.0.2.100')
  `, [account.id]);
  const otherRows = await personalRows(other.id);
  expect(otherRows.notifications).toBe(1);

  await enableSudo(page, lang, account);
  const session = await cookie(page.context());
  await expectSession(session, account.id);
  await page.goto(`/${lang}/account/privacy/delete`);
  await submit(page, 'main form', { current_password: account.password, confirmation: 'TERMINATE' });
  await expect(page).toHaveURL(route(lang, 'login'));
  await expectSession(session);

  const termination = async () => (await query(`
    SELECT t.id, a.status, t.scheduled_for > clock_timestamp() AS in_grace, t.finalized_at,
           t.disposed_at, t.disposal_addresses IS NOT NULL AS has_address_digests,
           w.resolution, audit.action AS audit_action, audit.target AS audit_target
    FROM account_terminations t JOIN accounts a ON a.id=t.account_id
    LEFT JOIN plat3_closure_work w ON w.termination_id=t.id
    LEFT JOIN audit_log audit ON audit.id=t.disposal_audit_id
    WHERE t.account_id=$1
  `, [account.id]))[0];

  const requested = await termination();
  expect(requested).toMatchObject({ in_grace: true, finalized_at: null, disposed_at: null });

  // Use the same account-scoped grace timestamp fixture as the closure browser spec.
  expect(await query(`
    UPDATE account_terminations
    SET created_at=now()-interval '15 days', scheduled_for=now()-interval '1 day'
    WHERE id=$1 AND cancelled_at IS NULL AND finalized_at IS NULL RETURNING id
  `, [requested.id])).toEqual([{ id: requested.id }]);

  await expect.poll(termination, { timeout: 90_000 }).toMatchObject({
    status: 'closed', finalized_at: expect.any(Date), resolution: 'FINALIZE',
    disposed_at: null, has_address_digests: true,
  });
  await login(page, lang, account);
  await expect(page).toHaveURL(route(lang, 'login'));
  await expect(page.locator('main [role=alert]')).toBeVisible();

  const retained = await personalRows(account.id);
  expect(retained).toMatchObject({ tickets: 1, messages: 1, consents: 1 });
  expect(await query(`
    SELECT body FROM notifications WHERE account_id=$1 AND subject='Owner message'
  `, [account.id])).toEqual([{ body: 'Personal notice' }]);
  expect(retained.security_events).toBeGreaterThan(0);

  // The retention PostgreSQL test uses the finalized timestamp to model elapsed age.
  const ageClosure = async hours => {
    expect(await query(`
      UPDATE account_terminations SET finalized_at=clock_timestamp()-make_interval(hours=>$2)
      WHERE id=$1 AND finalized_at IS NOT NULL AND disposed_at IS NULL RETURNING id
    `, [requested.id, hours])).toEqual([{ id: requested.id }]);
  };
  await ageClosure(719);
  await runRetention();
  expect(await termination()).toMatchObject({ disposed_at: null, audit_action: null });
  expect(await personalRows(account.id)).toEqual(retained);

  await ageClosure(720);
  await runRetention();
  expect(await termination()).toMatchObject({
    status: 'closed', resolution: 'FINALIZE', disposed_at: expect.any(Date),
    has_address_digests: false, audit_action: 'identity.account_disposed', audit_target: 'platform-retention',
  });
  expect(await personalRows(account.id)).toEqual({
    tickets: 0, messages: 0, notifications: 0, security_events: 0, consents: 0,
  });
  expect(await personalRows(other.id)).toEqual(otherRows);
});
