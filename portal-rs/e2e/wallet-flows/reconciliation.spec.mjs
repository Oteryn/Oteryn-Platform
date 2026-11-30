import { createHash } from 'node:crypto';
import { expect, test } from '../fixtures.mjs';
import { submit } from '../helpers.mjs';
import { query, seededLogin, seededMfaAccount, seededStaff } from '../staff-rbac-helpers.mjs';
import { uuid7 } from '../staff-commerce-helpers.mjs';
import { value } from './helpers.mjs';

const path = '/admin/commerce/reconciliation';
const note = 'Checked both amounts against the sandbox statement.';
const labels = {
  pl: {
    title: 'Otwarte rozbieżności płatności', mismatch: 'Niezgodność kwoty lub waluty',
    local: 'Dane lokalne (najmniejsze jednostki waluty)', provider: 'Dane Stripe (najmniejsze jednostki waluty)',
  },
  en: {
    title: 'Open payment discrepancies', mismatch: 'Amount or currency mismatch',
    local: 'Local evidence (minor currency units)', provider: 'Stripe evidence (minor currency units)',
  },
};

async function seedDiscrepancies() {
  const merchant = `acct_${uuid7().replaceAll('-', '')}`;
  const references = ['ch_matchreview', 'ch_keepopen'].map(prefix => `${prefix}${merchant.slice(5)}`);
  return query(
    `WITH run AS (
       INSERT INTO payment_reconciliation_runs(environment,merchant,window_start,window_end)
       VALUES('stripe:testing',$1,now()-interval '2 days',now()-interval '1 day') RETURNING id
     )
     INSERT INTO payment_reconciliation_discrepancies
       (first_run_id,environment,merchant,kind,reference,reason,local_evidence,provider_evidence,evidence_sha256)
     SELECT run.id,'stripe:testing',$1,'charge',ref,'amount_mismatch',
       '{"fact":{"amount":250,"currency":"PLN"}}','{"fact":{"amount":200,"currency":"PLN"}}',$3
     FROM run CROSS JOIN unnest($2::text[]) AS refs(ref)
     RETURNING id,reference`,
    [merchant, references, createHash('sha256').update('250 PLN / 200 PLN').digest('hex')],
  );
}

test('staff reviews open payment discrepancies and resolves just one with an audited note', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const copy = labels[lang];
  const staff = await seededStaff(page, lang, 'platform_admin');
  const [resolved, open] = await seedDiscrepancies();
  await page.goto('/admin/commerce');
  await page.getByRole('link', { name: copy.title }).click();
  await expect(page.getByRole('heading', { level: 1 })).toHaveText(copy.title);
  const card = discrepancy => page.locator('main article').filter({ hasText: discrepancy.reference });
  await expect(card(resolved)).toContainText(copy.mismatch);
  await expect(value(card(resolved), copy.local)).toHaveText('250 PLN');
  await expect(value(card(resolved), copy.provider)).toHaveText('200 PLN');
  await expect(card(open)).toBeVisible();

  await submit(page, `form[action="${path}/${resolved.id}/resolve"]`, { note });
  await expect(page).toHaveURL(path);
  await expect(card(resolved)).toHaveCount(0);
  await expect(card(open)).toBeVisible();
  expect(await query(
    'SELECT resolved_at,resolved_by,resolution_note FROM payment_reconciliation_discrepancies WHERE id=$1',
    [resolved.id],
  )).toEqual([{ resolved_at: expect.any(Date), resolved_by: staff, resolution_note: note }]);
  expect(await query(
    `SELECT actor,before,after FROM audit_log
     WHERE action='commerce.payment_reconciliation.resolved' AND target=$1`, [resolved.id],
  )).toEqual([{
    actor: staff, before: { status: 'open' },
    after: { status: 'resolved', note_sha256: createHash('sha256').update(note).digest('hex') },
  }]);
  expect(await query(
    'SELECT resolved_at,resolved_by,resolution_note FROM payment_reconciliation_discrepancies WHERE id=$1',
    [open.id],
  )).toEqual([{ resolved_at: null, resolved_by: null, resolution_note: null }]);
});

test('a signed-in player with MFA cannot read or resolve staff payment discrepancies', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const player = await seededMfaAccount(lang);
  await seededLogin(page, lang, player);
  const [open] = await seedDiscrepancies();
  const response = await page.goto(path);
  expect(response.status()).toBe(403);
  await expect(page.getByText(open.reference)).toHaveCount(0);

  await page.goto(`/${lang}/account/sudo`);
  const csrf = await page.locator('main form input[name=_csrf]').inputValue();
  const resolution = `${path}/${open.id}/resolve`;
  const refused = await page.request.post(resolution, {
    form: { note, _csrf: csrf },
    headers: { origin: new URL(page.url()).origin },
    maxRedirects: 0,
  });
  expect(refused.status()).toBe(403);
  expect(await refused.text()).not.toContain(open.reference);
  expect(await query(
    'SELECT resolved_at,resolved_by,resolution_note FROM payment_reconciliation_discrepancies WHERE id=$1',
    [open.id],
  )).toEqual([{ resolved_at: null, resolved_by: null, resolution_note: null }]);
  expect(await query(
    `SELECT target FROM audit_log WHERE actor=$1 AND action='admin.access.denied' AND target IN ($2,$3)
     ORDER BY target`, [player.id, path, resolution],
  )).toEqual([{ target: path }, { target: resolution }]);
});
