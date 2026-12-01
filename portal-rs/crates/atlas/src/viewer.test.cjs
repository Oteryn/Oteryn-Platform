'use strict';

const assert = require('node:assert/strict');
const {test} = require('node:test');
const {resolve} = require('node:path');
const {chromium} = require(process.env.PORTAL_ATLAS_PLAYWRIGHT_MODULE || 'playwright');

test('Atlas viewer pins its URL and enabled Wiki links to the displayed publication', async () => {
  const browser = await chromium.launch({headless: true, executablePath: process.env.PORTAL_ATLAS_CHROMIUM});
  try {
    const page = await browser.newPage();
    for (const [lang, enabled, coordinatePath] of [
      ['en', false, false], ['pl', true, false], ['pl', false, true], ['en', true, true],
    ]) {
      const cell = {x: 100, y: 200, floor: 7};
      const publication = '01900000-0000-7000-8000-000000000001';
      const path = coordinatePath ? `/${lang}/atlas/7/100/200` : `/${lang}/atlas`;
      const data = {
        ...cell, zoom: 0, publication, wiki_entities: enabled,
        markers: [{...cell, entity_key: 'keeper'}],
        manifests: [{floor: 7, bounds: {min_x: 0, min_y: 0, max_x: 256, max_y: 256}, levels: [{z: 0}]}],
      };
      await page.route('**/*', async route => {
        const requestPath = new URL(route.request().url()).pathname;
        if (requestPath === path) {
          await route.fulfill({contentType: 'text/html', body: `<!doctype html>
            <html lang="${lang}"><section id="atlas-viewer">
            <div id="atlas" style="width: 320px; height: 240px" data-map='${JSON.stringify(data)}'><canvas></canvas></div>
            <select id="floor"></select><p id="status" data-position="%x"></p><p id="tile-status"></p>
            <input id="tiles" type="checkbox"><input id="markers" type="checkbox" checked>
            <ul id="entities"></ul>
            ${['in', 'out', 'north', 'south', 'west', 'east'].map(id => `<button id="${id}"></button>`).join('')}
            </section></html>`});
        } else if (requestPath === `/atlas/spawns-text/${lang}`) {
          await route.fulfill({json: {spawns: 'Spawns', respawn: 'Respawn', place: 'Link to this place'}});
        } else if (requestPath === '/atlas/spawns') {
          await route.fulfill({json: [{cell, creature: 'stone golem', spawn: 'fixture', respawn_ms: 90000}]});
        } else {
          await route.fulfill({status: 404});
        }
      });
      const query = coordinatePath ? 'zoom=0' : 'x=100&y=200&z=7&zoom=0';
      await page.goto(`https://atlas.test${path}?${query}`);
      await page.addScriptTag({path: resolve(__dirname, '../../../static/atlas/viewer.js')});
      assert.equal(page.url(), `https://atlas.test${path}?${query}&version=${publication}`);
      const npc = page.locator('#entities li');
      const details = page.locator('.spawn-panel details');
      await details.locator('summary').click();
      const creature = details.locator('p');
      assert.equal(await npc.textContent(), 'keeper (100, 200, 7)');
      assert.match(await creature.textContent(), /^stone golem; Respawn: 90; /);
      assert.equal(await creature.getByRole('link', {name: '100, 200, 7'}).getAttribute('href'),
        `/${lang}/atlas/7/100/200?version=${publication}&zoom=0`);
      const place = page.getByRole('link', {name: 'Link to this place'});
      assert.equal(await place.getAttribute('href'), page.url());
      for (const [row, href] of [[npc, `/${lang}/wiki/npcs/keeper?version=${publication}`], [creature, `/${lang}/wiki/creatures/stone%20golem?version=${publication}`]]) {
        assert.deepEqual(await row.locator('a[href*="/wiki/"]').evaluateAll(links => links.map(link => link.getAttribute('href'))),
          enabled ? [href] : []);
      }
      await page.locator('#east').click();
      await page.waitForURL(url => url.searchParams.get('version') === publication
        && (coordinatePath ? url.pathname.endsWith('/164/200') : url.searchParams.get('x') === '164'));
      assert.equal(await place.getAttribute('href'), page.url());
      await page.unrouteAll();
    }
  } finally {
    await browser.close();
  }
});
