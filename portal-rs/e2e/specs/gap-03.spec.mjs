import {createHash} from 'node:crypto';
import {readFileSync} from 'node:fs';
import {test as base, expect} from '../fixtures.mjs';
import {withDownloadChannelPointers} from '../gameapi-helpers.mjs';
import {publishFixtures} from '../support/publish-release-fixtures.mjs';

const test = base.extend({
  downloadChannelPointers: [async ({}, use) => {
    await withDownloadChannelPointers(() => use());
  }, {auto: true}],
});

const copy = {
  en: {home: 'Get the client', download: 'Client downloads', guide: 'Client setup guide', update: 'Update or repair the client',
    recovery: 'Account recovery and support', unavailable: 'No verified release is available for this channel.',
    package: 'Download Windows (x86_64)'},
  pl: {home: 'Pobierz klienta', download: 'Pobierz klienta', guide: 'Jak zainstalować klienta', update: 'Aktualizacja i naprawa klienta',
    recovery: 'Odzyskiwanie konta i pomoc', unavailable: 'W tym kanale nie ma zweryfikowanego wydania.',
    package: 'Pobierz Windows (x86_64)'},
};

test('a new player finds the signed client and follows setup and recovery', async ({page}, info) => {
  const lang = info.project.metadata.locale;
  const label = copy[lang];

  expect((await page.goto(`/${lang}/`)).status()).toBe(200);
  const entry = page.locator('#jak-zaczac').getByRole('link', {name: label.home, exact: true});
  await expect(entry).toHaveAttribute('href', `/${lang}/download`);
  await publishFixtures();
  await entry.click();
  await expect(page).toHaveURL(new RegExp(`/${lang}/download$`));
  const main = page.getByRole('main');
  await expect(main.getByRole('heading', {level: 1})).toHaveText(label.download);
  await expect(main).toContainText('1.0.0');

  const bytes = Buffer.from('package');
  const digest = createHash('sha256').update(bytes).digest('hex');
  await expect(main).toContainText(digest);
  const artifact = main.getByRole('link', {name: label.package});
  const artifactPath = `/${lang}/download/stable/rel-a/windows/x86_64`;
  await expect(artifact).toHaveAttribute('href', artifactPath);
  const expectedPackage = `https://downloads.oteryn.com/updates/stable/targets/channels/stable/releases/rel-a/windows/x86_64/${digest}.client.zip`;

  // Follow the real portal request up to its package-origin handoff, then serve the
  // bytes from the signed fixture in place of the distribution origin.
  await page.route(`**${artifactPath}`, async route => {
    const redirect = await route.fetch({maxRedirects: 0});
    expect(redirect.status()).toBe(307);
    expect(redirect.headers().location).toBe(expectedPackage);
    expect(redirect.headers()['cache-control']).toBe('no-store');
    await route.fulfill({status: 200, body: bytes, headers: {
      'content-type': 'application/octet-stream', 'content-disposition': 'attachment; filename="client.zip"',
    }});
  }, {times: 1});
  const downloaded = page.waitForEvent('download');
  await artifact.click();
  const file = await downloaded;
  expect(file.suggestedFilename()).toBe('client.zip');
  expect(createHash('sha256').update(readFileSync(await file.path())).digest('hex')).toBe(digest);

  for (const suffix of ['/download?channel=preview', '/download/stable/bad%20build/windows/x86_64']) {
    const response = await page.request.get(`/${lang}${suffix}`);
    expect(response.status()).toBe(400);
  }
  expect((await page.request.get(`/${lang}/download/stable/unknown/windows/x86_64`)).status()).toBe(404);
  const betaLink = main.locator('a[href$="?channel=beta"]');
  await betaLink.click();
  await expect(page).toHaveURL(new RegExp(`/${lang}/download\\?channel=beta$`));
  await expect(main).toContainText(label.unavailable);
  await expect(main.locator('a[href*="/download/beta/"]')).toHaveCount(0);
  await expect(main).not.toContainText('Unverified fixture');

  const other = lang === 'pl' ? 'en' : 'pl';
  const switchLanguage = locale => page.locator(`footer a[hreflang="${locale}"]`);
  await expect(switchLanguage(other)).toHaveAttribute('href', `/${other}/download?channel=beta`);
  await switchLanguage(other).click();
  await expect(main).toContainText(copy[other].unavailable);
  await switchLanguage(lang).click();
  await expect(main).toContainText(label.unavailable);

  await main.getByRole('link', {name: label.guide, exact: true}).click();
  await expect(page).toHaveURL(new RegExp(`/${lang}/start$`));
  await expect(main.getByRole('heading', {level: 2, name: label.guide, exact: true})).toBeVisible();
  await expect(main.getByRole('heading', {name: label.update})).toBeVisible();
  const recovery = main.getByRole('link', {name: label.recovery, exact: true});
  await expect(recovery).toHaveAttribute('href', `/${lang}/support`);
  await recovery.click();
  await expect(page).toHaveURL(new RegExp(`/${lang}/support$`));
  await main.locator(`a[href="/${lang}/forgot-password"]`).click();
  await expect(main.locator(`form[action="/${lang}/forgot-password"]`)).toBeVisible();
});

test('i18n-parity for the onboarding pages', async ({page}, info) => {
  const lang = info.project.metadata.locale;
  await publishFixtures();
  for (const [route, heading] of [['download', copy[lang].download], ['start', lang === 'pl' ? 'Pierwsze kroki' : 'Getting started']]) {
    expect((await page.goto(`/${lang}/${route}`)).status()).toBe(200);
    await expect(page.locator('html')).toHaveAttribute('lang', lang);
    const main = page.getByRole('main');
    await expect(main.getByRole('heading', {level: 1})).toHaveText(heading);
    await expect(page.locator(`footer a[hreflang="${lang === 'pl' ? 'en' : 'pl'}"][href$="/${route}"]`)).toBeVisible();
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(info.project.use.viewport.width);
    expect((await main.locator('h2, p, a, li').allTextContents()).map(value => value.trim())).not.toContain('');
    if (route === 'download') {
      await expect(main.locator('code')).toHaveText(createHash('sha256').update('package').digest('hex'));
    }
  }
  const read = file => readFileSync(new URL(`../../${file}`, import.meta.url), 'utf8');
  const templates = ['downloads/index.html', 'downloads/start.html', 'downloads/setup.html', 'pages/start.html', 'components/thais-guide.html'];
  const keys = new Set(templates.flatMap(file => [...read(`templates/${file}`)
    .matchAll(/chrome\.text\("(onboarding-[\w-]+)"\)/g)].map(([, key]) => key)));
  expect(keys.size).toBeGreaterThan(0);
  for (const locale of ['pl', 'en']) {
    const translations = new Map([...read(`crates/ui/i18n/${locale}.ftl`)
      .matchAll(/^(onboarding-[\w-]+)[ \t]*=[ \t]*(.*)$/gm)].map(([, key, value]) => [key, value.trim()]));
    expect([...translations.keys()].sort(), locale).toEqual([...keys].sort());
    for (const key of keys) expect(translations.get(key), `${locale} ${key}`).toBeTruthy();
  }
});
