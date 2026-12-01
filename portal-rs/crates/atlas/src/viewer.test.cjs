'use strict';

const assert = require('node:assert/strict');
const {once} = require('node:events');
const {readFileSync} = require('node:fs');
const {createServer} = require('node:http');
const {test} = require('node:test');
const {resolve} = require('node:path');
const {chromium} = require(process.env.PORTAL_ATLAS_PLAYWRIGHT_MODULE || 'playwright');

const viewerScript = resolve(__dirname, '../../../static/atlas/viewer.js');

function atlasPage(lang, wikiEntities, script = '') {
  const cell = {x: 100, y: 200, floor: 7};
  const data = {
    ...cell, zoom: 0, publication: 'fixture', wiki_entities: wikiEntities,
    markers: [{...cell, entity_key: 'keeper'}],
    manifests: [{floor: 7, bounds: {min_x: 0, min_y: 0, max_x: 256, max_y: 256}, levels: [{z: 0}]}],
  };
  return `<!doctype html>
    <html lang="${lang}">${script}<section id="atlas-viewer">
    <div id="atlas" style="width: 320px; height: 240px" data-map='${JSON.stringify(data)}'><canvas></canvas></div>
    <select id="floor"></select><p id="status" data-position="%x"></p><p id="tile-status"></p>
    <input id="tiles" type="checkbox"><input id="markers" type="checkbox" checked>
    <ul id="entities"></ul>
    ${['in', 'out', 'north', 'south', 'west', 'east'].map(id => `<button id="${id}"></button>`).join('')}
    </section></html>`;
}

test('Atlas overlay links follow Wiki entity enablement', async () => {
  const browser = await chromium.launch({headless: true, executablePath: process.env.PORTAL_ATLAS_CHROMIUM});
  try {
    const page = await browser.newPage();
    for (const [lang, enabled] of [['en', false], ['pl', true]]) {
      const cell = {x: 100, y: 200, floor: 7};
      await page.route('**/*', async route => {
        const path = new URL(route.request().url()).pathname;
        if (path === `/${lang}/atlas`) {
          await route.fulfill({contentType: 'text/html', body: atlasPage(lang, enabled)});
        } else if (path === `/atlas/spawns-text/${lang}`) {
          await route.fulfill({json: {spawns: 'Spawns', respawn: 'Respawn'}});
        } else if (path === '/atlas/spawns') {
          await route.fulfill({json: [{cell, creature: 'stone golem', spawn: 'fixture', respawn_ms: 90000}]});
        } else {
          await route.fulfill({status: 404});
        }
      });
      await page.goto(`https://atlas.test/${lang}/atlas?x=100&y=200&z=7&zoom=0`);
      await page.addScriptTag({path: viewerScript});
      const npc = page.locator('#entities li');
      const details = page.locator('.spawn-panel details');
      await details.locator('summary').click();
      const creature = details.locator('p');
      assert.equal(await npc.textContent(), 'keeper (100, 200, 7)');
      assert.match(await creature.textContent(), /^stone golem; Respawn: 90; /);
      assert.match(await creature.getByRole('link', {name: '100, 200, 7'}).getAttribute('href'),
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

test('Atlas installs hunting only for a direct successful owner page', async t => {
  const browser = await chromium.launch({headless: true, executablePath: process.env.PORTAL_ATLAS_CHROMIUM});
  t.after(() => browser.close());
  for (const [lang, title, login] of [['en', 'Hunting places', 'Sign in'], ['pl', 'Mapa łowisk', 'Zaloguj się']]) {
    const atlas = `/${lang}/atlas`;
    const places = `${atlas}/places`;
    const loginPath = `/${lang}/login`;
    const ownerPage = `<main class="op-stack journal-places"><h1>${title}</h1>
      <p>Help</p><ul class="places"><li>place:cave</li></ul></main>`;
    const cases = [
      ['enabled owner', {body: ownerPage}],
      ['disabled owner', {status: 503, body: '<main><h1>Unavailable</h1></main>'}],
      ['signed out, redirected to login', {status: 303, headers: {location: loginPath}}],
      ['owner refused', {status: 403, body: '<main><h1>Forbidden</h1></main>'}],
      ['bad request', {status: 400, body: '<main><h1>Bad request</h1></main>'}],
      ['unexpected successful HTML', {body: `<main><h1>${login}</h1></main>`}],
    ];
    let reply, loginRequests;
    const viewer = readFileSync(viewerScript);
    // Serve the redirect over HTTP so Chromium actually follows it on the unfixed viewer.
    const server = createServer((request, response) => {
      const path = request.url.split('?')[0];
      response.setHeader('content-type', 'text/html; charset=utf-8');
      if (path === atlas) {
        response.end(atlasPage(lang, false, '<script src="/static/atlas/viewer.js" defer></script>'));
      } else if (path === '/static/atlas/viewer.js') {
        response.setHeader('content-type', 'application/javascript');
        response.end(viewer);
      } else if (path === places) {
        response.writeHead(reply.status ?? 200, reply.headers);
        response.end(reply.body);
      } else if (path === loginPath) {
        loginRequests++;
        response.end(`<main><h1>${login}</h1></main>`);
      } else {
        response.writeHead(404).end();
      }
    });
    server.listen(0, '127.0.0.1');
    await once(server, 'listening');
    t.after(() => server.close());
    const origin = `http://127.0.0.1:${server.address().port}`;
    for (const [scenario, response] of cases) {
      await t.test(`${lang} · ${scenario}`, async () => {
        reply = response;
        loginRequests = 0;
        const page = await browser.newPage();
        try {
          await page.goto(`${origin}${atlas}?x=100&y=200&z=7&zoom=0`, {waitUntil: 'networkidle'});
          const layer = page.locator('.hunting-places-layer');
          if (scenario === 'enabled owner') {
            assert.equal(await layer.locator('summary').textContent(), title);
            await layer.locator('summary').click();
            assert.equal(await layer.locator('p').textContent(), 'Help');
            assert.equal(await layer.locator('ul.places li').textContent(), 'place:cave');
            const link = layer.getByRole('link', {name: title});
            assert.equal(await link.getAttribute('href'), places);
            await link.click();
            await page.waitForURL(`${origin}${places}`);
            assert.equal(await page.locator('main.journal-places h1').textContent(), title);
          } else {
            assert.equal(await layer.count(), 0);
            assert.equal(await page.locator(`a[href="${places}"]`).count(), 0);
            assert.equal(loginRequests, 0);
            await page.locator('#east').click();
            assert.equal(await page.locator('#status').textContent(), '164');
          }
        } finally {
          await page.close();
        }
      });
    }
  }
});
