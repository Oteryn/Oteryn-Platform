import AxeBuilder from '@axe-core/playwright';
import {test, expect} from '../../fixtures.mjs';
import {gamePost, uuid7} from '../../game-sim-helpers.mjs';
import {login} from '../../helpers.mjs';
import {seedAccount} from '../../security/auth-fixtures.mjs';
import {query} from '../../staff-rbac-helpers.mjs';

const copy = {
  en: {
    age: 'Account age (whole years)',
    loyalty: 'Loyalty points',
    profile: 'Profile to display your selections',
    ranking: 'Visible character for the loyalty ranking',
    save: 'Save selections',
    denied: 'You do not have permission to view this page.',
    invalid: 'Some information could not be accepted. Check your input and try again.',
  },
  pl: {
    age: 'Wiek konta (pełne lata)',
    loyalty: 'Punkty lojalności',
    profile: 'Profil pokazujący wybrane odznaki i osiągnięcia',
    ranking: 'Widoczna postać do rankingu lojalności',
    save: 'Zapisz wybór',
    denied: 'Nie masz uprawnień do wyświetlenia tej strony.',
    invalid: 'Niektóre informacje nie zostały zaakceptowane. Sprawdź dane i spróbuj ponownie.',
  },
};

async function seedVisibleCharacter(account) {
  const [world] = await query("SELECT id FROM world_status WHERE name='Local Bazaar World'");
  const character = uuid7();
  const response = await fetch(`${process.env.PORTAL_E2E_GAME_CLOSURE_CONTROL_URL}/portfolio`, {
    method: 'POST',
    headers: {'content-type': 'application/json'},
    body: JSON.stringify({account_id: account.id, character_id: character, world_id: world.id}),
  });
  expect(response.status, 'Game publishes the player roster').toBe(200);
  const {name} = await response.json();
  await query('INSERT INTO character_profiles(account_id,character_id,hidden) VALUES($1,$2,false)',
    [account.id, character]);

  const [{epoch}] = await query('SELECT COALESCE(highest_epoch,1)::text AS epoch FROM public_projection_state WHERE id=1');
  const time = String(Math.floor(Date.now() / 1000));
  const authority = {
    contract_version: 1, source_authority: process.env.PORTAL_PUBLIC_PROJECTIONS_AUTHORITY,
    projection_epoch: epoch,
  };
  const peer = 'panel-public-projections';
  const profile = await gamePost('/internal/v1/game-public/character-profile', {
    ...authority, operation: 'PublishCharacterProfileV1', character_id: character,
    projection_revision: '1', source_observed_at: time,
    profile: [{world_id: world.id, name, vocation: 4, level: '42', guild: [], guild_visible: false}],
  }, peer);
  expect(profile.status, 'Game publishes the public character profile').toBe(200);
  const watermark = await gamePost('/internal/v1/game-public/watermark', {
    ...authority, operation: 'PublishPublicProjectionWatermarkV1', family: 'character_profile',
    complete_through: time, observed_at: time,
  }, peer);
  expect(watermark.status, 'Game completes the public character feed').toBe(200);
  return {character, name};
}

async function expectNoHorizontalOverflow(page, width) {
  const layout = await page.evaluate(() => ({
    viewport: window.innerWidth,
    document: document.documentElement.scrollWidth,
  }));
  expect(layout.viewport).toBe(width);
  expect(layout.document).toBeLessThanOrEqual(width);
}

