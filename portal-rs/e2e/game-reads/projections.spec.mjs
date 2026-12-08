import {randomUUID} from 'node:crypto';
import {test, expect} from '../fixtures.mjs';
import {password, submit} from '../helpers.mjs';
import {GamePublishers} from '../game-publishers.mjs';
import {uuid7} from '../support/bazaar-game.mjs';

const game = () => new GamePublishers(process.env.PORTAL_E2E_GAME_DATA_REPORT);

async function open(page, publisher, path, status = 200) {
  const response = await page.goto(new URL(path, publisher.origin).href);
  expect(response.status(), path).toBe(status);
  return response;
}

async function signIn(page, publisher, lang, role) {
  const account = {
    email: `read-pages-${randomUUID()}@staging.invalid`, password: password(), locale: lang, role,
  };
  const {accountId} = publisher.seed('account', account);
  const mfa = role ? publisher.seed('account-mfa', {accountId, password: account.password}) : null;
  await open(page, publisher, `/${lang}/login`);
  await submit(page, 'main form', {email: account.email, password: account.password});
  if (mfa) {
    await expect(page).toHaveURL(/\/mfa\/challenge/);
    await submit(page, 'main form', {code: mfa.recoveryCodes[0]});
  }
  await expect(page).not.toHaveURL(/\/(login|mfa\/challenge)(?:\?|$)/);
  return accountId;
}

async function apply(form, predicate) {
  const page = form.page();
  const navigation = page.waitForResponse(response => response.request().isNavigationRequest()
    && predicate(new URL(response.url())));
  await form.locator('button[type=submit], button:not([type])').click();
  const response = await navigation;
  expect(response.status(), new URL(response.url()).pathname).toBe(200);
}

test('Game death, guild and highscore projections populate the public filters', async ({page, browser}, info) => {
  const publisher = game();
  const lang = info.project.metadata.locale;
  const worldId = uuid7();
  const world = `Community ${worldId.slice(-6)}`;
  publisher.seed('world', {worldId, name: world});
  const accountId = await signIn(page, publisher, lang);
  const {characterId, name, operationId} = await publisher.createBrowserCharacter(page, lang, worldId);
  const character = await publisher.completeCreation(operationId, characterId, {
    account_id: accountId, target_world_id: worldId, requested_name: name,
    requested_sex: 'Male', requested_vocation: 'Knight',
  });
  await publisher.portfolio(character);
  await open(page, publisher, `/${lang}/account/characters/${encodeURIComponent(name)}/profile`);
  await submit(page, 'main form', {hidden: false, show_deaths: true, show_guild: true, show_skills: true});

  const context = await browser.newContext({locale: lang, viewport: info.project.use.viewport});
  try {
    const reader = await context.newPage();
    const ranks = `/${lang}/rankings/level`;
    const scope = `${ranks}?world=${worldId}&vocation=4`;
    const cold = await open(reader, publisher, scope, 503);
    expect(cold.headers()['cache-control']).toContain('no-store');
    await expect(reader.locator('main [role=status]')).toHaveText(lang === 'pl'
      ? 'Tymczasowo niedostępne. Spróbuj ponownie później.'
      : 'Temporarily unavailable. Please try again later.');

    const guildId = uuid7();
    await publisher.publicCharacter(character, uuid7(), guildId);
    const guildNames = await publisher.guilds({...character, guildId}, 51);
    const guildName = guildNames[0];
    await publisher.skills(character);
    await publisher.highscores({worldId, category: 1, filter: 4, rows: [{
      character_id: characterId, name, vocation: 4, level: '412', rank: '1', value: '412',
    }]});
    await publisher.portfolioWatermark();

    await open(reader, publisher, scope);
    const rankFilter = reader.locator('main form');
    await apply(rankFilter, url => url.pathname === ranks && url.searchParams.get('skill') === 'level');
    await expect(reader.getByRole('row').filter({hasText: name})).toContainText('412');

    // The current skills cut does not authorize inventing historical daily experience.
    await open(reader, publisher, `/${lang}/stats/rankings/yesterday?world=${worldId}&vocation=4`, 503);
    await expect(reader.locator('main [role=status]')).toHaveText(lang === 'pl'
      ? 'Statystyki są niedostępne. Spróbuj ponownie później.'
      : 'Statistics are unavailable. Please try again later.');
    await expect(reader.locator('main article, main button[name=page]')).toHaveCount(0);

    // Each browser action reads the current cut. Renew completeness while the
    // browser navigates, without extending the portal freshness windows.
    const refresh = async (family, version) => {
      const observed = String(Math.floor(Date.now() / 1000));
      await publisher.portfolioWatermark(observed);
      await publisher.publicWatermark('character_profile', 1, observed);
      await publisher.publicWatermark(family, version, observed);
    };

    const guilds = `/${lang}/guilds`;
    await refresh('guild', 2);
    await open(reader, publisher, guilds);
    const guildFilter = reader.locator('main form');
    await guildFilter.locator('[name=world]').selectOption(worldId);
    await guildFilter.locator('[name=q]').fill(guildName);
    await refresh('guild', 2);
    await apply(guildFilter, url => url.pathname === guilds && url.searchParams.get('q') === guildName);
    const guildCards = reader.locator('main article h2');
    await expect(guildCards).toHaveText(guildNames.slice(0, 50));
    await refresh('guild', 2);
    await reader.locator('main a[rel=next]').click();
    await expect(guildCards).toHaveText(guildNames.slice(50));
    await refresh('guild', 2);
    await reader.locator('main a[rel=prev]').click();
    await expect(guildCards).toHaveText(guildNames.slice(0, 50));
    await refresh('guild', 2);
    await reader.getByRole('link', {name: guildName, exact: true}).click();
    await expect(reader.locator('main article')).toContainText(name);
    await refresh('guild', 2);
    await open(reader, publisher, `/guilds?world=${worldId}&q=${encodeURIComponent(guildName)}`);
    await expect(reader.getByRole('link', {name: guildName, exact: true})).toBeVisible();
    await expect(reader.locator('main form')).toHaveAttribute('action', guilds);

    for (const prefix of [`/${lang}`, '']) {
      await refresh('character_deaths', 2);
      const deaths = `${prefix}/deaths`;
      await open(reader, publisher, deaths);
      const dates = reader.locator('main form');
      await dates.locator('[name=world]').fill(world);
      await refresh('character_deaths', 2);
      await apply(dates, url => url.pathname === deaths && url.searchParams.get('world') === world);
      const death = reader.locator('main article').filter({hasText: name});
      await expect(death).toContainText('Dragon');
      await expect(death).toContainText('413');

      await refresh('character_deaths', 2);
      const detail = `${prefix}/characters/${encodeURIComponent(name)}/deaths`;
      await open(reader, publisher, detail);
      await refresh('character_deaths', 2);
      await apply(reader.locator('main form'), url => url.pathname === detail && url.searchParams.has('start'));
      await expect(reader.locator('main article')).toContainText('Dragon');
    }
  } finally {
    await context.close();
  }
});

