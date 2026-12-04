import {createHash} from 'node:crypto';
import {readFileSync} from 'node:fs';
import {publishFixturePortfolio, uuid7} from '../game-sim-helpers.mjs';
import {test, expect} from '../fixtures.mjs';
import {login, register} from '../helpers.mjs';
import {query} from '../staff-rbac-helpers.mjs';

test('owner filters and compares hunts; malformed comparisons and unavailable sharing fail closed', async ({page}, info) => {
  const lang = info.project.metadata.locale;
  const account = await register(page, lang);
  await login(page, lang, account);
  const path = `/${lang}/account/hunts`;
  expect((await page.goto(path)).status()).toBe(200);

  const filter = page.locator(`main form[action="${path}"]`);
  await filter.locator('[name=party]').selectOption('true');
  const [filtered] = await Promise.all([
    page.waitForResponse(r => r.request().isNavigationRequest() && new URL(r.url()).pathname === path),
    filter.getByRole('button').click(),
  ]);
  expect(filtered.status()).toBe(200);
  expect(new URL(filtered.url()).searchParams.get('party')).toBe('true');
  await expect(page.locator('main .hunt-cards article')).toHaveCount(0);

  const compare = page.locator(`main form[action="${path}/compare"]`);
  await expect(compare).toHaveCount(0);
  const comparison = await page.goto(`${path}/compare?ids=${uuid7()}`);
  expect(comparison.status()).toBe(400);

  const [{id: owner}] = await query('SELECT id FROM accounts WHERE email = $1', [account.email]);
  const [first, second, generation] = Array.from({length: 3}, () => uuid7());
  const {character, world} = await publishFixturePortfolio(owner);
  const source = process.env.PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY;
  expect(source, 'local journal source authority').toBeTruthy();
  const baseline = await query(`INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,
      from_projection_revision,to_projection_revision,projection_epoch,recovery_generation,accepted_at)
    SELECT c.character_id,c.account_id,c.world_id,1,s.projection_revision::numeric,s.projection_revision::numeric,
      s.projection_epoch::numeric,3,clock_timestamp()-interval '15 minutes'
    FROM account_characters c JOIN account_character_snapshots s USING(account_id)
    WHERE c.account_id=$1 AND c.character_id=$2 AND c.world_id=$3 AND NOT s.invalid
    RETURNING character_revision::text, recovery_generation::text`, [owner, character, world]);
  expect(baseline, 'published portfolio has an ownership baseline').toHaveLength(1);
  const [{character_revision: revision, recovery_generation: recovery}] = baseline;
  await query(`INSERT INTO pd_g9_streams(source_authority,account_id,stream_generation,admitted,recovery_generation,
    highest_seen,stored_through,applied_through) VALUES($1,$2,$3,true,$4,2,2,2)`, [source, owner, generation, recovery]);
  const contract = readFileSync(new URL('../../../docs/contracts/OTERYN_V2_GAME_JOURNAL_SESSIONS_CONTRACT_PROPOSAL.md', import.meta.url), 'utf8');
  const example = contract.split('\n').find(line => line.startsWith('{') && line.includes('"record_kind":"HUNT_SEGMENT"'));
  const ended = Math.floor(Date.now() / 1000) - 60;
  for (const [index, id, experience] of [[1, first, 600], [2, second, 1200]]) {
    const envelope = JSON.parse(example);
    Object.assign(envelope, {source_authority: source, account_id: owner, stream_generation: generation, source_revision: String(index)});
    const record = Object.assign(envelope.record, {
      session_id: id, segment_id: uuid7(), character_id: character, character_revision: revision, world_id: world,
      started_at: String(ended - 600), ended_at: String(ended), duration_seconds: '600', experience_gained: String(experience),
      places: [{place_key: 'place:forest', duration_seconds: '600'}], rare_drop_count: 0,
    });
    const bytes = Buffer.from(JSON.stringify(envelope));
    await query(`INSERT INTO pd_g9_records(source_authority,account_id,stream_generation,source_revision,record_kind,
      session_id,segment_id,business_id,segment_index,character_id,digest,canonical_bytes,record,resolved,expires_at)
      VALUES($1,$2,$3,$4,'HUNT_SEGMENT',$5,$6,$6,0,$7,$8,$9,$10,true,$11)`,
    [source, owner, generation, index, id, record.segment_id, character, createHash('sha256').update(bytes).digest(), bytes, record, ended + 3600]);
  }
  expect((await page.goto(path)).status()).toBe(200);
  await compare.locator('[name=first]').selectOption(first);
  await compare.locator('[name=second]').selectOption(second);
  await publishFixturePortfolio(owner, character, world);
  const [compared] = await Promise.all([
    page.waitForResponse(r => r.request().isNavigationRequest() && new URL(r.url()).pathname === `${path}/compare`),
    compare.getByRole('button').click(),
  ]);
  expect(compared.status()).toBe(200);
  expect([...new URL(compared.url()).searchParams]).toEqual([['first', first], ['second', second]]);
  const cards = page.locator('main article');
  await expect(cards).toHaveCount(2);
  await expect(cards.filter({hasText: first})).toContainText('3600');
  await expect(cards.filter({hasText: second})).toContainText('7200');

  const share = await page.request.post(`${path}/${first}/share`, {
    headers: {origin: new URL(page.url()).origin}, maxRedirects: 0,
  });
  expect(share.status()).toBe(503);
  expect(share.headers()['cache-control']).toBe('private, no-store');
});

