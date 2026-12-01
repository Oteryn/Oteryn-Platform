import { expect, test } from '../fixtures.mjs';
import { heading, openPage, quality, refusal, ui } from './checks.mjs';

test('client guide and download channels disclose the absence of a verified package', async ({ page }, info) => {
  const lang = info.project.metadata.locale;
  const other = lang === 'pl' ? 'en' : 'pl';
  const words = ui(lang);
  const download = `/${lang}/download`;
  await openPage(page, lang, `/${lang}/start`);
  await heading(page, lang === 'pl' ? 'Pierwsze kroki' : 'Getting started');
  await expect(page.getByRole('heading', { name: words['onboarding-guide'], exact: true })).toBeVisible();
  await expect(page.getByRole('main')).toContainText(words['onboarding-check-package']);
  const install = page.locator('main section').filter({
    has: page.getByRole('heading', { name: words['onboarding-install'], exact: true }),
  });
  await install.locator(`a[href="${download}"]`).click();

  await expect(page).toHaveURL(download);
  await heading(page, words['shell-downloads']);
  await expect(page.getByRole('main')).toContainText(words['onboarding-unavailable']);
  await expect(page.locator('main a[href="?channel=stable"]')).toHaveAttribute('aria-current', 'page');
  await expect(page.locator('main a[href*="/download/"]')).toHaveCount(0);
  await quality(page, lang);
  await page.getByRole('main').getByRole('link', { name: words['onboarding-beta'], exact: true }).click();

  await expect(page).toHaveURL(`${download}?channel=beta`);
  await expect(page.locator('main a[href="?channel=beta"]')).toHaveAttribute('aria-current', 'page');
  await expect(page.getByRole('main')).toContainText(words['onboarding-unavailable']);
  await expect(page.locator('main a[href*="/download/"]')).toHaveCount(0);
  await quality(page, lang);
  await page.locator(`footer a[hreflang="${other}"]`).click();

  await expect(page).toHaveURL(`/${other}/download?channel=beta`);
  await heading(page, ui(other)['shell-downloads']);
  await expect(page.getByRole('main')).toContainText(ui(other)['onboarding-unavailable']);
  await expect(page.locator('main a[href="?channel=beta"]')).toHaveAttribute('aria-current', 'page');
  await quality(page, other);
});

for (const channel of ['stable', 'beta']) {
  test(`downloads refuse missing ${channel} releases and package URLs`, async ({ page }, info) => {
    const lang = info.project.metadata.locale;
    for (const path of [`/${lang}/download/${channel}`, `/${lang}/download/${channel}/e2e-missing/linux/x86_64`]) {
      const response = await openPage(page, lang, path, 404);
      expect(response.headers().location, path).toBeUndefined();
      await refusal(page, lang, 404);
    }
  });
}

const legal = [
  ['terms', 'Regulamin Oteryn', 'Terms of Service', 'poważnego lub uporczywego naruszenia', 'serious or persistent violations'],
  ['privacy', 'Polityka prywatności', 'Privacy Policy', 'pięć pierwszych znaków szesnastkowych skrótu SHA-1', 'first five hexadecimal characters of the password’s SHA-1 hash'],
  ['cookies', 'Polityka plików cookie', 'Cookie Policy', '0000000000', '0000000000'],
];

for (const [slug, plTitle, enTitle, plClause, enClause] of legal) {
  test(`legal ${slug} shows the full localized edition`, async ({ page }, info) => {
    const lang = info.project.metadata.locale;
    const path = `/${lang}/legal/${slug}`;
    const title = lang === 'pl' ? plTitle : enTitle;
    const clause = lang === 'pl' ? plClause : enClause;
    if (slug === 'cookies') {
      await openPage(page, lang, path);
    } else {
      await page.goto(`/${lang}/`);
      const link = page.locator(`footer a[href="${path}"]`);
      await expect(link).toBeVisible();
      await link.click();
      await quality(page, lang);
    }
    await expect(page).toHaveURL(path);
    await heading(page, title);
    const article = page.locator('main article');
    await expect(article).toBeVisible();
    await expect(article).toContainText(clause);
    await expect(article.getByRole('heading', { level: 2 }).first()).toBeVisible();
    await expect(page.getByRole('note')).toContainText(lang === 'pl' ? 'Wersja robocza' : 'Draft');
  });
}
