import { randomUUID } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import { test, expect } from '../fixtures.mjs';
import { login, submit } from '../helpers.mjs';
import { seedAccount } from '../security/auth-fixtures.mjs';
import { query } from '../staff-rbac-helpers.mjs';
import { entitlementExportSection, exportSections } from './export-sections.mjs';
import { createAccountTicket, enableSudo, expectSignedIn } from './helpers.mjs';

test.use({ trace: 'off', screenshot: 'off' });

async function seedExportRows(account) {
  const reference = randomUUID();
  await query(`
    INSERT INTO account_backup_emails(account_id,email,verified_at)
    VALUES ($1,$2,clock_timestamp())
  `, [account.id, `backup-${reference}@local.test`]);
  await query(`
    INSERT INTO bazaar_saved_searches(account,name,query)
    VALUES ($1,$2,'world=local')
  `, [account.id, `Saved search ${reference}`]);
  await query(`
    INSERT INTO pd_journal_goals(id,account_id,kind,title)
    VALUES (uuidv7(),$1,'level',$2)
  `, [account.id, `Journal goal ${reference}`]);
  await query(`
    INSERT INTO notifications(account_id,category,subject,body)
    VALUES ($1,'support',$2,'Personal notification')
  `, [account.id, `Notification ${reference}`]);
  await query(`
    INSERT INTO account_consents(account_id,document_kind,document_version,ip)
    VALUES ($1,'play_session','export-e2e','192.0.2.100')
  `, [account.id]);
  await query(`
    WITH intent AS (
      INSERT INTO payment_intents(id,account_id,provider,provider_reference,amount,currency,state)
      VALUES (uuidv7(),$1,'fixture',$2,150,'EUR','succeeded') RETURNING id
    ), invoice AS (
      INSERT INTO invoices(id,intent_id,account_id,amount,currency)
      SELECT uuidv7(),id,$1,150,'EUR' FROM intent
    )
    INSERT INTO payment_events(id,provider,provider_event_id,intent_id,state)
    SELECT uuidv7(),'fixture',$2,id,'succeeded' FROM intent
  `, [account.id, reference]);
}

const projections = [
  ['consents', `
    SELECT document_kind,document_version,granted,accepted_at,
           CASE WHEN actor=account_id THEN actor END AS actor,source,host(ip) AS ip,legal_page_id,legal_locale
    FROM account_consents WHERE account_id=$1`],
  ['sessions', `
    SELECT created_at,last_seen_at,host(ip) AS ip,user_agent_summary AS device,absolute_expires_at AS expires_at
    FROM web_sessions WHERE account_id=$1`],
  ['security_events', `
    SELECT id,kind,device,ip,created_at,updated_at FROM security_events WHERE account_id=$1`],
  ['account_backup_emails', `
    SELECT email,verified_at,created_at,updated_at FROM account_backup_emails WHERE account_id=$1`],
  ['notifications', `
    SELECT id,category,subject,body,read_at,created_at FROM notifications WHERE account_id=$1`],
  ['tickets', `
    SELECT id,category,subject,status,lock_version,unread_reply,last_message_at,closed_at,created_at,updated_at
    FROM tickets WHERE account_id=$1`],
  ['ticket_messages', `
    SELECT m.id,m.ticket_id,m.author_kind,m.body,m.created_at,m.updated_at
    FROM ticket_messages m JOIN tickets t ON t.id=m.ticket_id WHERE t.account_id=$1 AND NOT m.internal`],
  ['bazaar_saved_searches', `
    SELECT name,query,created_at,updated_at FROM bazaar_saved_searches WHERE account=$1`],
  ['pd_journal_goals', `
    SELECT id,kind,title,remind_on,completed_at,created_at FROM pd_journal_goals WHERE account_id=$1`],
  ['payment_intents', `
    SELECT id,provider,provider_reference,amount,currency,state,created_at,updated_at
    FROM payment_intents WHERE account_id=$1`],
  ['invoices', `
    SELECT id,intent_id,amount,currency,created_at,updated_at FROM invoices WHERE account_id=$1`],
  ['payment_events', `
    SELECT e.id,e.provider,e.provider_event_id,e.intent_id,e.state,e.created_at,e.updated_at
    FROM payment_events e JOIN payment_intents p ON p.id=e.intent_id WHERE p.account_id=$1`],
];

test('the ordinary account export includes the full section inventory and owner records', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const account = await seedAccount(lang);
  const other = await seedAccount(lang);
  await seedExportRows(account);
  await seedExportRows(other);
  await login(page, lang, account);
  await expectSignedIn(page, lang, account);
  const ticketId = await createAccountTicket(page, lang, 'Export qualification', 'Owner message for export.');
  const internalNote = `Internal support note ${randomUUID()}`;
  await query(`
    INSERT INTO ticket_messages(ticket_id,author_account_id,author_kind,internal,body)
    VALUES ($1,$2,'staff',true,$3)
  `, [ticketId, other.id, internalNote]);
  await query(`
    WITH ticket AS (
      INSERT INTO tickets(account_id,request_key,category,subject)
      VALUES ($1,uuidv7(),'account','Foreign ticket') RETURNING id
    )
    INSERT INTO ticket_messages(ticket_id,author_account_id,author_kind,body)
    SELECT id,$1,'user','Foreign message' FROM ticket
  `, [other.id]);

  await enableSudo(page, lang, account);
  await page.goto(`/${lang}/account/privacy/export`);
  await expect(page.locator('main form[method=post]')).toBeVisible();
  const [download] = await Promise.all([
    page.waitForEvent('download'),
    submit(page, 'main form[method=post]'),
  ]);
  try {
    expect(download.suggestedFilename()).toBe('account-data.json');
    const contents = await readFile(await download.path(), 'utf8');
    const data = JSON.parse(contents);
    expect(data.schema_version).toBe(1);
    const [expected] = await query(`
      SELECT to_jsonb(profile) AS data FROM (
        SELECT id,email,email_verified_at,status,display_name,locale,mail_locale,character_profiles_hidden,
               journal_opted_out,login_mfa_required,public_account_association,public_status_visible,created_at,updated_at
        FROM accounts WHERE id=$1
      ) AS profile
    `, [account.id]);
    expect(data.account).toEqual(expected.data);
    const records = await readFile(new URL('../../crates/identity/src/export_records.rs', import.meta.url), 'utf8');
    const entitlementSection = entitlementExportSection(records);
    expect(Object.keys(data).sort()).toEqual(['schema_version', ...exportSections, entitlementSection].sort());
    expect(data[entitlementSection]).toEqual({ account_history: [], historical_character_issuance: [] });
    for (const section of exportSections) {
      if (section !== 'account') expect(Array.isArray(data[section]), section).toBe(true);
    }
    for (const [section, sql] of projections) {
      await test.step(`Compare ${section} with PostgreSQL`, async () => {
        const rows = await query(`SELECT to_jsonb(projected) AS data FROM (${sql}) AS projected`, [account.id]);
        expect(rows.length, `populated fixture for ${section}`).toBeGreaterThan(0);
        expect(data[section]).toHaveLength(rows.length);
        expect(data[section]).toEqual(expect.arrayContaining(rows.map(row => row.data)));
      });
    }
    expect(contents.includes(internalNote), 'the download excludes private staff notes').toBe(false);
    expect(contents.includes(other.email), 'the download excludes the other account').toBe(false);
  } finally {
    await download.delete();
  }
});