test('journal notes refuse writes to an unknown hunt session', async ({page}, info) => {
  const lang = info.project.metadata.locale;
  await login(page, lang, await register(page, lang));
  const coldOrigin = process.env.PORTAL_E2E_NATIVE_PANEL_OFF_ORIGIN;
  expect(coldOrigin, 'local portal without journal source authority').toBeTruthy();
  expect((await page.goto(new URL(`/${lang}/account/privacy`, coldOrigin).href)).status()).toBe(200);
  const csrf = await page.locator('main form [name=_csrf]').inputValue();
  const path = `/${lang}/account/journal/reports/notes?kind=session&id=${uuid7()}`;
  const response = await page.request.post(new URL(path, coldOrigin).href, {
    form: {_csrf: csrf, revision: '0', body: 'Private note for a missing session.'},
    headers: {origin: new URL(page.url()).origin}, maxRedirects: 0,
  });
  expect(response.status()).toBe(503);
  expect(response.headers()['cache-control']).toBe('private, no-store');
});

test('player updates Atlas participation while the aggregate page is unavailable', async ({page}, info) => {
  const lang = info.project.metadata.locale;
  await login(page, lang, await register(page, lang));
  const places = `/${lang}/atlas/places`;
  const preference = `${places}/participation`;
  const unavailable = await page.goto(places);
  expect(unavailable.status()).toBe(200);
  expect(unavailable.headers()['cache-control']).toContain('no-store');
  await expect(page.locator('main [role=status]')).toHaveText(lang === 'pl'
    ? 'Dane o łowiskach są niedostępne.' : 'Hunting-place data is unavailable.');
  await expect(page.locator('main .places li')).toHaveCount(0);
  expect((await page.goto(`/${lang}/account/privacy`)).status()).toBe(200);
  const csrf = await page.locator('main form [name=_csrf]').inputValue();
  const headers = {origin: new URL(page.url()).origin};
  const initial = await page.request.get(preference);
  expect(initial.status()).toBe(200);
  expect(await initial.json()).toEqual({participating: false, revision: 0});
  let revision = 0;
  for (const participating of [true, false]) {
    const updated = await page.request.post(preference, {
      form: {_csrf: csrf, participating: String(participating), revision: String(revision)}, headers, maxRedirects: 0,
    });
    expect(updated.status()).toBe(303);
    expect(updated.headers().location).toBe(places);
    const response = await page.request.get(preference);
    expect(response.status()).toBe(200);
    expect(await response.json()).toEqual({participating, revision: ++revision});
  }
});

test('Collection PvP refuses tournament creation without collection authority and decks without owned cards', async ({page}, info) => {
  const lang = info.project.metadata.locale;
  const account = await register(page, lang);
  await login(page, lang, account);
  expect((await page.goto(`/${lang}/account/privacy`)).status()).toBe(200);
  const csrf = await page.locator('main form [name=_csrf]').inputValue();
  const path = `/${lang}/collection-pvp`;
  const headers = {origin: new URL(page.url()).origin};
  const unavailable = await page.request.post(path, {
    form: {_csrf: csrf, op: 'create', capacity: '4'},
    headers, maxRedirects: 0,
  });
  expect(unavailable.status()).toBe(503);
  expect(unavailable.headers()['cache-control']).toBe('private, no-store');
  const [{id: owner}] = await query('SELECT id FROM accounts WHERE email = $1', [account.email]);
  expect(await query('SELECT capacity, status FROM collection_pvp_tournaments WHERE organizer = $1', [owner]))
    .toEqual([]);

  const denied = await page.request.post(path, {
    form: {_csrf: csrf, op: 'save-deck', name: 'Unowned deck', card1: uuid7()}, headers, maxRedirects: 0,
  });
  expect(denied.status()).toBe(403);
  expect(denied.headers()['cache-control']).toBe('private, no-store');
  expect(await query('SELECT id FROM collection_pvp_owned_decks WHERE account_id = $1', [owner])).toEqual([]);
});

// The active harness cannot render the following forms without more authority:
// F-atlas-161391314177223: owned bestiary progress; the configured source
// returns unavailable.
// F-minigames-114652082160743, F-minigames-187973382217026,
// F-minigames-280573004026262: collection and deck controls require an
// accepted owned character collection.
// F-minigames-24012547260821, F-minigames-177564890723493,
// F-minigames-218934052584363, R-minigames-115252755875764: battle actions
// require a deck and an owned active battle from that collection.
// F-minigames-58824648762686, F-minigames-267968195854043: season pass
// controls need an admitted season and authoritative progress.
// F-payments-249659384691764: native coin checkout requires an existing
// Game-authorized order issued for the authenticated account.
