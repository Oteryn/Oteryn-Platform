'use strict';

const assert = require('node:assert/strict');
const {test} = require('node:test');
const {resolve} = require('node:path');
const {chromium} = require(process.env.PORTAL_ATLAS_PLAYWRIGHT_MODULE || 'playwright');

const script = resolve(__dirname, '../../../static/atlas/viewer.js');
const cell = {x: 100, y: 200, floor: 7};
const publication = '01900000-0000-7000-8000-000000000001';

function pageHtml(lang, data) {
  return `<!doctype html><html lang="${lang}"><section id="atlas-viewer">
    <div id="atlas" style="width: 320px; height: 240px" data-map='${JSON.stringify(data)}'><canvas></canvas></div>
    <select id="floor"></select><p id="status" data-position="%x"></p><p id="tile-status"></p>
    <input id="tiles" type="checkbox"><input id="markers" type="checkbox" checked>
    <ul id="entities"></ul>
    ${['in', 'out', 'north', 'south', 'west', 'east'].map(id => `<button id="${id}"></button>`).join('')}
    </section></html>`;
}

function mapData(wikiEnabled) {
  return {
    ...cell, zoom: 0, publication, wiki_npcs: wikiEnabled ? ['keeper'] : [],
    markers: [{...cell, entity_key: 'keeper'}, {...cell, entity_key: 'missing-npc'}],
    manifests: [{floor: 7, bounds: {min_x: 0, min_y: 0, max_x: 256, max_y: 256}, levels: [{z: 0}]}],
  };
}

test('Atlas overlay links follow Wiki entity enablement', async () => {
  const browser = await chromium.launch({headless: true, executablePath: process.env.PORTAL_ATLAS_CHROMIUM});
  try {
    const page = await browser.newPage();
    for (const lang of ['pl', 'en']) for (const enabled of [false, true]) {
      await page.route('**/*', async route => {
        const path = new URL(route.request().url()).pathname;
        if (path === `/${lang}/atlas`) {
          await route.fulfill({contentType: 'text/html', body: pageHtml(lang, mapData(enabled))});
        } else if (path === `/atlas/spawns-text/${lang}`) {
          await route.fulfill({json: {spawns: 'Spawns', respawn: 'Respawn'}});
        } else if (path === '/atlas/spawns') {
          await route.fulfill({json: [
            {cell, creature: 'stone golem', spawn: 'fixture', respawn_ms: 90000, wiki_link: enabled},
            {cell, creature: 'missing creature', spawn: 'fixture', respawn_ms: 90000},
          ]});
        } else {
          await route.fulfill({status: 404});
        }
      });
      await page.goto(`https://atlas.test/${lang}/atlas?x=100&y=200&z=7&zoom=0`);
      await page.addScriptTag({path: script});
      const npc = page.locator('#entities li');
      const details = page.locator('.spawn-panel details');
      await details.locator('summary').click();
      const creature = details.locator('p');
      assert.equal(await npc.first().textContent(), 'keeper (100, 200, 7)');
      assert.match(await creature.first().textContent(), /^stone golem; Respawn: 90; /);
      assert.match(await creature.first().getByRole('link', {name: '100, 200, 7'}).getAttribute('href'),
        new RegExp(`^/${lang}/atlas/7/100/200\\?`));
      for (const [row, href] of [[npc, `/${lang}/wiki/npcs/keeper`], [creature, `/${lang}/wiki/creatures/stone%20golem`]]) {
        assert.deepEqual(await row.locator('a[href*="/wiki/"]').evaluateAll(links => links.map(link => link.getAttribute('href'))),
          enabled ? [href] : []);
      }
      await page.unrouteAll();
    }
  } finally {
    await browser.close();
  }
});

test('Atlas pins ordinary share and history URLs to the open publication', async () => {
  const browser = await chromium.launch({headless: true, executablePath: process.env.PORTAL_ATLAS_CHROMIUM});
  try {
    const page = await browser.newPage();
    for (const lang of ['pl', 'en']) for (const suffix of ['', '?x=100&y=200&z=7', '/7/100/200']) {
      const atlasPath = `/${lang}/atlas`;
      await page.route('**/*', async route => {
        const path = new URL(route.request().url()).pathname;
        if (path.startsWith(atlasPath)) {
          await route.fulfill({contentType: 'text/html', body: pageHtml(lang, mapData(false))});
        } else if (path === `/atlas/spawns-text/${lang}`) {
          await route.fulfill({json: {place: 'Current place'}});
        } else {
          await route.fulfill({status: 404});
        }
      });
      await page.goto(`https://atlas.test${atlasPath}${suffix}`);
      await page.addScriptTag({path: script});
      const href = await page.getByRole('link', {name: 'Current place'}).getAttribute('href');
      const url = new URL(href);
      assert.equal(url.searchParams.get('version'), publication);
      assert.equal(url.searchParams.get('zoom'), '0');
      if (suffix.startsWith('/')) {
        assert.equal(url.pathname, `${atlasPath}${suffix}`);
        assert.equal(url.searchParams.has('x'), false);
      } else {
        assert.equal(url.pathname, atlasPath);
        assert.deepEqual(['x', 'y', 'z'].map(key => Number(url.searchParams.get(key))), [100, 200, 7]);
      }
      await page.waitForURL(href);
      await page.unrouteAll();
      // With the overlay off, the map still shares its publication via the address bar.
      await page.route('**/*', async route => {
        const path = new URL(route.request().url()).pathname;
        if (path.startsWith(atlasPath)) {
          await route.fulfill({contentType: 'text/html', body: pageHtml(lang, mapData(false))});
        } else {
          await route.fulfill({status: 404});
        }
      });
      await page.goto(`https://atlas.test${atlasPath}${suffix}`);
      await page.addScriptTag({path: script});
      await page.waitForURL(href);
      assert.equal(await page.locator('.spawn-panel').count(), 0);
      await page.unrouteAll();
    }
  } finally {
    await browser.close();
  }
});