test('a player can publish an eligible badge using the keyboard @layout @i18n', async ({page, browser}, info) => {
  const {locale: lang} = info.project.metadata;
  const labels = copy[lang];
  const account = await seedAccount(lang);
  await login(page, lang, account);
  const {character, name} = await seedVisibleCharacter(account);
  const alias = '/account/badges';
  const localized = `/${lang}${alias}`;
  const width = info.project.use.viewport.width;

  expect((await page.goto(alias)).status()).toBe(200);
  await expect(page).toHaveURL(new URL(alias, page.url()).href);
  await expect(page.locator('html')).toHaveAttribute('lang', lang);
  const form = page.locator('main form[method=post]');
  const age = form.getByRole('checkbox', {name: `${labels.age}: 0`, exact: true});
  const loyalty = form.getByRole('checkbox', {name: `${labels.loyalty}: 0`, exact: true});
  const profile = form.getByRole('combobox', {name: labels.profile, exact: true});
  const ranking = form.getByRole('combobox', {name: labels.ranking, exact: true});
  const save = form.getByRole('button', {name: labels.save, exact: true});
  for (const control of await form.locator('input:not([type=hidden]), select, button').all()) {
    await expect(control).toHaveAccessibleName(/\S/);
  }
  await expectNoHorizontalOverflow(page, width);
  const audit = await new AxeBuilder({page}).include('main').analyze();
  expect(audit.violations.filter(violation => ['serious', 'critical'].includes(violation.impact))).toEqual([]);

  const visitor = await browser.newContext({viewport: {width, height: 900}, locale: lang});
  try {
    const publicPage = await visitor.newPage();
    const publicUrl = new URL(`/${lang}/characters/${encodeURIComponent(name)}`, page.url()).href;
    const badgeTerm = publicPage.locator('main dt').and(publicPage.getByText(labels.age, {exact: true}));
    expect((await publicPage.goto(publicUrl)).status()).toBe(200);
    await expect(publicPage.getByRole('heading', {name, exact: true})).toBeVisible();
    await expect(badgeTerm).toHaveCount(0);

    await expect(age).not.toBeChecked();
    await age.focus();
    await page.keyboard.press('Tab');
    await expect(loyalty).toBeFocused();
    await page.keyboard.press('Shift+Tab');
    await expect(age).toBeFocused();
    await page.keyboard.press('Space');
    await expect(age).toBeChecked();
    await page.keyboard.press('Tab');
    await page.keyboard.press('Tab');
    await expect(profile).toBeFocused();
    await page.keyboard.press('ArrowDown');
    await expect(profile).toHaveValue(character);
    await page.keyboard.press('Tab');
    await expect(ranking).toBeFocused();
    await page.keyboard.press('Tab');
    await expect(save).toBeFocused();
    const [posted] = await Promise.all([
      page.waitForResponse(reply => reply.request().isNavigationRequest()
        && reply.request().method() === 'POST' && new URL(reply.url()).pathname === alias),
      page.keyboard.press('Enter'),
    ]);
    expect(posted.status()).toBe(303);
    expect(posted.headers().location).toBe(localized);
    await expect(page).toHaveURL(new URL(localized, page.url()).href);
    expect((await page.reload()).status()).toBe(200);
    await expect(age).toBeChecked();
    await expect(profile).toHaveValue(character);

    expect((await publicPage.reload()).status()).toBe(200);
    await expect(badgeTerm).toBeVisible();
    await expect(badgeTerm.locator('xpath=following-sibling::dd[1]')).toHaveText('0');
    await expect(publicPage.locator('main dt').and(publicPage.getByText(labels.loyalty, {exact: true}))).toHaveCount(0);
    await expectNoHorizontalOverflow(publicPage, width);
  } finally {
    await visitor.close();
  }
});

test('the badge form refuses an unearned badge and selections above the limit @i18n', async ({page}, info) => {
  const {locale: lang} = info.project.metadata;
  const target = `/${lang}/account/badges`;
  const account = await seedAccount(lang);
  await login(page, lang, account);
  expect((await page.goto(target)).status()).toBe(200);
  const form = page.locator('main form[method=post]');
  const premium = form.locator('[name=badge][value=premium]');
  await expect(premium).toBeDisabled();
  const badgeKeys = await form.locator('input[name=badge]').evaluateAll(inputs => inputs.map(input => input.value));
  expect(badgeKeys).toHaveLength(5);
  const fields = await form.evaluate(element => [...new FormData(element)]);
  for (const {keys, status, message} of [
    {keys: ['premium'], status: 403, message: copy[lang].denied},
    {keys: badgeKeys, status: 422, message: copy[lang].invalid},
  ]) {
    const payload = new URLSearchParams(fields);
    for (const key of keys) payload.append('badge', key);
    const response = await page.request.post(target, {
      data: payload.toString(),
      headers: {
        origin: new URL(page.url()).origin,
        accept: 'text/html',
        'content-type': 'application/x-www-form-urlencoded',
      },
      maxRedirects: 0,
    });
    expect(response.status(), keys.join(', ')).toBe(status);
    expect(await response.text()).toContain(message);
    expect(await query('SELECT badge_keys FROM account_badge_selections WHERE account_id=$1', [account.id])).toEqual([]);
  }
});
