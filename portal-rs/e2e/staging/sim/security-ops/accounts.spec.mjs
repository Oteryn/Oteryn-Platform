import {
  expect, fixtureAccount, get, localized, login, navigate, openContext, stagingOrigin, status, submit, test,
} from './helpers.mjs';

test('a player signs out their other browser and a stale tab cannot repeat it', async ({ page, browser, origin }, info) => {
  const lang = info.project.metadata.language;
  const sessions = `/${lang}/account/sessions`;
  const account = fixtureAccount('STAGING_PLAYER');
  expect(await login(page, lang, account)).toBe(`/${lang}/`);

  const secondContext = await openContext(browser, info, origin);
  try {
    const second = await secondContext.newPage();
    expect(await login(second, lang, account)).toBe(`/${lang}/`);
    status(await navigate(page, sessions), 200, 'first browser sessions');
    status(await navigate(second, sessions), 200, 'second browser sessions');
    const heading = localized(lang, 'Sesje web', 'Web sessions');
    const entries = 'main > ul:first-of-type form[method="post"]';
    await expect(page.getByRole('heading', { level: 1 })).toHaveText(heading);
    await expect(second.getByRole('heading', { level: 1 })).toHaveText(heading);
    await expect(page.locator(entries)).toHaveCount(2);
    await expect(second.locator(entries)).toHaveCount(2);

    const current = localized(lang, 'Ta sesja', 'This session');
    const staleTab = await page.context().newPage();
    status(await navigate(staleTab, sessions), 200, 'second tab sessions');
    const staleForm = 'main > ul:first-of-type li'
      + `:not(:has-text("${current}")) form[method="post"]`;
    await expect(staleTab.locator(staleForm)).toHaveCount(1);

    const allOthers = 'main form[action$="/sessions/others"]';
    status((await submit(page, allOthers, {})).status(), 302, 'sign out other sessions');
    await expect(page.locator('main [role="status"]')).toHaveText(
      localized(lang, 'Sesje zostały wylogowane.', 'Sessions signed out.'));
    const denied = await get(second.request, origin, sessions);
    expect(denied.status(), 'revoked browser is denied on its next request').toBe(302);
    expect(denied.headers().location).toBe(`/${lang}/login`);
    await navigate(second, sessions);
    await expect(second).toHaveURL(`/${lang}/login`);

    status((await submit(staleTab, staleForm, {})).status(), 302, 'stale session form');
    await expect(staleTab.locator('main [role="status"]')).toHaveText(localized(lang,
      'Wybrana sesja jest nieaktywna lub niedostępna.', 'The selected session is inactive or unavailable.'));
    status((await page.reload()).status(), 200, 'remaining session after reload');
    await expect(page.locator(entries)).toHaveCount(1);
    await expect(page.getByRole('heading', { name: localized(lang,
      'Wylogowano pozostałe sesje', 'Other sessions signed out'), exact: true }).first()).toBeVisible();

    const staff = await get(page.request, origin, '/admin/roles');
    status(staff.status(), origin === stagingOrigin(true) ? 403 : 404, 'player role administration');
    status((await submit(page, 'main form[action$="/sessions/all"]', {})).status(), 302,
      'sign out remaining fixture session');
    await expect(page).toHaveURL(`/${lang}/login`);
  } finally {
    await secondContext.close();
  }
});
