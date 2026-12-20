'use strict';

const assert = require('node:assert/strict');
const {test} = require('node:test');
const {resolve} = require('node:path');
const {chromium} = require(process.env.PORTAL_ATLAS_PLAYWRIGHT_MODULE || 'playwright');

test('Atlas overlay links follow Wiki entity enablement', async () => {
  const browser = await chromium.launch({headless: true, executablePath: process.env.PORTAL_ATLAS_CHROMIUM});
  try {
    const page = await browser.newPage();
    for (const [lang, enabled] of [['en', false], ['pl', true]]) {
      const cell = {x: 100, y: 200, floor: 7};
      const data = {
        ...cell, zoom: 0, publication: 'fixture', wiki_entities: enabled,
        npc_wiki_links: enabled ? {keeper: `/${lang}/wiki/npcs/keeper?version=fixture`} : {},
        markers: [{...cell, entity_key: 'keeper'}],
        manifests: [{floor: 7, bounds: {min_x: 0, min_y: 0, max_x: 256, max_y: 256}, levels: [{z: 0}]}],
      };
      await page.route('**/*', async route => {
        const path = new URL(route.request().url()).pathname;
        if (path === `/${lang}/atlas`) {
          await route.fulfill({contentType: 'text/html', body: `<!doctype html>
            <html lang="${lang}"><section id="atlas-viewer">
            <div id="atlas" data-public-atlas style="width: 320px; height: 240px" data-map='${JSON.stringify(data)}'><canvas></canvas></div>
            <select id="floor"></select><p id="status" data-position="%x"></p><p id="tile-status"></p>
            <input id="tiles" type="checkbox"><input id="markers" type="checkbox" checked>
            <ul id="entities"></ul>
            ${['in', 'out', 'north', 'south', 'west', 'east'].map(id => `<button id="${id}"></button>`).join('')}
            </section></html>`});
        } else if (path === `/atlas/spawns-text/${lang}`) {
          await route.fulfill({json: {spawns: 'Spawns', respawn: 'Respawn'}});
        } else if (path === '/atlas/spawns') {
          await route.fulfill({json: [{cell, creature: 'stone golem', spawn: 'fixture', respawn_ms: 90000, wiki_url: enabled ? `/${lang}/wiki/creatures/stone%20golem?version=fixture` : undefined}]});
        } else {
          await route.fulfill({status: 404});
        }
      });
      await page.goto(`https://atlas.test/${lang}/atlas?x=100&y=200&z=7&zoom=0`);
      await page.addScriptTag({path: resolve(__dirname, '../../../static/atlas/viewer.js')});
      assert.equal(new URL(page.url()).searchParams.get('version'), 'fixture');
      const npc = page.locator('#entities li');
      const details = page.locator('.spawn-panel details');
      await details.locator('summary').click();
      const creature = details.locator('p');
      assert.equal(await npc.textContent(), 'keeper (100, 200, 7)');
      assert.match(await creature.textContent(), /^stone golem; Respawn: 90; /);
      assert.match(await creature.getByRole('link', {name: '100, 200, 7'}).getAttribute('href'),
        new RegExp(`^/${lang}/atlas/7/100/200\\?`));
      for (const [row, href] of [[npc, `/${lang}/wiki/npcs/keeper?version=fixture`], [creature, `/${lang}/wiki/creatures/stone%20golem?version=fixture`]]) {
        assert.deepEqual(await row.locator('a[href*="/wiki/"]').evaluateAll(links => links.map(link => link.getAttribute('href'))),
          enabled ? [href] : []);
      }
      await page.unrouteAll();
    }
  } finally {
    await browser.close();
  }
});

test('language switch keeps the current map viewport and page query', async () => {
  const browser = await chromium.launch({headless: true, executablePath: process.env.PORTAL_ATLAS_CHROMIUM});
  try {
    const page = await browser.newPage();
    for (const [path, query, publicMap, coordinatePath] of [
      ['/atlas', 'q=Keeper', true, false],
      ['/atlas/7/100/200', 'q=Keeper', true, true],
      ['/atlas/bestiary/character', 'class=mammal', false, false],
    ]) {
      const data = {
        x: 100, y: 200, floor: 7, zoom: 0, publication: 'fixture', markers: [],
        manifests: [{floor: 7, bounds: {min_x: 0, min_y: 0, max_x: 256, max_y: 256},
          levels: [{z: 0}, {z: 1}]}],
      };
      await page.route('**/*', route => {
        if (!route.request().isNavigationRequest()) return route.fulfill({status: 404});
        return route.fulfill({contentType: 'text/html', body: `<!doctype html>
          <html lang="en"><section id="atlas-viewer">
          <div id="atlas" style="width: 320px; height: 240px" ${publicMap ? 'data-public-atlas' : ''} data-map='${JSON.stringify(data)}'><canvas></canvas></div>
          <select id="floor"></select><p id="status" data-position="%x"></p><p id="tile-status"></p>
          <input id="tiles" type="checkbox"><input id="markers" type="checkbox">
          <ul id="entities"></ul>
          ${['in', 'out', 'north', 'south', 'west', 'east'].map(id => `<button id="${id}"></button>`).join('')}
          </section><nav class="foot-langs"><a hreflang="pl" href="/pl${path}?${query}">Polski</a></nav></html>`});
      });
      await page.goto(`https://atlas.test/en${path}?${query}`);
      await page.addScriptTag({path: resolve(__dirname, '../../../static/atlas/viewer.js')});
      await page.locator('#east').click();
      await page.locator('#in').click();
      await page.waitForURL(url => url.searchParams.get('zoom') === '1');
      for (const [lang, url] of [
        ['pl', new URL(await page.locator('.foot-langs a').evaluate(link => link.href))],
        ['en', new URL(page.url())],
      ]) {
        assert.equal(url.pathname, coordinatePath ? `/${lang}/atlas/7/228/200` : `/${lang}${path}`);
        assert.equal(url.searchParams.get('x'), coordinatePath ? null : '228');
        assert.equal(url.searchParams.get('y'), coordinatePath ? null : '200');
        assert.equal(url.searchParams.get('z'), coordinatePath ? null : '7');
        assert.equal(url.searchParams.get('zoom'), '1');
        assert.equal(url.searchParams.get('version'), publicMap ? 'fixture' : null);
        const [key, value] = query.split('=');
        assert.equal(url.searchParams.get(key), value);
      }
      await page.unrouteAll();
    }
  } finally {
    await browser.close();
  }
});
