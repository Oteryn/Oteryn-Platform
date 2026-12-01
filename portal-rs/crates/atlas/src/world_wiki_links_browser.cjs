'use strict';

const assert = require('node:assert/strict');
const { chromium } = require(process.env.PORTAL_ATLAS_PLAYWRIGHT_MODULE || 'playwright');

async function npc_marker_link_follows_world_wiki_flag(page, lang, enabled) {
  const marker = page.locator('#entities li').filter({ hasText: 'public-npc' });
  await marker.waitFor();
  const links = marker.locator('a');
  assert.equal(await links.count(), enabled ? 1 : 0);
  if (enabled) assert.equal(await links.first().getAttribute('href'), `/${lang}/wiki/npcs/public-npc`);
}

async function spawn_creature_link_follows_world_wiki_flag(page, lang, enabled) {
  await page.locator('.spawn-panel summary').first().click();
  const creature = page.getByText('creature:viewer-rat', { exact: true });
  await creature.waitFor();
  assert.equal(await creature.getAttribute('href'), enabled ? `/${lang}/wiki/creatures/creature%3Aviewer-rat` : null);
}

(async () => {
  const browser = await chromium.launch({ headless: true, executablePath: process.env.PORTAL_ATLAS_CHROMIUM });
  try {
    const page = await browser.newPage();
    const failures = [];
    for (const [index, origin] of process.argv.slice(2).entries()) {
      for (const lang of ['pl', 'en']) {
        const response = await page.goto(`${origin}/${lang}/atlas/7/100/200`);
        assert.equal(response.status(), 200);
        for (const check of [npc_marker_link_follows_world_wiki_flag, spawn_creature_link_follows_world_wiki_flag]) {
          try {
            await check(page, lang, index === 1);
          } catch (error) {
            failures.push(error);
          }
        }
      }
    }
    if (failures.length) throw new AggregateError(failures, 'World Wiki marker links');
  } finally {
    await browser.close();
  }
})().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
