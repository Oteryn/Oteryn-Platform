import { test, expect } from '../fixtures.mjs';
import { isolatedStaff, query, role, seededAccount } from '../staff-rbac-helpers.mjs';

test('staff submit the Platform audit filter and see the matching redacted difference', async ({ browser }, info) => {
  const lang = info.project.metadata.locale;
  const account = await seededAccount(lang);
  const staff = await isolatedStaff(browser, info, 'platform_admin', account);

  try {
    const permission = 'admin.access audit.view';
    const target = await role(staff.page, permission);
    const other = await role(staff.page, permission);
    const operation = 'rbac.role.created';
    const [{ request_id: requestId }] = await query(
      'SELECT request_id FROM audit_log WHERE action=$1 AND target=$2 AND actor=$3',
      [operation, target, account.id],
    );

    expect((await staff.page.goto(`/admin/console/audit?lang=${lang}`)).status()).toBe(200);
    const main = staff.page.locator('main');
    await expect(main).toContainText(other);
    const form = main.locator('form[method=get]');
    const filters = { request_id: requestId, admin: account.id, operation, target };
    for (const [name, value] of Object.entries(filters)) {
      await form.locator(`[name="${name}"]`).fill(value);
    }
    await form.getByRole('button').click();
    await expect(staff.page).toHaveURL(url => Object.entries({ lang, ...filters })
      .every(([name, value]) => url.searchParams.get(name) === value));
    for (const [name, value] of Object.entries(filters)) {
      await expect(form.locator(`[name="${name}"]`)).toHaveValue(value);
    }
    await expect(main.locator('li > p').filter({ hasText: requestId })).toContainText(operation);
    await expect(main).not.toContainText(other);
    const table = main.getByRole('table');
    await expect(table.getByRole('columnheader')).toHaveText(
      lang === 'pl' ? ['Pole', 'Przed', 'Po'] : ['Field', 'Before', 'After'],
    );
    await expect(table).toContainText('audit.view');
    await expect(table).not.toContainText(account.email);

    await form.locator('[name="target"]').fill(other);
    await form.getByRole('button').click();
    await expect(staff.page).toHaveURL(url => url.searchParams.get('target') === other);
    await expect(main.locator('li > p').filter({ hasText: requestId })).toHaveCount(0);
    await expect(table).toHaveCount(0);
  } finally {
    await staff.context.close();
  }
});
