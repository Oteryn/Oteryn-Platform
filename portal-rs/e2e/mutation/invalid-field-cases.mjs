import { readFileSync } from 'node:fs';
import { test, expect } from '../fixtures.mjs';
import { query, seededStaff } from '../staff-rbac-helpers.mjs';
import { prepare, sendForm } from './matrix-helpers.mjs';

const groups = JSON.parse(readFileSync(new URL('./invalid-fields.json', import.meta.url), 'utf8'));

async function statusForm(page, lang, selector, values) {
  const staffId = await seededStaff(page, lang, 'platform_admin');
  expect((await page.goto(`/admin/status?lang=${lang}`)).status()).toBe(200);
  return {
    staffId,
    form: await prepare(page, selector, {
      message_en: 'Investigating the service.', message_pl: 'Sprawdzamy działanie usługi.', ...values,
    }),
  };
}

const fixtures = {
  'status-incident': (page, lang) => statusForm(page, lang, '#create-incident', {
    title_en: 'Service disruption', title_pl: 'Zakłócenie usługi',
  }),
  'status-maintenance': (page, lang) => {
    const minute = offset => new Date(Date.now() + offset * 60_000).toISOString().slice(0, 16);
    return statusForm(page, lang, '#schedule-maintenance', { starts_at: minute(60), ends_at: minute(120) });
  },
};

for (const { fixture, action, cases } of groups) {
  test(`@invalid-field admin ${action}`, async ({ page }, info) => {
    const { staffId, form: { url, fields } } = await fixtures[fixture](page, info.project.metadata.locale);
    expect(new URL(url).pathname).toBe(action);
    for (const { field, value, status, error } of cases) {
      const description = value === undefined ? 'missing required field' : 'malformed field';
      await test.step(`${description}: ${field}`, async () => {
        expect(fields).toHaveProperty(field);
        const submitted = { ...fields };
        if (value === undefined) delete submitted[field];
        else submitted[field] = value;
        const response = await sendForm(page, url, submitted);
        expect(response.status()).toBe(status);
        expect(await response.text()).toBe(error);
      });
    }
    expect(await query(`SELECT action FROM audit_log
      WHERE actor=$1 AND action LIKE 'status.%'`, [staffId])).toEqual([]);
  });
}