test('WorldStore import supplies Wiki filters and the staff version picker', async ({page}, info) => {
  const publisher = game();
  const lang = info.project.metadata.locale;
  await signIn(page, publisher, lang, 'platform_admin');
  const {versionId} = publisher.seed('query-catalog', {});

  await open(page, publisher, '/admin/world');
  await expect(page.locator('main h1')).toHaveText(lang === 'pl' ? 'Świat gry' : 'Game world');
  const picker = page.locator('main form[method=get][action="/admin/world"]');
  await picker.locator('select[name=version]').selectOption(versionId);
  await apply(picker, url => url.pathname === '/admin/world' && url.searchParams.get('version') === versionId);
  await expect(page.locator('main code').filter({hasText: versionId}).first()).toBeVisible();
  await expect(page.locator('main h3').filter({hasText: 'fixture.alpha'})).toBeVisible();
  await expect(page.locator('main form[method=post] [name=action][value=visibility]').first().locator('..'))
    .toBeVisible();

  const matches = page.locator('main article h2');
  for (const prefix of [`/${lang}`, '']) {
    const home = `${prefix}/wiki`;
    await open(page, publisher, home);
    const landing = page.locator('main form').first();
    await landing.locator('[name=q]').fill('fixture.alpha');
    await apply(landing, url => url.pathname === home && url.searchParams.get('q') === 'fixture.alpha');
    await expect(matches).toHaveText(['fixture.alpha']);

    for (const route of ['wiki/items', 'wiki/search']) {
      const target = `${prefix}/${route}`;
      await open(page, publisher, target + '?q=fixture.alpha');
      const filter = page.locator('main form').first();
      await filter.locator('[name=q]').fill('fixture.beta');
      await apply(filter, url => url.pathname === target && url.searchParams.get('q') === 'fixture.beta');
      await expect(matches).toHaveText(['fixture.beta']);
      if (route === 'wiki/items') {
        await expect(page.locator('main h1')).toHaveText(lang === 'pl' ? 'Przedmioty' : 'Items');
      }
      await expect(page.locator('main form input[name=page]')).toHaveCount(0);
      if (route === 'wiki/items') {
        await open(page, publisher, target + '?q=fixture.beta&page=2');
        await expect(matches).toHaveCount(0);
        await expect(page.locator('main')).toContainText(
          lang === 'pl' ? 'Brak opublikowanych wyników.' : 'No published results.',
        );
      }
    }
  }
});

test('Collection lists a Game-confirmed owner while private bestiary remains unavailable', async ({page}, info) => {
  const publisher = game();
  const lang = info.project.metadata.locale;
  const accountId = await signIn(page, publisher, lang);
  const target = `/${lang}/collection`;
  await open(page, publisher, target);
  await expect(page.locator('main')).toContainText(lang === 'pl'
    ? 'Kolekcja jest niedostępna. Wymagana jest weryfikacja aktualnego prywatnego postępu i właściciela postaci.'
    : 'Collection is unavailable. Current private progress and ownership must be verified.');

  const {worldId} = publisher.seed('world', {worldId: uuid7(), name: 'Collection World'});
  const {characterId, name, operationId} = await publisher.createBrowserCharacter(page, lang, worldId);
  const character = await publisher.completeCreation(operationId, characterId, {
    account_id: accountId, target_world_id: worldId, requested_name: name,
    requested_sex: 'Male', requested_vocation: 'Knight',
  });
  await publisher.portfolio(character);
  await open(page, publisher, target);
  await page.getByRole('link', {name, exact: true}).click();
  await expect(page).toHaveURL(new RegExp(`${target}/${characterId}$`));
  await expect(page.locator('[aria-labelledby=bestiary]')).toContainText(
    lang === 'pl' ? 'Niedostępne' : 'Unavailable',
  );
  await expect(page.locator('main form[action$="/decks"]')).toHaveCount(0);
});
