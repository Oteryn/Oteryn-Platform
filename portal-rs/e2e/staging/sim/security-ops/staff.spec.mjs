import { expect, localized, navigate, openContext, staffLogin, stagingOrigin, status, submit, test } from './helpers.mjs';

function unavailable(route) {
  test.info().annotations.push({ type: 'staging limitation', description: `${route} unavailable` });
}

async function roleBoundary(page, path, optional = false) {
  const code = await navigate(page, path);
  if (optional && code === 404) {
    unavailable(path);
    return;
  }
  status(code, 403, path);
}

test('security and operations stay within their assigned roles', async ({ browser }, info) => {
  const lang = info.project.metadata.language;
  const origin = stagingOrigin(true);
  const securityContext = await openContext(browser, info, origin);
  try {
    const page = await securityContext.newPage();
    await staffLogin(page, lang, 'security');
    const accessPath = `/admin/console/access?lang=${lang}`;
    status(await navigate(page, accessPath), 200, 'security access panel');
    await expect(page.getByRole('heading', { level: 1 })).toHaveText(
      localized(lang, 'Dostęp', 'Access'));
    await expect(page.getByText('security_admin: audit.view', { exact: true })).toBeVisible();
    await expect(page.getByText('operations: downloads.manage', { exact: true })).toBeVisible();

    const auditPath = `/admin/console/audit?lang=${lang}`;
    status(await navigate(page, auditPath), 200, 'security audit panel');
    await expect(page.getByRole('heading', { level: 1 })).toHaveText(localized(lang, 'Audyt', 'Audit'));
    status((await submit(page, 'main form[method="get"]', { request_id: 'invalid' })).status(),
      400, 'malformed audit request ID');
    const deniedAudit = `${auditPath}&operation=admin.access.denied&target=%2Fadmin%2Froles`;
    await roleBoundary(page, '/admin/players', true);
    await roleBoundary(page, '/admin/moderation/enforcement', true);
    await roleBoundary(page, '/admin/world');
    const deniedRows = page.locator('main section li').filter({ hasText: 'admin.access.denied' });
    status(await navigate(page, deniedAudit), 200, 'filtered security audit');
    const beforeDenial = new Set(await deniedRows.allTextContents());

    const opsContext = await openContext(browser, info, origin);
    try {
      const operations = await opsContext.newPage();
      await staffLogin(operations, lang, 'operations');
      await roleBoundary(operations, '/admin/roles');
      status((await page.reload()).status(), 200, 'security audit reload after operations refusal');
      const afterDenial = await deniedRows.allTextContents();
      expect(afterDenial.some(row => !beforeDenial.has(row)), 'security sees the new role access refusal').toBe(true);
      await roleBoundary(operations, auditPath);
      await roleBoundary(operations, '/admin/players', true);
      await roleBoundary(operations, '/admin/moderation/enforcement', true);
      await roleBoundary(operations, '/admin/analytics/health', true);

      const catalog = '/admin/world';
      status(await navigate(operations, catalog), 200, 'operations catalog');
      const title = localized(lang, 'Świat gry', 'Game world');
      await expect(operations.getByRole('heading', { level: 1 })).toHaveText(title);
      const active = operations.locator('main > p').filter({
        hasText: localized(lang, /^Aktywna wersja:/, /^Active version:/),
      });
      await expect(active).toBeVisible();
      const version = (await active.locator('code').allTextContents())[0]?.trim();
      status(await navigate(operations, `${catalog}?page=0`), 422, 'catalog page outside range');
      status(await navigate(operations, `${catalog}?version=invalid`), 400, 'malformed catalog version');
      status(await navigate(operations, catalog), 200, 'catalog after bad input');
      await expect(operations.getByRole('heading', { level: 1 })).toHaveText(title);
      if (version) {
        await expect(operations.getByRole('button', { name: localized(lang, 'Sprawdź', 'Inspect') })).toBeVisible();
        status(await navigate(operations, `${catalog}?version=${encodeURIComponent(version)}`), 200, 'active version inspection');
        await expect(operations.getByRole('heading', { name: localized(lang, 'Wyniki walidacji', 'Validation results') })).toBeVisible();
        await expect(operations.locator('form[method="post"]:has(input[name="action"][value="publish"])'))
          .toHaveCount(0);
      }
      status(await navigate(operations, catalog), 200, 'catalog remains readable');
      if (version) await expect(active.locator('code')).toHaveText(version);
      else await expect(active.locator('code')).toHaveCount(0);
    } finally {
      await opsContext.close();
    }
  } finally {
    await securityContext.close();
  }
});
