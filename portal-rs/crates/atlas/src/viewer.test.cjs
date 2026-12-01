'use strict';

const assert = require('node:assert/strict');
const {test} = require('node:test');
const {resolve} = require('node:path');
const {chromium} = require(process.env.PORTAL_ATLAS_PLAYWRIGHT_MODULE || 'playwright');

test('Atlas overlay links use the Wiki URLs approved for each publication', async () => {
  const browser = await chromium.launch({headless: true, executablePath: process.env.PORTAL_ATLAS_CHROMIUM});
  try {
    const page = await browser.newPage();
    for (const lang of ['en', 'pl']) for (const [enabled, linked] of [[false, false], [true, false], [true, true]]) {
      const cell = {x: 100, y: 200, floor: 7};
      const publication = '01900000-0000-7000-8000-000000000001';
      const npcUrl = `/${lang}/wiki/npcs/keeper?version=${publication}`;
      const creatureUrl = `/${lang}/wiki/creatures/stone%20golem?version=${publication}`;
      const data = {
        ...cell, zoom: 0, publication, wiki_entities: enabled,
        npc_wiki_links: linked ? {keeper: npcUrl} : {},
        markers: [{...cell, entity_key: 'keeper'}],
        manifests: [{floor: 7, bounds: {min_x: 0, min_y: 0, max_x: 256, max_y: 256}, levels: [{z: 0}]}],
      };
      await page.route('**/*', async route => {
        const path = new URL(route.request().url()).pathname;
        if (path === `/${lang}/atlas`) {
          await route.fulfill({contentType: 'text/html', body: `<!doctype html>
            <html lang="${lang}"><section id="atlas-viewer">
            <div id="atlas" style="width: 320px; height: 240px" data-map='${JSON.stringify(data)}'><canvas></canvas></div>
            <select id="floor"></select><p id="status" data-position="%x"></p><p id="tile-status"></p>
            <input id="tiles" type="checkbox"><input id="markers" type="checkbox" checked>
            <ul id="entities"></ul>
            ${['in', 'out', 'north', 'south', 'west', 'east'].map(id => `<button id="${id}"></button>`).join('')}
            </section></html>`});
        } else if (path === `/atlas/spawns-text/${lang}`) {
          await route.fulfill({json: {spawns: 'Spawns', respawn: 'Respawn'}});
        } else if (path === '/atlas/spawns') {
          await route.fulfill({json: [{
            cell, creature: 'stone golem', spawn: 'fixture', respawn_ms: 90000,
            wiki_url: linked ? creatureUrl : undefined,
          }]});
        } else {
          await route.fulfill({status: 404});
        }
      });
      await page.goto(`https://atlas.test/${lang}/atlas?x=100&y=200&z=7&zoom=0`);
      await page.addScriptTag({path: resolve(__dirname, '../../../static/atlas/viewer.js')});
      const npc = page.locator('#entities li');
      const details = page.locator('.spawn-panel details');
      await details.locator('summary').click();
      const creature = details.locator('p');
      assert.equal(await npc.textContent(), 'keeper (100, 200, 7)');
      assert.match(await creature.textContent(), /^stone golem; Respawn: 90; /);
      assert.match(await creature.getByRole('link', {name: '100, 200, 7'}).getAttribute('href'),
        new RegExp(`^/${lang}/atlas/7/100/200\\?`));
      for (const [row, href] of [[npc, npcUrl], [creature, creatureUrl]]) {
        assert.deepEqual(await row.locator('a[href*="/wiki/"]').evaluateAll(links => links.map(link => link.getAttribute('href'))),
          linked ? [href] : []);
      }
      await page.unrouteAll();
    }
  } finally {
    await browser.close();
  }
});
